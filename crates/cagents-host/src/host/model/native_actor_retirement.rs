//! Transfer exact semantic-retirement proof before consuming helper cleanup.
//! This proves one actor retired, never the absence of other session writers.
use super::Registry;
use crate::chat::protocol::SetupError;
use crate::{account::scope::LaunchAccountScope, chat, daemon::holder_registry::Record};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use uuid::Uuid;

const MAX_RECEIPT_BYTES: usize = 256 * 1024;

/// Registry reads distinguish an unavailable database from invalid stored
/// evidence before the startup caller chooses whether the same card can retry.
pub(super) fn read_error(error: rusqlite::Error) -> SetupError {
    use rusqlite::ErrorCode;
    match error.sqlite_error_code() {
        Some(
            ErrorCode::PermissionDenied
            | ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::OutOfMemory
            | ErrorCode::ReadOnly
            | ErrorCode::OperationInterrupted
            | ErrorCode::SystemIoFailure
            | ErrorCode::DiskFull
            | ErrorCode::CannotOpen
            | ErrorCode::FileLockingProtocolFailed,
        ) => SetupError::Unavailable(error.to_string()),
        _ => SetupError::Invalid(error.to_string()),
    }
}

/// Pending is cleanup evidence only; installation requires the helper ACK and
/// committed Registry projection. Missing phase is explicitly legacy Installed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum NativeActorPhase {
    Pending,
    #[default]
    Installed,
}

/// A durable roster includes helpers which have never emitted a semantic event.
/// Unknown scope remains explicit and cannot be treated as another account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "OwnershipWire", into = "OwnershipWire")]
pub(in crate::host) struct NativeActorOwnership {
    phase: NativeActorPhase,
    actor: Uuid,
    owner: Record,
    source: chat::Session,
    scope: Result<LaunchAccountScope, String>,
}
// A later version may say more in a row than this one knows; refusing it would
// fail every row read with it. What this version must not miss takes the
// identity away from where it looks for it, as Pending does. Beside `pending`
// nothing may stand, so what a later version says of such a row goes inside.
//
// Pending deliberately lacks the legacy reader's required top-level identity.
// Installed preserves the original wire shape byte-for-byte (field order too).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingEnvelope<T> {
    pending: T,
}
/// Refuses an installed row that also says it is pending, which would leave
/// open which of the two it is.
#[derive(Default)]
struct NotPending;
impl<'de> Deserialize<'de> for NotPending {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(D::Error::custom(
            "An installed helper's row says it is pending",
        ))
    }
}
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum OwnershipWire {
    Pending(PendingEnvelope<OwnershipBody>),
    Installed(OwnershipBody),
}
#[derive(Serialize, Deserialize)]
struct OwnershipBody {
    actor: Uuid,
    owner: Record,
    source: chat::Session,
    scope: Result<LaunchAccountScope, String>,
    #[serde(default, rename = "pending", skip_serializing)]
    _not_pending: NotPending,
}
impl From<OwnershipWire> for NativeActorOwnership {
    fn from(wire: OwnershipWire) -> Self {
        let (phase, body) = match wire {
            OwnershipWire::Pending(PendingEnvelope { pending }) => {
                (NativeActorPhase::Pending, pending)
            }
            OwnershipWire::Installed(body) => (NativeActorPhase::Installed, body),
        };
        let OwnershipBody {
            actor,
            owner,
            source,
            scope,
            ..
        } = body;
        Self {
            phase,
            actor,
            owner,
            source,
            scope,
        }
    }
}
impl From<NativeActorOwnership> for OwnershipWire {
    fn from(value: NativeActorOwnership) -> Self {
        let NativeActorOwnership {
            phase,
            actor,
            owner,
            source,
            scope,
        } = value;
        let body = OwnershipBody {
            actor,
            owner,
            source,
            scope,
            _not_pending: NotPending,
        };
        match phase {
            NativeActorPhase::Pending => Self::Pending(PendingEnvelope { pending: body }),
            NativeActorPhase::Installed => Self::Installed(body),
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RetirementWire {
    Pending(PendingEnvelope<RetirementBody>),
    Installed(RetirementBody),
}
#[derive(Serialize, Deserialize)]
struct RetirementBody {
    actor: Uuid,
    owner: Record,
    source: chat::Session,
    scope: Result<LaunchAccountScope, String>,
    confirmed_session: Option<String>,
    #[serde(default, rename = "pending", skip_serializing)]
    _not_pending: NotPending,
}
impl From<RetirementWire> for NativeActorRetirement {
    fn from(wire: RetirementWire) -> Self {
        let (phase, body) = match wire {
            RetirementWire::Pending(PendingEnvelope { pending }) => {
                (NativeActorPhase::Pending, pending)
            }
            RetirementWire::Installed(body) => (NativeActorPhase::Installed, body),
        };
        let RetirementBody {
            actor,
            owner,
            source,
            scope,
            confirmed_session,
            ..
        } = body;
        Self {
            phase,
            actor,
            owner,
            source,
            scope,
            confirmed_session,
        }
    }
}
impl From<NativeActorRetirement> for RetirementWire {
    fn from(value: NativeActorRetirement) -> Self {
        let NativeActorRetirement {
            phase,
            actor,
            owner,
            source,
            scope,
            confirmed_session,
        } = value;
        let body = RetirementBody {
            actor,
            owner,
            source,
            scope,
            confirmed_session,
            _not_pending: NotPending,
        };
        match phase {
            NativeActorPhase::Pending => Self::Pending(PendingEnvelope { pending: body }),
            NativeActorPhase::Installed => Self::Installed(body),
        }
    }
}
impl NativeActorOwnership {
    pub(in crate::host) fn is_pending(&self) -> bool {
        self.phase == NativeActorPhase::Pending
    }
    pub(in crate::host) fn actor(&self) -> Uuid {
        self.actor
    }
    pub(in crate::host) fn owner(&self) -> &Record {
        &self.owner
    }
    pub(in crate::host) fn source(&self) -> &chat::Session {
        &self.source
    }
    pub(in crate::host) fn scope(&self) -> Result<&LaunchAccountScope, &str> {
        self.scope.as_ref().map_err(String::as_str)
    }
    /// The row an identity confirmation publishes: same phase, actor, owner
    /// and account; only the descriptor gains its confirmed conversation.
    pub(in crate::host) fn with_source(&self, source: &chat::Session) -> Self {
        Self {
            source: source.clone(),
            ..self.clone()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RetirementWire", into = "RetirementWire")]
pub(in crate::host) struct NativeActorRetirement {
    phase: NativeActorPhase,
    actor: Uuid,
    owner: Record,
    source: chat::Session,
    scope: Result<LaunchAccountScope, String>,
    confirmed_session: Option<String>,
}

impl NativeActorRetirement {
    pub(in crate::host) fn is_pending(&self) -> bool {
        self.phase == NativeActorPhase::Pending
    }
    pub(in crate::host) fn actor(&self) -> Uuid {
        self.actor
    }
    pub(in crate::host) fn owner(&self) -> &Record {
        &self.owner
    }
    pub(in crate::host) fn source(&self) -> &chat::Session {
        &self.source
    }
    pub(in crate::host) fn scope(&self) -> Result<&LaunchAccountScope, &str> {
        self.scope.as_ref().map_err(String::as_str)
    }
    pub(in crate::host) fn confirmed_session(&self) -> Option<&str> {
        self.confirmed_session.as_deref()
    }

    pub(in crate::host) fn decode(actor: Uuid, encoded: &str) -> Result<Self, SetupError> {
        if encoded.len() > MAX_RECEIPT_BYTES {
            return Err("Stored actor retirement exceeds its metadata bound".into());
        }
        let receipt: Self = serde_json::from_str(encoded)
            .map_err(|error| SetupError::Invalid(error.to_string()))?;
        receipt.validate().map_err(SetupError::Invalid)?;
        if receipt.actor != actor {
            return Err("Stored actor retirement belongs to another actor".into());
        }
        Ok(receipt)
    }

    fn validate(&self) -> Result<(), String> {
        let provider = self.source.launch.provider;
        let requires_uuid = chat::runtime::requires_uuid_session_id(provider);
        if self.actor.is_nil()
            || self.owner.kind != crate::daemon::holder_registry::Kind::Native
            || !crate::daemon::holder_registry::record_application_matches(&self.owner)
            || self.owner.terminal != self.source.id
            || !self
                .source
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && proof.boot_id == self.owner.boot)
            || !chat::runtime::supports_retained_json_lines(provider)
            || self.scope.as_ref().is_ok_and(|scope| {
                scope.provider != provider || !scope.canonical_home.is_absolute()
            })
            || !valid_continuity(&self.source, self.phase)
            || self.source.owned_codex_listener.is_some()
            || !self.source.has_valid_native_continuity()
            || (requires_uuid
                && self
                    .source
                    .launch
                    .session_id
                    .as_ref()
                    .is_some_and(|id| Uuid::parse_str(id).is_err()))
            || (requires_uuid
                && self
                    .confirmed_session
                    .as_ref()
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_err()))
            || self
                .source
                .launch
                .session_id
                .as_ref()
                .zip(self.confirmed_session.as_ref())
                .is_some_and(|(issued, confirmed)| issued != confirmed)
        {
            return Err(
                "Retained actor retirement has invalid exact source or physical account identity"
                    .into(),
            );
        }
        Ok(())
    }
}

fn valid_continuity(source: &chat::Session, phase: NativeActorPhase) -> bool {
    source.native_continuity.is_supported_retained_actor()
        || (phase == NativeActorPhase::Pending
            && matches!(
                source.native_continuity,
                chat::NativeContinuity::ReconnectOnly
            ))
}

// The issued actor core remains immutable. The authenticated helper and caller
// own conversation-reset lineage and pair replacement/removal checks; this row
// has no independent provider-reset or pair-stop proof and must not reject an
// acknowledged projection merely because its conversation or pair changed.
fn compatible_source(old: &chat::Session, new: &chat::Session) -> bool {
    old.id == new.id
        && old.launch.provider == new.launch.provider
        && old.launch.recipe.starts_the_same(&new.launch.recipe)
        && old.owned_codex_listener == new.owned_codex_listener
}

fn same_scope(
    left: &Result<LaunchAccountScope, String>,
    right: &Result<LaunchAccountScope, String>,
) -> bool {
    match (left, right) {
        (Ok(old), Ok(new)) => {
            old.provider == new.provider
                && old.canonical_home == new.canonical_home
                && old.device == new.device
                && old.inode == new.inode
        }
        (Err(old), Err(new)) => old == new,
        _ => false,
    }
}

/// Whether a later version wrote this row for a provider this one doesn't
/// have. Nothing this version runs can be the same conversation, so among the
/// rows of a boot, which are read to find that one, it says nothing.
pub(super) fn names_unknown_provider(encoded: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(encoded).is_ok_and(|row| {
        let provider = &row.get("pending").unwrap_or(&row)["source"]["launch"]["provider"];
        provider.is_string() && crate::agent::Provider::deserialize(provider).is_err()
    })
}

/// The pane and helper such a row names. An inspection of what still runs has
/// to count that helper, whatever it runs.
pub(in crate::host) fn unknown_providers_owner(
    encoded: &str,
) -> Option<(crate::model::TerminalId, Record)> {
    if !names_unknown_provider(encoded) {
        return None;
    }
    let row: serde_json::Value = serde_json::from_str(encoded).ok()?;
    let row = row.get("pending").unwrap_or(&row);
    Some((
        crate::model::TerminalId::deserialize(&row["source"]["id"]).ok()?,
        Record::deserialize(&row["owner"]).ok()?,
    ))
}

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("CREATE TABLE IF NOT EXISTS native_actor_ownerships(actor TEXT PRIMARY KEY, ownership TEXT NOT NULL) STRICT; CREATE TABLE IF NOT EXISTS native_actor_retirements(actor TEXT PRIMARY KEY REFERENCES native_actor_ownerships(actor), receipt TEXT NOT NULL) STRICT;")
        .map_err(|error| error.to_string())
}

/// Schema 50 names each ownership's allocation and kernel boot in indexed
/// columns, so a pane's owners and this boot's census are found without
/// decoding every historical row. Both read the ownership JSON in either
/// phase's wire shape. A row that is not JSON has neither, and every filtered
/// census read still returns it, so a damaged row stays an error rather than
/// a hidden owner.
pub(super) fn migrate_census_columns(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&format!(
        "ALTER TABLE native_actor_ownerships ADD COLUMN {CENSUS_ALLOCATION};
         ALTER TABLE native_actor_ownerships ADD COLUMN {CENSUS_BOOT};
         CREATE INDEX native_actor_ownerships_by_allocation
             ON native_actor_ownerships(allocation);
         CREATE INDEX native_actor_ownerships_by_boot ON native_actor_ownerships(boot);"
    ))
    .map_err(|error| error.to_string())
}

pub(super) const CENSUS_ALLOCATION: &str = "allocation TEXT GENERATED ALWAYS AS (
    CASE WHEN json_valid(ownership) THEN ifnull(
        json_extract(ownership, '$.pending.source.id'),
        json_extract(ownership, '$.source.id')) END) VIRTUAL";
pub(super) const CENSUS_BOOT: &str = "boot TEXT GENERATED ALWAYS AS (
    CASE WHEN json_valid(ownership) THEN ifnull(
        json_extract(ownership, '$.pending.owner.boot'),
        json_extract(ownership, '$.owner.boot')) END) VIRTUAL";

pub(super) const DOWNGRADE_CENSUS_COLUMNS: &str = "DROP INDEX native_actor_ownerships_by_boot;
     DROP INDEX native_actor_ownerships_by_allocation;
     ALTER TABLE native_actor_ownerships DROP COLUMN boot;
     ALTER TABLE native_actor_ownerships DROP COLUMN allocation;";

pub(super) const CENSUS_PAGE_BY_ALLOCATION: &str =
    "SELECT actor,ownership FROM native_actor_ownerships
     WHERE actor>?1 AND (allocation=?3 OR allocation IS NULL)
     ORDER BY actor LIMIT ?2";
pub(super) const CENSUS_PAGE_BY_BOOT: &str = "SELECT actor,ownership FROM native_actor_ownerships
     WHERE actor>?1 AND (boot=?3 OR boot IS NULL)
     ORDER BY actor LIMIT ?2";

/// Which ownership rows a census page reads. Every filter also returns rows
/// whose ownership is not JSON, which decoding then refuses.
#[derive(Clone, Copy, Debug)]
pub(in crate::host) enum ActorCensus<'a> {
    #[cfg(test)]
    Every,
    /// Rows recording this allocation as their source.
    Allocation(crate::model::TerminalId),
    /// Rows whose owner ran in this kernel boot.
    Boot(&'a crate::model::BootId),
}

// Shared shape checks for registration and authenticated metadata refresh.
// Refreshing an existing row does not revalidate or reselect its account path.
fn validate_actor_source(
    actor: Uuid,
    owner: &Record,
    source: &chat::Session,
    phase: NativeActorPhase,
) -> Result<(), String> {
    let provider = source.launch.provider;
    let requires_uuid = chat::runtime::requires_uuid_session_id(provider);
    if actor.is_nil()
        || owner.kind != crate::daemon::holder_registry::Kind::Native
        || !crate::daemon::holder_registry::record_application_matches(owner)
        || owner.terminal != source.id
        || !chat::runtime::supports_retained_json_lines(provider)
        || !source
            .proof
            .as_ref()
            .is_some_and(|proof| proof.is_complete() && proof.boot_id == owner.boot)
        || !valid_continuity(source, phase)
        || source.owned_codex_listener.is_some()
        || (requires_uuid
            && source
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| Uuid::parse_str(id).is_err()))
        || !source.has_valid_native_continuity()
    {
        return Err("Retained actor census has invalid authenticated ownership".into());
    }
    Ok(())
}

/// Separates an actor-local guard or validation refusal from a SQLite storage
/// failure so reconciliation can isolate one bad row without swallowing
/// database-wide write or I/O errors.
pub(in crate::host) enum ActorMutationError {
    ActorLocal(String),
    Storage(String),
}

impl ActorMutationError {
    pub(in crate::host) fn into_message(self) -> String {
        match self {
            Self::ActorLocal(error) | Self::Storage(error) => error,
        }
    }
}

impl Registry {
    /// Remove only the private census entry of a helper that the original
    /// waiter proved reaped without installation. Any installed, journaled,
    /// or semantically retired entry must retain its own authority.
    pub(in crate::host) fn forget_uninstalled_native_actor(
        &mut self,
        identity: &chat::runtime::ActorIdentity,
        source: &chat::Session,
    ) -> Result<(), String> {
        self.forget_uninstalled_native_actor_checked(identity, source)
            .map_err(ActorMutationError::into_message)
    }

    pub(in crate::host) fn forget_uninstalled_native_actor_checked(
        &mut self,
        identity: &chat::runtime::ActorIdentity,
        source: &chat::Session,
    ) -> Result<(), ActorMutationError> {
        let actor = identity.instance.to_string();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| ActorMutationError::Storage(error.to_string()))?;
        let encoded: Option<String> = tx
            .query_row(
                "SELECT ownership FROM native_actor_ownerships WHERE actor=?1",
                [&actor],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| ActorMutationError::Storage(error.to_string()))?;
        if let Some(encoded) = encoded {
            if encoded.len() > MAX_RECEIPT_BYTES {
                return Err(ActorMutationError::ActorLocal(
                    "Stored actor census exceeds its metadata bound".into(),
                ));
            }
            let entry: NativeActorOwnership = serde_json::from_str(&encoded)
                .map_err(|error| ActorMutationError::ActorLocal(error.to_string()))?;
            if entry.actor != identity.instance
                || !entry.owner.same_holder(&identity.record)
                || !entry.source.names_same_chat(source)
                || !entry.is_pending()
            {
                return Err(ActorMutationError::ActorLocal(
                    "A different or installed actor holds this census entry".into(),
                ));
            }
            let removed = tx
                .execute(
                    "DELETE FROM native_actor_ownerships WHERE actor=?1
                 AND NOT EXISTS(SELECT 1 FROM native_actor_cursors WHERE actor=?1)
                 AND NOT EXISTS(SELECT 1 FROM native_actor_retirements WHERE actor=?1)
                 AND NOT EXISTS(SELECT 1 FROM console_relaunches WHERE actor=?1)",
                    [&actor],
                )
                .map_err(|error| ActorMutationError::Storage(error.to_string()))?;
            if removed != 1 {
                return Err(ActorMutationError::ActorLocal(
                    "A durable outcome still needs its exact actor census entry".into(),
                ));
            }
        }
        tx.commit()
            .map_err(|error| ActorMutationError::Storage(error.to_string()))
    }

    /// Publish after authenticating installation/adoption and before exposing
    /// a handle that accepts input. This is a known-owner census, not launch
    /// authority; only that exact helper's authenticated route may refresh it.
    #[cfg(test)]
    pub(in crate::host) fn register_native_actor_ownership(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        scope: Result<&LaunchAccountScope, &str>,
    ) -> Result<(), String> {
        let prepared =
            PreparedNativeActorOwnership::prepare_installed(actor, owner, source, scope)?;
        self.register_prepared_native_actor_ownership(&prepared)
    }

    /// Publish an already-prepared ownership row after authenticating
    /// installation/adoption and before exposing a handle that accepts input.
    /// Callers prepare `prepared` before locking the registry so account-home
    /// revalidation never holds the registry mutex or SQLite write lock.
    pub(in crate::host) fn register_prepared_native_actor_ownership(
        &mut self,
        prepared: &PreparedNativeActorOwnership,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        register_native_actor_phase_in(&tx, prepared)?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Record exact authenticated cleanup intent before adoption/installation.
    /// This does not validate the current pathname or authorize history access.
    pub(in crate::host) fn register_pending_native_actor_ownership(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        scope: Result<&LaunchAccountScope, &str>,
    ) -> Result<(), String> {
        let prepared = PreparedNativeActorOwnership::prepare(
            actor,
            owner,
            source,
            scope,
            NativeActorPhase::Pending,
        )?;
        let ownership = &prepared.ownership;
        // An already-installed, unretired row matching (owner, source, scope)
        // identically is a no-op under Pending registration; satisfy it in one
        // read snapshot without opening a BEGIN IMMEDIATE write transaction.
        let existing: Option<(String, bool)> = self
            .db
            .query_row(
                "SELECT o.ownership, EXISTS(SELECT 1 FROM native_actor_retirements r WHERE r.actor = o.actor) \
                 FROM native_actor_ownerships o WHERE o.actor = ?1",
                [actor.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((encoded, retired)) = existing
            && !retired
            && encoded.len() <= MAX_RECEIPT_BYTES
            && let Ok(existing) = serde_json::from_str::<NativeActorOwnership>(&encoded)
            && !existing.is_pending()
            && existing.actor == actor
            && existing.owner == ownership.owner
            && existing.source == ownership.source
            && existing.scope == ownership.scope
        {
            return Ok(());
        }
        self.register_prepared_native_actor_ownership(&prepared)
    }

    /// Refresh helper-authenticated metadata of an existing installed actor.
    /// The captured physical scope remains unchanged, including after its path
    /// disappears. This neither installs a writer nor promotes cleanup intent.
    pub(in crate::host) fn confirm_native_actor_identity(
        &mut self,
        expected: &NativeActorOwnership,
        source: &chat::Session,
    ) -> Result<(), String> {
        if expected.is_pending()
            || source.launch.session_id.is_none()
            || !compatible_source(&expected.source, source)
        {
            return Err("Retained metadata does not match its installed actor".into());
        }
        validate_actor_source(
            expected.actor,
            &expected.owner,
            source,
            NativeActorPhase::Installed,
        )?;
        let next = expected.with_source(source);
        let encoded = serde_json::to_string(&next).map_err(|error| error.to_string())?;
        if encoded.len() > MAX_RECEIPT_BYTES {
            return Err("Retained actor census exceeds its metadata bound".into());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current: Option<String> = tx
            .query_row(
                "SELECT ownership FROM native_actor_ownerships WHERE actor=?1",
                [expected.actor.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let current = current.ok_or("Retained metadata lost its installed actor")?;
        if current.len() > MAX_RECEIPT_BYTES {
            return Err("Stored actor census exceeds its metadata bound".into());
        }
        let current: NativeActorOwnership =
            serde_json::from_str(&current).map_err(|error| error.to_string())?;
        let retired: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM native_actor_retirements WHERE actor=?1)",
                [expected.actor.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if current != *expected || retired {
            return Err("Retained metadata ownership changed before publication".into());
        }
        tx.execute(
            "UPDATE native_actor_ownerships SET ownership=?2 WHERE actor=?1",
            params![expected.actor.to_string(), encoded],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Exact bounded census lookup. Absence is distinct from an unreadable row;
    /// callers must not turn a decode failure into unknown-owner permission.
    pub(in crate::host) fn native_actor_ownership(
        &self,
        actor: Uuid,
    ) -> Result<Option<NativeActorOwnership>, String> {
        self.native_actor_ownership_for_start(actor)
            .map_err(|error| error.to_string())
    }

    pub(in crate::host) fn native_actor_ownership_for_start(
        &self,
        actor: Uuid,
    ) -> Result<Option<NativeActorOwnership>, SetupError> {
        let encoded: Option<String> = self
            .db
            .query_row(
                "SELECT ownership FROM native_actor_ownerships WHERE actor=?1",
                [actor.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(read_error)?;
        encoded
            .map(|encoded| {
                if encoded.len() > MAX_RECEIPT_BYTES {
                    return Err("Stored actor census exceeds its metadata bound".into());
                }
                let ownership: NativeActorOwnership = serde_json::from_str(&encoded)
                    .map_err(|error| SetupError::Invalid(error.to_string()))?;
                if ownership.actor != actor || ownership.actor.is_nil() {
                    return Err("Stored actor census key changed its identity".into());
                }
                Ok(ownership)
            })
            .transpose()
    }

    /// Unfiltered census for assertions that span boots and allocations.
    #[cfg(test)]
    pub(in crate::host) fn native_actor_ownerships(
        &self,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<NativeActorOwnership>, String> {
        self.native_actor_ownerships_in(after, limit, ActorCensus::Every)
    }

    /// Pending actor ownership rows whose allocation still has an unconfirmed
    /// `agent_launches` row, so startup can prove whether their uninstalled
    /// helpers have already ended.
    pub(in crate::host) fn pending_launch_native_actor_ownerships(
        &self,
    ) -> Result<Vec<NativeActorOwnership>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT o.actor, o.ownership
                 FROM native_actor_ownerships o
                 JOIN agent_launches l ON l.session_id = o.allocation
                 WHERE o.allocation IS NOT NULL",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|error| error.to_string())?;
        let mut pending = Vec::new();
        for (actor, encoded) in rows {
            if encoded.len() > MAX_RECEIPT_BYTES {
                continue;
            }
            let Ok(ownership) = serde_json::from_str::<NativeActorOwnership>(&encoded) else {
                continue;
            };
            if ownership.actor.to_string() != actor || ownership.actor.is_nil() {
                continue;
            }
            if ownership.is_pending() {
                pending.push(ownership);
            }
        }
        Ok(pending)
    }

    /// [`Self::native_actor_ownership_page`] for callers that report text.
    pub(in crate::host) fn native_actor_ownerships_in(
        &self,
        after: Option<Uuid>,
        limit: usize,
        census: ActorCensus<'_>,
    ) -> Result<Vec<NativeActorOwnership>, String> {
        self.native_actor_ownership_page(after, limit, census)
            .map_err(|error| error.to_string())
    }

    /// One keyset page of the census, narrowed by its indexed allocation or
    /// boot column so other panes' and boots' rows are not decoded. The
    /// caller still checks the decoded allocation, boot and exact receipt.
    pub(in crate::host) fn native_actor_ownership_page(
        &self,
        after: Option<Uuid>,
        limit: usize,
        census: ActorCensus<'_>,
    ) -> Result<Vec<NativeActorOwnership>, SetupError> {
        if !(1..=128).contains(&limit) {
            return Err("Retained actor census page must contain between one and 128 rows".into());
        }
        let mut after = after.map(|id| id.to_string()).unwrap_or_default();
        let (sql, key) = match census {
            #[cfg(test)]
            ActorCensus::Every => (
                "SELECT actor,ownership FROM native_actor_ownerships
                 WHERE actor>?1 AND ?3 IS NULL ORDER BY actor LIMIT ?2",
                None,
            ),
            ActorCensus::Allocation(allocation) => {
                (CENSUS_PAGE_BY_ALLOCATION, Some(allocation.to_string()))
            }
            ActorCensus::Boot(boot) => (CENSUS_PAGE_BY_BOOT, Some(boot.to_string())),
        };
        let mut statement = self.db.prepare_cached(sql).map_err(read_error)?;
        loop {
            let rows = statement
                .query_map(params![after, limit as i64, key], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(read_error)?;
            let Some((last, _)) = rows.last() else {
                return Ok(Vec::new());
            };
            after.clone_from(last);
            let mut page = Vec::with_capacity(rows.len());
            for (actor, encoded) in rows {
                if encoded.len() > MAX_RECEIPT_BYTES {
                    return Err("Stored actor census exceeds its metadata bound".into());
                }
                let ownership: NativeActorOwnership = match serde_json::from_str(&encoded) {
                    Ok(ownership) => ownership,
                    Err(_)
                        if matches!(census, ActorCensus::Boot(_))
                            && names_unknown_provider(&encoded) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(SetupError::Invalid(error.to_string())),
                };
                if ownership.actor.to_string() != actor || ownership.actor.is_nil() {
                    return Err("Stored actor census key changed its identity".into());
                }
                page.push(ownership);
            }
            // Callers take an empty page for the end of the census.
            if !page.is_empty() {
                return Ok(page);
            }
        }
    }

    /// The most recently registered ownership of allocation `terminal` by an
    /// owner from a boot other than `boot`. Registration order is the table's
    /// row order: refreshing an ownership updates its row in place.
    pub(in crate::host) fn newest_native_actor_ownership_for_start(
        &self,
        terminal: crate::model::TerminalId,
        boot: &crate::model::BootId,
    ) -> Result<Option<NativeActorOwnership>, SetupError> {
        // The indexed allocation only spares decoding other allocations'
        // rows, and is rechecked below.
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT actor,ownership FROM native_actor_ownerships
                 WHERE allocation=?1 OR allocation IS NULL ORDER BY rowid DESC",
            )
            .map_err(read_error)?;
        let mut rows = statement
            .query([terminal.to_string()])
            .map_err(read_error)?;
        while let Some(row) = rows.next().map_err(read_error)? {
            let actor: String = row.get(0).map_err(read_error)?;
            let encoded: String = row.get(1).map_err(read_error)?;
            if encoded.len() > MAX_RECEIPT_BYTES {
                return Err("Stored actor census exceeds its metadata bound".into());
            }
            let ownership: NativeActorOwnership = serde_json::from_str(&encoded)
                .map_err(|error| SetupError::Invalid(error.to_string()))?;
            if ownership.actor.to_string() != actor || ownership.actor.is_nil() {
                return Err("Stored actor census key changed its identity".into());
            }
            if ownership.source.id == terminal && ownership.owner.boot != *boot {
                return Ok(Some(ownership));
            }
        }
        Ok(None)
    }

    /// Every owner the census registered for allocation `terminal`, under its
    /// conversation or as its own allocation, each with whether its retirement
    /// is recorded: the roster the upgrade inspector reads from the store
    /// file, read here through the daemon's own connection.
    pub(in crate::host) fn native_actor_owners_of(
        &self,
        terminal: crate::model::TerminalId,
    ) -> Result<Vec<(Record, bool)>, String> {
        // As above, the index only spares decoding other allocations' rows.
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT o.actor,o.ownership,r.actor IS NOT NULL FROM native_actor_ownerships o
                 LEFT JOIN native_actor_retirements r ON r.actor=o.actor
                 WHERE o.allocation=?1 OR o.allocation IS NULL ORDER BY o.rowid",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = statement
            .query([terminal.to_string()])
            .map_err(|e| e.to_string())?;
        let mut owners = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let actor: String = row.get(0).map_err(|e| e.to_string())?;
            let encoded: String = row.get(1).map_err(|e| e.to_string())?;
            let retired: bool = row.get(2).map_err(|e| e.to_string())?;
            if encoded.len() > MAX_RECEIPT_BYTES {
                return Err("Stored actor census exceeds its metadata bound".into());
            }
            let ownership: NativeActorOwnership =
                serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
            if ownership.actor.to_string() != actor || ownership.actor.is_nil() {
                return Err("Stored actor census key changed its identity".into());
            }
            if ownership.source.id == terminal || ownership.owner.terminal == terminal {
                owners.push((ownership.owner, retired));
            }
        }
        Ok(owners)
    }

    /// Call only after the authenticated handle's finish_retained_close proves
    /// semantic/loss ACK, exact helper disappearance and discovery retirement.
    /// A completed provider, Stop ACK or an absent socket is never sufficient.
    pub(in crate::host) fn commit_native_actor_retirement(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        scope: Result<&LaunchAccountScope, &str>,
        confirmed_session: Option<&str>,
    ) -> Result<(), String> {
        self.commit_native_actor_retirement_checked(actor, owner, source, scope, confirmed_session)
            .map_err(ActorMutationError::into_message)
    }

    pub(in crate::host) fn commit_native_actor_retirement_checked(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        scope: Result<&LaunchAccountScope, &str>,
        confirmed_session: Option<&str>,
    ) -> Result<(), ActorMutationError> {
        let scope = scope
            .cloned()
            .map_err(|reason| reason.chars().take(4096).collect::<String>());
        let mut receipt = NativeActorRetirement {
            phase: NativeActorPhase::Installed,
            actor,
            owner: owner.clone(),
            source: source.clone(),
            scope,
            confirmed_session: confirmed_session.map(str::to_owned),
        };
        // Preserve the original captured physical tuple even if its pathname
        // was externally removed/replaced after startup. This records process
        // retirement, not current read/delete authority. The deletion permit
        // separately validates its selected current target under reservation.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ActorMutationError::Storage(e.to_string()))?;
        let known: Option<String> = tx
            .query_row(
                "SELECT ownership FROM native_actor_ownerships WHERE actor=?1",
                [actor.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ActorMutationError::Storage(e.to_string()))?;
        let known = known.ok_or_else(|| {
            ActorMutationError::ActorLocal(
                "The retiring actor has no authenticated durable census registration".into(),
            )
        })?;
        if known.len() > MAX_RECEIPT_BYTES {
            return Err(ActorMutationError::ActorLocal(
                "Stored actor census exceeds its metadata bound".into(),
            ));
        }
        let known: NativeActorOwnership = serde_json::from_str(&known)
            .map_err(|e| ActorMutationError::ActorLocal(e.to_string()))?;
        receipt.phase = known.phase;
        receipt.validate().map_err(ActorMutationError::ActorLocal)?;
        let encoded = serde_json::to_string(&receipt)
            .map_err(|e| ActorMutationError::ActorLocal(e.to_string()))?;
        if encoded.len() > MAX_RECEIPT_BYTES {
            return Err(ActorMutationError::ActorLocal(
                "Retained actor retirement exceeds its metadata bound".into(),
            ));
        }
        if known.actor != actor
            || !known.owner.same_holder(owner)
            || !compatible_source(&known.source, source)
            || !same_scope(&known.scope, &receipt.scope)
        {
            return Err(ActorMutationError::ActorLocal(
                "The retirement proof changed its registered helper or physical account".into(),
            ));
        }
        let existing: Option<String> = tx
            .query_row(
                "SELECT receipt FROM native_actor_retirements WHERE actor=?1",
                [actor.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| ActorMutationError::Storage(e.to_string()))?;
        if let Some(existing) = existing {
            // Another version may have written it, and in other words.
            if serde_json::from_str::<NativeActorRetirement>(&existing)
                .map_err(|e| ActorMutationError::ActorLocal(e.to_string()))?
                != receipt
            {
                return Err(ActorMutationError::ActorLocal(
                    "Retained actor retirement changed an already committed exact proof".into(),
                ));
            }
        } else {
            tx.execute(
                "INSERT INTO native_actor_retirements(actor,receipt) VALUES (?1,?2)",
                params![actor.to_string(), encoded],
            )
            .map_err(|e| ActorMutationError::Storage(e.to_string()))?;
        }
        // Exact provider retirement also ends a pending view replacement.
        // Its console intent must never revive an explicitly closed agent.
        tx.execute(
            "DELETE FROM console_relaunches WHERE actor=?1",
            [actor.to_string()],
        )
        .map_err(|e| ActorMutationError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| ActorMutationError::Storage(e.to_string()))
    }

    /// Evidence for this exact actor only. The caller still needs a mutation
    /// reservation and a fresh complete account/session ownership census.
    pub(in crate::host) fn native_actor_retirement(
        &self,
        actor: Uuid,
    ) -> Result<Option<NativeActorRetirement>, String> {
        self.native_actor_retirement_for_start(actor)
            .map_err(|error| error.to_string())
    }

    pub(in crate::host) fn native_actor_retirement_for_start(
        &self,
        actor: Uuid,
    ) -> Result<Option<NativeActorRetirement>, SetupError> {
        let encoded: Option<String> = self
            .db
            .query_row(
                "SELECT receipt FROM native_actor_retirements WHERE actor=?1",
                [actor.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(read_error)?;
        encoded
            .map(|encoded| NativeActorRetirement::decode(actor, &encoded))
            .transpose()
    }
}

/// Validated and serialized ownership row prepared before taking the registry
/// mutex or SQLite write transaction so account-home revalidation never holds
/// either lock.
pub(in crate::host) struct PreparedNativeActorOwnership {
    ownership: NativeActorOwnership,
    encoded: String,
}

impl PreparedNativeActorOwnership {
    pub(in crate::host) fn prepare_installed(
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        scope: Result<&LaunchAccountScope, &str>,
    ) -> Result<Self, String> {
        Self::prepare(actor, owner, source, scope, NativeActorPhase::Installed)
    }

    fn prepare(
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        scope: Result<&LaunchAccountScope, &str>,
        phase: NativeActorPhase,
    ) -> Result<Self, String> {
        validate_actor_source(actor, owner, source, phase)?;
        let scope = match scope {
            Ok(scope)
                if scope.provider == source.launch.provider
                    && scope.canonical_home.is_absolute() =>
            {
                if phase == NativeActorPhase::Installed {
                    scope.revalidate()?;
                }
                Ok(scope.clone())
            }
            Ok(_) => return Err("Retained actor census account provider changed".into()),
            Err(reason) => Err(reason.chars().take(4096).collect()),
        };
        let ownership = NativeActorOwnership {
            phase,
            actor,
            owner: owner.clone(),
            source: source.clone(),
            scope,
        };
        let encoded = serde_json::to_string(&ownership).map_err(|e| e.to_string())?;
        if encoded.len() > MAX_RECEIPT_BYTES {
            return Err("Retained actor census exceeds its metadata bound".into());
        }
        Ok(Self { ownership, encoded })
    }

    pub(super) fn source(&self) -> &chat::Session {
        &self.ownership.source
    }
}

pub(super) fn register_native_actor_phase_in(
    tx: &rusqlite::Transaction<'_>,
    prepared: &PreparedNativeActorOwnership,
) -> Result<(), String> {
    let ownership = &prepared.ownership;
    let actor = ownership.actor;
    let owner = &ownership.owner;
    let source = &ownership.source;
    let phase = ownership.phase;
    let previous: Option<String> = tx
        .query_row(
            "SELECT ownership FROM native_actor_ownerships WHERE actor=?1",
            [actor.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some(previous) = previous {
        if previous.len() > MAX_RECEIPT_BYTES {
            return Err("Stored actor census exceeds its metadata bound".into());
        }
        let previous: NativeActorOwnership =
            serde_json::from_str(&previous).map_err(|e| e.to_string())?;
        if previous.actor != actor
            || !previous.owner.same_holder(owner)
            || previous.source.id != source.id
        {
            return Err("Retained actor census changed its exact helper".into());
        }
        if !same_scope(&previous.scope, &ownership.scope) {
            return Err("Retained actor census changed its captured physical account".into());
        }
        // A repeated pending discovery may contain the original pre-ID
        // descriptor even after a successful installation. Never regress it.
        let compatible = if phase == NativeActorPhase::Pending && !previous.is_pending() {
            compatible_source(source, &previous.source)
        } else {
            compatible_source(&previous.source, source)
        };
        if !compatible {
            return Err("Retained actor census changed its immutable source".into());
        }
        let retired: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM native_actor_retirements WHERE actor=?1)",
                [actor.to_string()],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if retired {
            return Err("A finally retired actor cannot be registered as a new writer".into());
        }
        if phase == NativeActorPhase::Pending {
            // A cleanup intent is immutable, including its original raw
            // source. A current authenticated projection may only promote
            // it through the Installed path.
            return Ok(());
        }
    }
    tx.execute(
        "INSERT INTO native_actor_ownerships(actor,ownership) VALUES (?1,?2) ON CONFLICT(actor) DO UPDATE SET ownership=excluded.ownership",
        params![actor.to_string(), &prepared.encoded],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    // Exact a96 ownership/retirement field layout: serde accepted unknown fields.
    // Do not reuse the current payload as an old-reader oracle.
    #[derive(Debug, Serialize, Deserialize)]
    struct LegacyOwnership {
        actor: Uuid,
        owner: Record,
        source: chat::Session,
        scope: Result<LaunchAccountScope, String>,
    }
    #[derive(Debug, Serialize, Deserialize)]
    struct LegacyRetirement {
        actor: Uuid,
        owner: Record,
        source: chat::Session,
        scope: Result<LaunchAccountScope, String>,
        confirmed_session: Option<String>,
    }

    pub(in crate::host::model) fn fixture(
        root: &std::path::Path,
    ) -> (Uuid, Record, chat::Session, LaunchAccountScope) {
        let actor = Uuid::new_v4();
        let proof = crate::model::HostSessionProof {
            host_session_id: "retirement".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let id = crate::model::TerminalId::new();
        let source = chat::Session {
            id,
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                session_id: None,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec![],
                    working_directory: root.into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        let owner = Record {
            version: 4,
            build: None,
            kind: crate::daemon::holder_registry::Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id,
            terminal: id,
            holder: crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            root: crate::daemon::holder_registry::Process { pid: 43, start: 2 },
        };
        let metadata = std::fs::metadata(root).unwrap();
        let scope = LaunchAccountScope {
            provider: crate::agent::Provider::Claude,
            canonical_home: root.canonicalize().unwrap(),
            device: metadata.dev(),
            inode: metadata.ino(),
            registered_id: None,
            purge_ids: Vec::new(),
        };
        (actor, owner, source, scope)
    }

    #[test]
    fn startup_reads_preserve_locked_database_recovery() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("registry");
        let mut registry = Registry::at(&path).unwrap();
        let (actor, owner, source, scope) = fixture(directory.path());
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        // A real SQLite read lock fails before any evidence can be decoded.
        // Release that external condition and the same exact lookup succeeds.
        registry
            .db
            .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=0;")
            .unwrap();
        let blocker = rusqlite::Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        assert!(matches!(
            registry.native_actor_ownership_for_start(actor),
            Err(SetupError::Unavailable(_))
        ));
        assert!(matches!(
            registry.native_actor_ownership_page(None, 128, ActorCensus::Boot(&owner.boot)),
            Err(SetupError::Unavailable(_))
        ));
        assert!(matches!(
            registry.native_actor_retirement_for_start(actor),
            Err(SetupError::Unavailable(_))
        ));
        assert!(matches!(
            super::super::views::occupied_for_start(&registry.db),
            Err(SetupError::Unavailable(_))
        ));
        let later_boot = crate::model::BootId::from("later-boot");
        assert!(matches!(
            registry.newest_native_actor_ownership_for_start(source.id, &later_boot),
            Err(SetupError::Unavailable(_))
        ));
        blocker.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(
            registry
                .native_actor_ownership_for_start(actor)
                .unwrap()
                .unwrap()
                .source(),
            &source
        );
        assert_eq!(
            registry
                .native_actor_ownership_page(None, 128, ActorCensus::Boot(&owner.boot))
                .unwrap()
                .len(),
            1
        );
        assert!(
            registry
                .native_actor_retirement_for_start(actor)
                .unwrap()
                .is_none()
        );
        assert!(
            super::super::views::occupied_for_start(&registry.db)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            registry
                .newest_native_actor_ownership_for_start(source.id, &later_boot)
                .unwrap()
                .unwrap()
                .source(),
            &source
        );
    }

    #[test]
    fn startup_reads_reject_corrupt_ownership_and_receipt_evidence() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, source, scope) = fixture(directory.path());
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
        registry
            .db
            .execute(
                "UPDATE native_actor_ownerships SET ownership=?1",
                [format!("{{{}", source.id)],
            )
            .unwrap();
        assert!(matches!(
            registry.native_actor_ownership_for_start(actor),
            Err(SetupError::Invalid(_))
        ));
        assert!(matches!(
            registry.native_actor_ownership_page(None, 128, ActorCensus::Boot(&owner.boot)),
            Err(SetupError::Invalid(_))
        ));
        assert!(matches!(
            registry.newest_native_actor_ownership_for_start(
                source.id,
                &crate::model::BootId::from("later-boot"),
            ),
            Err(SetupError::Invalid(_))
        ));
        registry
            .db
            .execute("UPDATE native_actor_retirements SET receipt='{'", [])
            .unwrap();
        assert!(matches!(
            registry.native_actor_retirement_for_start(actor),
            Err(SetupError::Invalid(_))
        ));
        registry
            .db
            .execute("DROP TABLE native_actor_retirements", [])
            .unwrap();
        assert!(matches!(
            registry.native_actor_retirement_for_start(actor),
            Err(SetupError::Invalid(_))
        ));
    }

    /// Root's serialized build lane runs this producer before the actual a96
    /// Registry load/register/retire/reconcile controls. It never launches a helper.
    #[test]
    #[ignore = "explicit typed old-reader fixture export"]
    fn export_pending_old_reader_fixture() {
        let root = std::path::PathBuf::from(
            std::env::var_os("CAGENTS_TEST_PENDING_READER_FIXTURE").expect(
                "CAGENTS_TEST_PENDING_READER_FIXTURE must name the fixture output directory",
            ),
        );
        assert!(
            root.is_absolute(),
            "fixture destination must be explicit and absolute"
        );
        std::fs::create_dir_all(&root).unwrap();
        let (_, owner, mut source, scope) = fixture(&root);
        let actor = Uuid::parse_str("00000000-0000-4000-8000-000000000100").unwrap();
        source.native_continuity = chat::NativeContinuity::ReconnectOnly;
        let ownership = NativeActorOwnership {
            phase: NativeActorPhase::Pending,
            actor,
            owner: owner.clone(),
            source: source.clone(),
            scope: Ok(scope.clone()),
        };
        let retirement = NativeActorRetirement {
            phase: NativeActorPhase::Pending,
            actor,
            owner,
            source,
            scope: Ok(scope),
            confirmed_session: None,
        };
        retirement.validate().unwrap();
        std::fs::write(
            root.join("ownership.json"),
            serde_json::to_vec(&ownership).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("retirement.json"),
            serde_json::to_vec(&retirement).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn census_accepts_authenticated_conversation_reset_projection_for_registration_and_retirement()
    {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, mut source, scope) = fixture(directory.path());
        source.launch.session_id = Some("11111111-1111-4111-8111-111111111111".into());
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        // The authenticated helper/caller selects this reset projection. This
        // exercises census persistence, not provider parsing or native execution.
        let mut reset = source.clone();
        reset.launch.session_id = Some("22222222-2222-4222-8222-222222222222".into());
        registry
            .register_native_actor_ownership(actor, &owner, &reset, Ok(&scope))
            .unwrap();
        assert_eq!(
            registry
                .native_actor_ownership(actor)
                .unwrap()
                .unwrap()
                .source(),
            &reset
        );
        registry
            .commit_native_actor_retirement(
                actor,
                &owner,
                &reset,
                Ok(&scope),
                reset.launch.session_id.as_deref(),
            )
            .unwrap();
        let retired = registry.native_actor_retirement(actor).unwrap().unwrap();
        assert_eq!(retired.source(), &reset);
        assert_eq!(
            retired.confirmed_session(),
            reset.launch.session_id.as_deref()
        );

        // Retirement can be the first publication after the acknowledged reset.
        let (other_actor, other_owner, mut original, other_scope) = fixture(directory.path());
        original.launch.session_id = source.launch.session_id.clone();
        registry
            .register_native_actor_ownership(other_actor, &other_owner, &original, Ok(&other_scope))
            .unwrap();
        original.launch.session_id = reset.launch.session_id.clone();
        registry
            .commit_native_actor_retirement(
                other_actor,
                &other_owner,
                &original,
                Ok(&other_scope),
                original.launch.session_id.as_deref(),
            )
            .unwrap();
        assert_eq!(
            registry
                .native_actor_retirement(other_actor)
                .unwrap()
                .unwrap()
                .source(),
            &original
        );

        let (invalid_actor, invalid_owner, mut invalid, invalid_scope) = fixture(directory.path());
        invalid.launch.session_id = Some("invalid-uuid".into());
        assert!(
            registry
                .register_native_actor_ownership(
                    invalid_actor,
                    &invalid_owner,
                    &invalid,
                    Ok(&invalid_scope)
                )
                .is_err(),
            "each projection still requires a valid UUID"
        );
    }

    #[test]
    fn census_accepts_authenticated_pair_projection_and_unpair_without_changing_actor_core() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, mut source, scope) = fixture(directory.path());
        let first = source.proof.clone().unwrap();
        source.terminal = Some(Box::new(crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: source.launch.recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: first.host_session_id,
                boot_id: first.boot_id,
                host_incarnation: first.host_incarnation,
            },
        }));
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        let mut current = source.clone();
        let proof = current.proof.as_mut().unwrap();
        proof.host_incarnation = "successor".into();
        current.terminal.as_mut().unwrap().continuity = crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        registry
            .register_native_actor_ownership(actor, &owner, &current, Ok(&scope))
            .unwrap();
        current.terminal = None;
        registry
            .register_native_actor_ownership(actor, &owner, &current, Ok(&scope))
            .unwrap();
        assert_eq!(
            registry
                .native_actor_ownership(actor)
                .unwrap()
                .unwrap()
                .source(),
            &current
        );
        current
            .launch
            .recipe
            .arguments
            .push("--replace-issued-recipe".into());
        assert!(
            registry
                .register_native_actor_ownership(actor, &owner, &current, Ok(&scope))
                .is_err()
        );
    }

    #[test]
    fn keyed_ownership_distinguishes_absence_corruption_and_exact_pending() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, source, scope) = fixture(directory.path());
        assert!(registry.native_actor_ownership(actor).unwrap().is_none());
        registry
            .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        let ownership = registry.native_actor_ownership(actor).unwrap().unwrap();
        assert!(ownership.is_pending());
        assert_eq!(ownership.owner(), &owner);
        assert_eq!(ownership.source(), &source);
        let mut wrong = ownership.clone();
        wrong.actor = Uuid::new_v4();
        registry
            .db
            .execute(
                "UPDATE native_actor_ownerships SET ownership=?1 WHERE actor=?2",
                params![serde_json::to_string(&wrong).unwrap(), actor.to_string()],
            )
            .unwrap();
        assert!(registry.native_actor_ownership(actor).is_err());
        registry
            .db
            .execute(
                "UPDATE native_actor_ownerships SET ownership=?1 WHERE actor=?2",
                params![" ".repeat(MAX_RECEIPT_BYTES + 1), actor.to_string()],
            )
            .unwrap();
        assert!(registry.native_actor_ownership(actor).is_err());
    }

    #[test]
    fn pending_wire_roundtrips_raw_source_and_legacy_reader_fails_closed() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("registry");
        let mut registry = Registry::at(&path).unwrap();
        let (actor, owner, mut source, scope) = fixture(directory.path());
        source.native_continuity = chat::NativeContinuity::ReconnectOnly;
        registry
            .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        registry
            .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        let row = registry
            .native_actor_ownerships(None, 128)
            .unwrap()
            .pop()
            .unwrap();
        assert!(row.is_pending());
        assert_eq!(row.source(), &source);
        let encoded = serde_json::to_string(&row).unwrap();
        assert!(
            serde_json::from_str::<LegacyOwnership>(&encoded).is_err(),
            "legacy reader must refuse cleanup-only rows"
        );
        assert_eq!(
            serde_json::from_str::<NativeActorOwnership>(&encoded).unwrap(),
            row
        );
        let mut hybrid = serde_json::to_value(&row).unwrap();
        hybrid.as_object_mut().unwrap().extend(
            serde_json::to_value(OwnershipBody {
                actor,
                owner: owner.clone(),
                source: source.clone(),
                scope: Ok(scope.clone()),
                _not_pending: NotPending,
            })
            .unwrap()
            .as_object()
            .unwrap()
            .clone(),
        );
        assert!(
            serde_json::from_value::<NativeActorOwnership>(hybrid).is_err(),
            "ambiguous pending/installed authority must fail closed"
        );
        assert!(
            serde_json::from_value::<NativeActorOwnership>(
                serde_json::json!({"future_phase": {"actor": actor}})
            )
            .is_err()
        );
        let mut refreshed = source.clone();
        refreshed.proof.as_mut().unwrap().host_incarnation = "next".into();
        refreshed.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        registry
            .register_pending_native_actor_ownership(actor, &owner, &refreshed, Ok(&scope))
            .unwrap();
        assert_eq!(
            registry.native_actor_ownerships(None, 128).unwrap(),
            vec![row.clone()],
            "pending refresh cannot rewrite original cleanup evidence"
        );

        drop(registry);
        let registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.native_actor_ownerships(None, 128).unwrap(),
            vec![row]
        );
    }

    #[test]
    fn pending_promotes_once_and_never_downgrades_or_changes_exact_identity() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, installed, scope) = fixture(directory.path());
        let mut pending = installed.clone();
        pending.native_continuity = chat::NativeContinuity::ReconnectOnly;
        registry
            .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
            .unwrap();
        let mut wrong = scope.clone();
        wrong.inode += 1;
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&wrong))
                .is_err()
        );
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &pending, Err("lost scope"))
                .is_err()
        );
        let mut wrong_owner = owner.clone();
        wrong_owner.root.start += 1;
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &wrong_owner, &pending, Ok(&scope))
                .is_err()
        );
        let mut wrong_source = pending.clone();
        wrong_source
            .launch
            .recipe
            .arguments
            .push("--changed".into());
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &wrong_source, Ok(&scope))
                .is_err()
        );
        assert!(
            registry
                .register_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
                .is_err()
        );
        registry
            .register_native_actor_ownership(actor, &owner, &installed, Ok(&scope))
            .unwrap();
        registry
            .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
            .unwrap();
        let row = registry
            .native_actor_ownerships(None, 128)
            .unwrap()
            .pop()
            .unwrap();
        assert!(!row.is_pending());
        assert_eq!(row.source(), &installed);
        let encoded = serde_json::to_string(&row).unwrap();
        let legacy: LegacyOwnership = serde_json::from_str(&encoded).unwrap();
        let mut with_unknown = serde_json::to_value(&legacy).unwrap();
        with_unknown
            .as_object_mut()
            .unwrap()
            .insert("unknown_to_a96".into(), serde_json::json!(true));
        assert!(
            serde_json::from_value::<LegacyOwnership>(with_unknown).is_ok(),
            "the a96 decoder accepted unknown fields"
        );
        assert_eq!(
            encoded,
            serde_json::to_string(&legacy).unwrap(),
            "installed wire must stay exactly legacy"
        );
        assert!(
            !serde_json::from_str::<NativeActorOwnership>(&encoded)
                .unwrap()
                .is_pending()
        );
    }

    /// Another version saves and repeats what it knows of a chat and its
    /// helper, which can be less than this one does.
    #[test]
    fn a_row_another_version_wrote_still_names_its_helper() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, source, scope) = fixture(directory.path());
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        let mut known = owner.clone();
        known.version += 1;
        let mut more = source.clone();
        more.launch.draft_model = Some(Box::new(crate::model::ChatDraftModel {
            session: source.id,
            provider: source.launch.provider,
            model: Some("later".into()),
            reasoning: None,
        }));
        registry
            .register_native_actor_ownership(actor, &known, &more, Ok(&scope))
            .unwrap();
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
    }

    /// A row that says more than this version knows must not fail the rows it
    /// is read with, whichever phase it is in.
    #[test]
    fn what_a_later_version_adds_to_a_row_costs_no_row() {
        fn add(registry: &Registry, table: &str, column: &str, actor: Uuid) {
            let encoded: String = registry
                .db
                .query_row(
                    &format!("SELECT {column} FROM {table} WHERE actor=?1"),
                    [actor.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            let mut row: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            let body = match row.get("pending") {
                Some(_) => &mut row["pending"],
                None => &mut row,
            };
            body["later"] = serde_json::json!({"said": 1});
            body["source"]["later"] = serde_json::json!(["said"]);
            body["owner"]["later"] = serde_json::json!("said");
            registry
                .db
                .execute(
                    &format!("UPDATE {table} SET {column}=?1 WHERE actor=?2"),
                    params![row.to_string(), actor.to_string()],
                )
                .unwrap();
        }
        for pending in [false, true] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
            let (actor, owner, source, scope) = fixture(directory.path());
            if pending {
                registry.register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            } else {
                registry.register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            }
            .unwrap();
            add(&registry, "native_actor_ownerships", "ownership", actor);
            let page = registry.native_actor_ownerships(None, 128).unwrap();
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].is_pending(), pending);
            assert_eq!(page[0].source(), &source);

            registry
                .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
                .unwrap();
            add(&registry, "native_actor_retirements", "receipt", actor);
            registry
                .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
                .unwrap();
            let retired = registry.native_actor_retirement(actor).unwrap().unwrap();
            assert_eq!(retired.is_pending(), pending);
            assert_eq!(retired.owner(), &owner);
        }
    }

    /// Going back leaves the helpers of a provider only the later version has.
    /// They hide neither the end of the census nor whoever comes after them.
    #[test]
    fn a_provider_only_a_later_version_has_costs_no_other_row() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let mut rows = std::iter::repeat_with(|| fixture(directory.path()))
            .take(4)
            .collect::<Vec<_>>();
        rows.sort_by_key(|(actor, ..)| actor.to_string());
        for (index, (actor, owner, source, scope)) in rows.iter().enumerate() {
            if index == 1 {
                registry.register_pending_native_actor_ownership(*actor, owner, source, Ok(scope))
            } else {
                registry.register_native_actor_ownership(*actor, owner, source, Ok(scope))
            }
            .unwrap();
        }
        for (actor, ..) in &rows[..3] {
            registry
                .db
                .execute(
                    "UPDATE native_actor_ownerships
                     SET ownership=replace(ownership,'\"provider\":\"Claude\"','\"provider\":\"Later\"')
                     WHERE actor=?1",
                    [actor.to_string()],
                )
                .unwrap();
        }
        let boot = &rows[0].1.boot;
        for limit in [1, 2, 128] {
            let page = registry
                .native_actor_ownership_page(None, limit, ActorCensus::Boot(boot))
                .unwrap();
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].actor(), rows[3].0);
            assert!(
                registry
                    .native_actor_ownership_page(Some(rows[3].0), limit, ActorCensus::Boot(boot))
                    .unwrap()
                    .is_empty()
            );
        }
        // Its own pane's rows are asked for by name, and must be read.
        assert!(matches!(
            registry.native_actor_ownership_page(None, 128, ActorCensus::Allocation(rows[0].2.id)),
            Err(SetupError::Invalid(_))
        ));
    }

    #[test]
    fn retirement_continuity_uses_durable_phase_without_skipping_uuid_validation() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, retained, scope) = fixture(directory.path());
        registry
            .register_native_actor_ownership(actor, &owner, &retained, Ok(&scope))
            .unwrap();
        let mut raw = retained.clone();
        raw.native_continuity = chat::NativeContinuity::ReconnectOnly;
        assert!(
            registry
                .commit_native_actor_retirement(actor, &owner, &raw, Ok(&scope), None)
                .is_err(),
            "Installed ownership cannot retire through a raw reconnect descriptor"
        );

        let (pending_actor, pending_owner, mut pending, pending_scope) = fixture(directory.path());
        pending.native_continuity = chat::NativeContinuity::ReconnectOnly;
        registry
            .register_pending_native_actor_ownership(
                pending_actor,
                &pending_owner,
                &pending,
                Ok(&pending_scope),
            )
            .unwrap();
        let mut invalid = pending.clone();
        invalid.launch.session_id = Some("not-a-conversation-uuid".into());
        assert!(
            registry
                .commit_native_actor_retirement(
                    pending_actor,
                    &pending_owner,
                    &invalid,
                    Ok(&pending_scope),
                    None
                )
                .is_err(),
            "ReconnectOnly still validates its source UUID without a confirmed ID"
        );
        registry
            .commit_native_actor_retirement(
                pending_actor,
                &pending_owner,
                &pending,
                Ok(&pending_scope),
                None,
            )
            .unwrap();
        assert!(
            registry
                .native_actor_retirement(pending_actor)
                .unwrap()
                .unwrap()
                .is_pending()
        );
    }

    #[test]
    fn pending_cleanup_preserves_raw_reconnect_source_and_removed_scope() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, retained, scope) = fixture(&home);
        let mut pending = retained.clone();
        pending.native_continuity = chat::NativeContinuity::ReconnectOnly;
        std::fs::remove_dir(&home).unwrap();
        assert!(scope.revalidate().is_err());
        registry
            .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
            .unwrap();
        assert!(
            registry
                .register_native_actor_ownership(actor, &owner, &retained, Ok(&scope))
                .is_err()
        );
        registry
            .commit_native_actor_retirement(actor, &owner, &pending, Ok(&scope), None)
            .unwrap();
        registry
            .commit_native_actor_retirement(actor, &owner, &pending, Ok(&scope), None)
            .unwrap();
        let receipt = registry.native_actor_retirement(actor).unwrap().unwrap();
        assert!(receipt.is_pending());
        assert_eq!(receipt.source(), &pending);
        assert_eq!(receipt.scope().unwrap(), &scope);
        let encoded = serde_json::to_string(&receipt).unwrap();
        assert!(
            serde_json::from_str::<LegacyRetirement>(&encoded).is_err(),
            "legacy reader cannot grant history authority from pending retirement"
        );
        assert_eq!(
            serde_json::from_str::<NativeActorRetirement>(&encoded).unwrap(),
            receipt
        );
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
                .is_err(),
            "retired pending actor cannot resurrect"
        );
    }

    #[test]
    fn no_event_and_unknown_scope_owners_remain_in_complete_paged_census() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (first, owner, source, scope) = fixture(directory.path());
        registry
            .register_native_actor_ownership(first, &owner, &source, Ok(&scope))
            .unwrap();
        let (unknown, other, mut other_source, _) = fixture(directory.path());
        other_source.launch.session_id = Some("11111111-1111-4111-8111-111111111111".into());
        registry
            .register_native_actor_ownership(
                unknown,
                &other,
                &other_source,
                Err("original captured home unavailable"),
            )
            .unwrap();
        assert_eq!(
            registry
                .db
                .query_row("SELECT COUNT(*) FROM native_actor_cursors", [], |row| row
                    .get::<_, i64>(
                    0
                ))
                .unwrap(),
            0,
            "census must not depend on any input/outcome having occurred"
        );
        assert!(
            registry.native_actor_retirement(first).unwrap().is_none(),
            "registration is never semantic retirement"
        );
        let mut after = None;
        let mut seen = Vec::new();
        loop {
            let page = registry.native_actor_ownerships(after, 1).unwrap();
            if page.is_empty() {
                break;
            }
            after = Some(page[0].actor());
            seen.extend(page);
        }
        assert_eq!(seen.len(), 2);
        assert!(
            seen.iter()
                .find(|row| row.actor() == unknown)
                .unwrap()
                .scope()
                .is_err()
        );
        assert!(registry.native_actor_ownerships(None, 0).is_err());
        assert!(registry.native_actor_ownerships(None, 129).is_err());
        assert!(
            registry
                .commit_native_actor_retirement(unknown, &other, &other_source, Ok(&scope), None)
                .is_err(),
            "unknown physical scope cannot certify the requested account"
        );
        registry
            .commit_native_actor_retirement(
                unknown,
                &other,
                &other_source,
                Err("original captured home unavailable"),
                None,
            )
            .unwrap();
        let retired = registry.native_actor_retirement(unknown).unwrap().unwrap();
        assert!(
            retired.scope().is_err(),
            "actor retirement does not invent a physical account"
        );
        assert!(
            retired.confirmed_session().is_none(),
            "actor retirement does not invent a named conversation"
        );
        assert_eq!(
            retired.source().launch.session_id,
            other_source.launch.session_id,
            "a resume hint remains recorded without becoming provider-confirmed authority"
        );
        assert_eq!(retired.owner(), &other);
        assert!(
            registry
                .commit_native_actor_retirement(unknown, &other, &other_source, Ok(&scope), None)
                .is_err(),
            "a finally retired unknown owner cannot acquire a later caller's account identity"
        );
    }

    #[test]
    fn identity_metadata_preserves_captured_scope_and_rejects_changed_ownership() {
        for case in 0..11 {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let home = directory.path().join("home");
            std::fs::create_dir(&home).unwrap();
            let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
            let (actor, owner, original, scope) = fixture(&home);
            registry
                .register_native_actor_ownership(actor, &owner, &original, Ok(&scope))
                .unwrap();
            let mut expected = registry.native_actor_ownership(actor).unwrap().unwrap();
            let mut confirmed = original.clone();
            confirmed.launch.session_id = Some("11111111-1111-4111-8111-111111111111".into());
            match case {
                0 => std::fs::remove_dir(&home).unwrap(),
                1 => {
                    std::fs::rename(&home, directory.path().join("previous-home")).unwrap();
                    std::fs::create_dir(&home).unwrap();
                }
                2 => expected.phase = NativeActorPhase::Pending,
                3 => expected.owner.root.start += 1,
                4 => expected.scope = Err("changed account".into()),
                5 => registry
                    .commit_native_actor_retirement(actor, &owner, &original, Ok(&scope), None)
                    .unwrap(),
                6 => {
                    registry
                        .db
                        .execute(
                            "DELETE FROM native_actor_ownerships WHERE actor=?1",
                            [actor.to_string()],
                        )
                        .unwrap();
                }
                7 => confirmed.proof.as_mut().unwrap().boot_id = "different-boot".into(),
                8 => confirmed
                    .launch
                    .recipe
                    .arguments
                    .push("different-process".into()),
                9 => confirmed.id = crate::model::TerminalId::new(),
                10 => confirmed.launch.session_id = None,
                _ => unreachable!(),
            }
            let result = registry.confirm_native_actor_identity(&expected, &confirmed);
            if case <= 1 {
                result.unwrap();
                let updated = registry.native_actor_ownership(actor).unwrap().unwrap();
                assert_eq!(updated.source(), &confirmed);
                assert_eq!(updated.scope(), Ok(&scope));
                assert_eq!(updated.owner(), &owner);
                assert!(
                    registry
                        .register_native_actor_ownership(actor, &owner, &confirmed, Ok(&scope))
                        .is_err(),
                    "ordinary writer registration must still validate the account path"
                );
            } else {
                assert!(
                    result.is_err(),
                    "case {case} must not gain metadata authority"
                );
                let current = registry.native_actor_ownership(actor).unwrap();
                if case == 6 {
                    assert!(current.is_none());
                } else {
                    assert_eq!(current.unwrap().source(), &original);
                }
            }
        }
    }

    #[test]
    fn exact_retirement_survives_reopen_without_inventing_an_unnamed_session() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("registry");
        let mut registry = Registry::at(&path).unwrap();
        let (actor, owner, source, scope) = fixture(directory.path());
        assert!(
            registry
                .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
                .is_err(),
            "unregistered owners are not a complete census"
        );
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
        assert!(
            registry
                .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
                .is_err(),
            "retired UUID cannot become a new writer"
        );
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        let receipt = registry.native_actor_retirement(actor).unwrap().unwrap();
        assert_eq!(receipt.actor(), actor);
        assert_eq!(receipt.owner(), &owner);
        assert_eq!(receipt.source(), &source);
        assert_eq!(receipt.scope().unwrap(), &scope);
        assert!(receipt.confirmed_session().is_none());
        assert!(
            registry
                .commit_native_actor_retirement(
                    actor,
                    &owner,
                    &source,
                    Ok(&scope),
                    Some("11111111-1111-4111-8111-111111111111")
                )
                .is_err(),
            "later callers cannot invent a named history for an already unnamed retirement"
        );
        let mut wrong = scope.clone();
        wrong.inode += 1;
        assert!(
            registry
                .commit_native_actor_retirement(actor, &owner, &source, Ok(&wrong), None)
                .is_err()
        );
        let mut wrong = owner.clone();
        wrong.holder.start += 1;
        assert!(
            registry
                .commit_native_actor_retirement(actor, &wrong, &source, Ok(&scope), None)
                .is_err()
        );
    }

    #[test]
    fn removed_or_replaced_home_does_not_erase_proved_retirement_of_original_scope() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let home = directory.path().join("original-home");
        std::fs::create_dir(&home).unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();
        let (actor, owner, source, scope) = fixture(&home);
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        let _old_home = std::fs::File::open(&home).unwrap();
        std::fs::remove_dir(&home).unwrap();
        assert!(scope.revalidate().is_err());
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
        std::fs::create_dir(&home).unwrap();
        let (_, _, _, replacement) = fixture(&home);
        assert_ne!(replacement.inode, scope.inode);
        assert!(scope.revalidate().is_err());
        let receipt = registry.native_actor_retirement(actor).unwrap().unwrap();
        assert_eq!(receipt.scope().unwrap(), &scope);
        assert!(
            registry
                .commit_native_actor_retirement(actor, &owner, &source, Ok(&replacement), None)
                .is_err()
        );
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
    }

    #[test]
    fn registers_and_retires_non_claude_retained_actors() {
        use crate::agent::Provider;

        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let home = directory.path().join("provider-home");
        std::fs::create_dir(&home).unwrap();
        let mut registry = Registry::at(&directory.path().join("registry")).unwrap();

        // Antigravity: UUID session ID + physical LaunchAccountScope.
        let (actor, owner, mut source, mut scope) = fixture(&home);
        let agy_session = Uuid::new_v4().to_string();
        source.launch.provider = Provider::Antigravity;
        source.launch.recipe.program = "agy".into();
        source.launch.session_id = Some(agy_session.clone());
        source.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        scope.provider = Provider::Antigravity;
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        registry
            .commit_native_actor_retirement(
                actor,
                &owner,
                &source,
                Ok(&scope),
                Some(agy_session.as_str()),
            )
            .unwrap();
        assert_eq!(
            registry
                .native_actor_retirement(actor)
                .unwrap()
                .unwrap()
                .confirmed_session(),
            Some(agy_session.as_str())
        );

        // Omp: unscoped (multi-account) + UUID session ID.
        let (actor, owner, mut source, _) = fixture(&home);
        source.launch.provider = Provider::Omp;
        source.launch.recipe.program = "omp".into();
        source.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let omp_err = "Omp rotates accounts without a single directory scope";
        registry
            .register_native_actor_ownership(actor, &owner, &source, Err(omp_err))
            .unwrap();
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Err(omp_err), None)
            .unwrap();

        // Muse: non-UUID session ID + physical LaunchAccountScope.
        let (actor, owner, mut source, mut scope) = fixture(&home);
        source.launch.provider = Provider::Muse;
        source.launch.recipe.program = "muse".into();
        source.launch.session_id = Some("muse-thread-42".into());
        source.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        scope.provider = Provider::Muse;
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        registry
            .commit_native_actor_retirement(
                actor,
                &owner,
                &source,
                Ok(&scope),
                Some("muse-thread-42"),
            )
            .unwrap();

        // Codex uses the Unix WebSocket holder and is rejected here.
        let (actor, owner, mut source, mut scope) = fixture(&home);
        source.launch.provider = Provider::Codex;
        scope.provider = Provider::Codex;
        assert!(
            registry
                .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
                .is_err()
        );
    }

    #[test]
    fn pending_registration_takes_read_only_fast_path_for_installed_actor_and_rejects_retired() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("registry");
        let mut registry = Registry::at(&path).unwrap();
        let (actor, owner, source, scope) = fixture(directory.path());
        registry
            .register_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap();
        let (pending_actor, pending_owner, pending_source, pending_scope) =
            fixture(directory.path());
        registry
            .register_pending_native_actor_ownership(
                pending_actor,
                &pending_owner,
                &pending_source,
                Ok(&pending_scope),
            )
            .unwrap();
        let (missing_actor, missing_owner, missing_source, missing_scope) =
            fixture(directory.path());

        // Hold SQLite's WAL write lock from another connection with zero busy
        // timeout on `registry`: any BEGIN IMMEDIATE fails immediately, while a
        // read-only snapshot SELECT succeeds.
        registry.db.execute_batch("PRAGMA busy_timeout=0;").unwrap();
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let changes_before = registry.db.total_changes();
        let version_before: i64 = registry
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();
        registry
            .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .expect("already-installed actor must take the read-only fast path");
        assert_eq!(registry.db.total_changes(), changes_before);
        let version_after: i64 = registry
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version_after, version_before);

        // Pending, missing, and mismatched rows still fall through to BEGIN IMMEDIATE.
        assert!(
            registry
                .register_pending_native_actor_ownership(
                    pending_actor,
                    &pending_owner,
                    &pending_source,
                    Ok(&pending_scope),
                )
                .unwrap_err()
                .contains("locked"),
            "pending row must not bypass BEGIN IMMEDIATE"
        );
        assert!(
            registry
                .register_pending_native_actor_ownership(
                    missing_actor,
                    &missing_owner,
                    &missing_source,
                    Ok(&missing_scope),
                )
                .unwrap_err()
                .contains("locked"),
            "missing row must not bypass BEGIN IMMEDIATE"
        );
        let mut wrong_owner = owner.clone();
        wrong_owner.root.start += 1;
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &wrong_owner, &source, Ok(&scope))
                .unwrap_err()
                .contains("locked"),
            "mismatched owner must not bypass BEGIN IMMEDIATE"
        );
        let mut wrong_source = source.clone();
        wrong_source
            .launch
            .recipe
            .arguments
            .push("--changed".into());
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &wrong_source, Ok(&scope))
                .unwrap_err()
                .contains("locked"),
            "mismatched source must not bypass BEGIN IMMEDIATE"
        );

        // Release the write lock, retire the installed actor, and confirm that
        // Pending registration still rejects it (never bypassing retirement).
        writer.execute_batch("ROLLBACK;").unwrap();
        let mut wrong_scope = scope.clone();
        wrong_scope.inode += 1;
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&wrong_scope))
                .unwrap_err()
                .contains("captured physical account")
        );
        registry
            .commit_native_actor_retirement(actor, &owner, &source, Ok(&scope), None)
            .unwrap();
        let refusal = registry
            .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
            .unwrap_err();
        assert!(
            refusal.contains("finally retired"),
            "unexpected refusal: {refusal}"
        );
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        assert!(
            registry
                .register_pending_native_actor_ownership(actor, &owner, &source, Ok(&scope))
                .unwrap_err()
                .contains("locked"),
            "retired installed actor must fall through to BEGIN IMMEDIATE"
        );
        writer.execute_batch("ROLLBACK;").unwrap();
    }
}
