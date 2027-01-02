//! The daemon's durable registry for the shared half of the sidebar model.
//!
//! A window is not the authority for which projects and channels exist: two
//! windows are two processes with two databases, and the CLI has neither. The
//! daemon is the one process that outlives a window and that every client can
//! already talk to, so it owns the shared model and every window mirrors it.
//!
//! The store lives in the data directory rather than the runtime directory,
//! because a channel a user created must still be there after a reboot, while
//! the runtime directory is deliberately swept when the session ends.

use std::{
    collections::{BTreeSet, HashMap},
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::{
    model::{ChannelId, ChannelTitleSource, ProjectKind},
    workspace_model::{ModelChannel, ModelEdit, ModelProject, WorkspaceModel},
};

mod agent_run_retention;
mod archived_history;
mod automation_attention;
mod automation_audit;
mod automation_changes;
pub(super) mod automation_merges;
pub(super) use archived_history::ArchivedHistory;
pub(super) use automation_attention::{AutomationAttentionReceipt, ITS_AUTOMATION_IS_PAUSED};
pub(crate) use automation_changes::AutomationsChanged;
pub(super) mod automation_notifications;
mod automation_proposals;
pub(super) mod automation_sign_ins;
mod automations;
pub(super) mod browser_owners;
#[cfg(test)]
mod channel_replay_tests;
mod channel_retirement;
mod chat_activity;
pub(in crate::host) mod chat_names;
mod command_rollback;
pub(super) mod command_runs;
mod command_schema;
mod commands;
mod damaged;
pub(super) use automations::{
    AccountRoute, AccountWait, CANCEL_WAITING, Claimed, Did, Holds, PutBack, RanWith,
    RequestedFiring, SlotRetry, Started, Told, UnlaunchedPrecheck, UnsentRun,
};
pub(super) mod console_relaunch;
mod execution;
mod execution_deltas;
#[cfg(any(debug_assertions, feature = "development"))]
pub(crate) mod fixture_seed;
pub(super) mod floor;
#[cfg(test)]
pub(super) use execution::RetainedSendAttempt;
pub(super) use execution::{
    AdoptedChat, AuthorityError, ClaimCas, ExecutionError, PendingRetainedSend, PreLaunchClaim,
    ResidentRelease, Retained, RetainedSendVerdict, same_authenticated_terminal,
};
mod late_sync;
mod limit_waits;
mod lineage;
mod mailbox;
mod main_channel_names;
pub(super) use execution::{
    AgentRunUpdateRisk, AgentSettings, Cause, ConversationTraces, CutRun, EARLIER_MESSAGES,
    EndedTurn, Forgone, HeldRun, PromptAtRisk, RESUMED_SIGN_IN_KEY, Selection, UNNAMED_CODEX_TURN,
    UNVERIFIED_BEHIND, UpdateSuspension,
};
pub(in crate::host) use late_sync::LateSync;
pub(super) use limit_waits::{
    AutomationWait, KeptSettings, LimitWait, Moved, Unsaid, WaitPhase, WaitsFor,
};
#[cfg(test)]
pub(super) use mailbox::removal_reply_id;
pub(super) use mailbox::{
    ClaimOutcome, ConversationClaim, DispatchTarget, HookClaim, LiveRetainedClaim, MESSAGE_RUN_KEY,
    MessageHandoff, OrphanedConversationClaim,
};
pub(crate) use mailbox::{DeliveredFrames, MailPosted};
pub(in crate::host) use mailbox::{
    delivered_frames_beside, try_delivered_frames, try_writing_delivered_frames,
};
pub(super) mod automation_prompts;
mod native_actor;
mod native_actor_collection;
mod native_actor_retirement;
mod pane_chat_starts;
pub(in crate::host) mod usage;
pub(super) use native_actor::NativeActorEvent;
pub(in crate::host) use native_actor_collection::collectable as collectable_native_actors;
pub(super) use native_actor_retirement::{
    ActorCensus, ActorMutationError, NativeActorOwnership, NativeActorRetirement,
    PreparedNativeActorOwnership, unknown_providers_owner,
};
pub(crate) use pane_chat_starts::Succession;
pub(super) use pane_chat_starts::{
    Binding as PaneChatBinding, in_succession, is_saved_resume_source,
};
pub(in crate::host) use views::may_hold_agent;
pub(super) use views::{require_shown, shows_resumed};
mod device_relay;
mod navigation;
mod page_titles;
mod project_names;
mod project_order;
#[cfg(test)]
mod public_delta_tests;
pub(in crate::host) mod records;
mod retired_automation_steward;
mod retired_channel_work;
mod schema;
pub(in crate::host) mod steward_queue;
mod terminal_conversations;
pub(in crate::host) use terminal_conversations::TerminalAccount;
mod terminal_owners;
mod terminal_retention;
pub(in crate::host) use terminal_retention::initial_window_pin;
pub(in crate::host) mod terminal_sources;
#[cfg(test)]
mod view_cost_bench;
mod views;
mod window_sessions;
#[cfg(test)]
mod workspace_snapshot_tests;
mod worktree_repair;
pub(in crate::host) use worktree_repair::strip_checkout;

/// The projects' database in the data directory.
pub(in crate::host) const FILE_NAME: &str = "workspace-model.sqlite3";
/// The number this version leaves a store at: the oldest schema that may use it.
/// Added tables [don't raise it](schema).
const SCHEMA_VERSION: u32 = 73;
#[cfg(test)]
const COMMAND_RUNTIME_TABLES: &[&str] = &[
    "command_project_defaults",
    "command_edit_receipts",
    "command_runs",
    "command_run_receipts",
];
const BROWSER_OWNERS_SCHEMA: u32 = 39;
const INTERNAL_CHANNELS_SCHEMA: u32 = 51;
const SCOPE_RETIREMENTS_SCHEMA: u32 = 53;
const AUTOMATION_PANES_SCHEMA: u32 = 55;
const WORKSPACE_AGENT_VISIBILITY_SCHEMA: u32 = 56;
const LIVE_AGENTS_SCHEMA: u32 = 57;
const DEVICE_RELAY_SCHEMA: u32 = 58;
/// Panes and channels keep the name an agent gave them apart from the
/// person's.
const AGENT_NAMES_SCHEMA: u32 = 59;
/// Automations start on a schedule or an event, and some are built-in
/// defaults; those answering permission prompts keep what they decided.
const AUTOMATION_TRIGGERS_SCHEMA: u32 = 60;
/// The main checkout's channel is no longer named only after its branch or
/// folder.
const UNNAMED_MAIN_CHANNELS_SCHEMA: u32 = 61;
const DEVICE_PEER_LINEAGE_SEEN_SCHEMA: u32 = 62;
/// Automations can start when a worktree's pull request merges.
const AUTOMATION_MERGES_SCHEMA: u32 = 63;
/// Channels record which agent session lineage created them, so a limited
/// agent can still arrange and rename its own channels after its panes leave.
const CHANNEL_CREATOR_SCHEMA: u32 = 64;
/// Automations can steward queued candidates, keeping compact receipts after
/// history pruning and per-firing verified checkout overrides.
const AUTOMATION_STEWARD_SCHEMA: u32 = 65;
/// Nothing stewards queued candidates any more.
const STEWARD_QUEUE_RETIRED_SCHEMA: u32 = 67;
/// The steward queue came back, for branches and pull requests alike.
const STEWARD_QUEUE_SCHEMA: u32 = 71;
/// An agent keeps its sandbox setting, and whether an agent started it.
const AGENT_SANDBOX_SCHEMA: u32 = 72;
/// A release leaves the tables it doesn't know as they are, so that a later one
/// can add its own and still be followed by this one.
const ADDITIONS_SCHEMA: u32 = 73;
pub(in crate::host) use execution::live_agent_source;
pub(in crate::host) use execution::sandbox::{Led, Sandbox, started_by_person};
pub(in crate::host) use execution::widening::Widening;

/// Wait for another connection's writer rather than failing at admission.
/// Read-then-write transactions must start immediate so SQLite can use this
/// timeout before they take a snapshot that a rival commit could invalidate.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const DIRECTORY_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

/// A registry locked, with its write turn, to be written under the host
/// mutex. Unlocking it gives the turn back, then syncs what was written.
pub(in crate::host) struct HostWrites<'a> {
    // Given back before the registry is unlocked and synced.
    _turn: super::lock::TakenTurn,
    registry: LateSync<'a>,
}

impl std::ops::Deref for HostWrites<'_> {
    type Target = Registry;

    fn deref(&self) -> &Registry {
        &self.registry
    }
}

impl std::ops::DerefMut for HostWrites<'_> {
    fn deref_mut(&mut self) -> &mut Registry {
        &mut self.registry
    }
}

/// A connection setting changed for one operation and restored after it,
/// even when the operation panics: a client handler catches the panic and
/// keeps using the connection, which must not stay downgraded.
pub(super) struct PragmaOverride<'a> {
    db: &'a mut Connection,
    pragma: &'static str,
    previous: Option<i64>,
}

#[cfg(test)]
thread_local! {
    static NORMAL_SYNC_OVERRIDES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn normal_sync_overrides() -> usize {
    NORMAL_SYNC_OVERRIDES.with(std::cell::Cell::get)
}

impl<'a> PragmaOverride<'a> {
    pub(super) fn set(
        db: &'a mut Connection,
        pragma: &'static str,
        value: impl rusqlite::ToSql,
    ) -> rusqlite::Result<Self> {
        let previous = db.pragma_query_value(None, pragma, |row| row.get(0))?;
        db.pragma_update(None, pragma, value)?;
        #[cfg(test)]
        if pragma == "synchronous" {
            let current: i64 = db.pragma_query_value(None, "synchronous", |row| row.get(0))?;
            if current == 1 {
                NORMAL_SYNC_OVERRIDES.with(|count| count.set(count.get() + 1));
            }
        }
        Ok(Self {
            db,
            pragma,
            previous: Some(previous),
        })
    }

    /// Restores the setting, reporting a failure to the caller.
    pub(super) fn restore(mut self) -> rusqlite::Result<()> {
        match self.previous.take() {
            Some(previous) => self.db.pragma_update(None, self.pragma, previous),
            None => Ok(()),
        }
    }
}

impl std::ops::Deref for PragmaOverride<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.db
    }
}

impl std::ops::DerefMut for PragmaOverride<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.db
    }
}

impl Drop for PragmaOverride<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take()
            && let Err(error) = self.db.pragma_update(None, self.pragma, previous)
        {
            tracing::error!(%error, pragma = self.pragma, "could not restore a registry connection setting");
        }
    }
}

/// The registry rows a session listing uses to locate and name conversations.
#[derive(Default)]
pub(super) struct SessionDirectorySnapshot {
    pub(super) projects: Vec<ModelProject>,
    pub(super) channels: Vec<ModelChannel>,
    /// Each view that has panes, in view order.
    pub(super) views: Vec<ViewMembers>,
}

/// A view as a session listing reads it: its scope and, in order, its panes
/// and the session each shows. Its panes' descriptors are not decoded.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ViewMembers {
    pub(super) scope: crate::workspace_model::views::Scope,
    pub(super) panes: Vec<PaneMember>,
}

/// A pane, and the terminal or chat session it shows, if any.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PaneMember {
    pub(super) id: crate::model::CardId,
    pub(super) session: Option<crate::model::TerminalId>,
    /// Whether the pane is a chat pane rather than a terminal's.
    pub(super) chat: bool,
}

impl SessionDirectorySnapshot {
    pub(super) fn project(&self, path: &Path) -> Option<&ModelProject> {
        self.projects
            .iter()
            .find(|project| project.repository == path)
    }

    pub(super) fn channel(&self, id: ChannelId) -> Option<&ModelChannel> {
        self.channels.iter().find(|channel| channel.id == id)
    }
}

/// Test pause points for interleaving another writer with a registry operation.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Pause {
    SequenceRead,
    MailboxRead,
    BeforeCommit,
    AfterCommit,
    BeforeSync,
    BeforeCheckpoint,
    BeforeCompactionDelete,
}

#[cfg(test)]
thread_local! {
    static PAUSE: std::cell::RefCell<Option<(Pause, Box<dyn FnOnce()>)>> = const { std::cell::RefCell::new(None) };
}

/// Runs `hook` once, the next time this thread reaches `at`.
#[cfg(test)]
pub(super) fn pause_at(at: Pause, hook: impl FnOnce() + 'static) {
    PAUSE.with(|slot| *slot.borrow_mut() = Some((at, Box::new(hook))));
}

#[cfg(test)]
fn pause(at: Pause) {
    let hook = PAUSE.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.take_if(|(point, _)| *point == at)
    });
    if let Some((_, hook)) = hook {
        hook();
    }
}

/// The outcome of one edit.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Applied {
    pub(crate) model: WorkspaceModel,
    /// This transaction's sequence, even if another writer commits before the
    /// response snapshot is read. Only this sequence labels the edit's edge.
    pub(crate) sequence: u64,
    /// Whether the edit changed anything. A retitle to the same title, or a
    /// delete of a channel that is already gone, must neither bump `sequence`
    /// nor wake a watcher: a window that reacted to it would redraw for nothing
    /// and, worse, could not tell the no-op apart from a real edge.
    pub(crate) changed: bool,
    /// What the edit changed beyond what it says, for its subscribers' edge.
    /// No-op receipts may still supply canonical metadata for the request key.
    pub(crate) effects: crate::workspace_model::delta::EditEffects,
}

/// A committed transaction without a whole-model read.
#[derive(Debug)]
pub(crate) struct DeltaApplied {
    pub(crate) changed: bool,
    pub(crate) channel_created: bool,
    pub(crate) receipt: crate::workspace_model::delta::EditReceipt,
}

/// Channel metadata inserted atomically inside a view-change transaction.
#[derive(Debug, Clone)]
pub(in crate::host) struct CreateChannelSpec {
    pub(in crate::host) id: ChannelId,
    pub(in crate::host) repository: PathBuf,
    pub(in crate::host) title: String,
    pub(in crate::host) title_source: ChannelTitleSource,
    pub(in crate::host) checkout: Option<PathBuf>,
}

enum ChannelInsert {
    Created,
    AlreadyExists,
    Deleted,
    ProjectClosed,
}

/// A source change already admitted by the host. A client view edit alone
/// cannot establish which allocations belong to the same draft.
pub(super) enum ChatSourceEdit<'a> {
    FirstSend,
    Resumed {
        previous: &'a crate::chat::Session,
        started: &'a crate::chat::Session,
    },
    Resume(&'a crate::chat::Session),
}

pub(crate) struct Registry {
    db: Connection,
    path: PathBuf,
    validated_schema_cookie: schema::CookieCache,
    validated_file_id: Option<(u64, u64)>,
    reserved_terminal_ids: std::collections::VecDeque<crate::model::TerminalId>,
    /// The agent concurrency limit, shared by every connection opened from
    /// this one.
    concurrency: std::sync::Arc<crate::agent_execution::concurrency::Setting>,
    /// Signalled whenever a message is left, by any connection opened from
    /// this one.
    mail_posted: std::sync::Arc<mailbox::MailPosted>,
    /// Shared by every connection opened from this one; see
    /// [`super::lock::WriteTurn`].
    write_turn: std::sync::Arc<super::lock::WriteTurn>,
    /// What [`LateSync`] has yet to bring to the disk.
    unsynced: std::sync::Arc<late_sync::Unsynced>,
    /// Whether the daemon is closing its providers to exit, which is why a
    /// turn cancelled from then on ended.
    stopping: bool,
    /// Bumped when `automation_prompt_settled` is updated outside the prompt
    /// ledger (for example, on automation enable/disable or session opt-in).
    prompt_settled_generation: u64,
    /// The chats whose provider this daemon saw to have ended, each with the
    /// daemon that ran it.
    ended_providers: HashMap<crate::model::TerminalId, crate::model::HostSessionProof>,
}

/// A read-only WAL snapshot verified to hold the current published schema.
pub(in crate::host) struct ReadonlySnapshot<'a> {
    db: &'a Connection,
}

impl ReadonlySnapshot<'_> {
    pub(in crate::host) fn projects(&self) -> Result<Vec<ModelProject>, String> {
        project_rows(self.db)
    }

    pub(in crate::host) fn conversations_ran(&self) -> Result<Vec<usage::Ran>, String> {
        usage::conversations_ran(self.db)
    }

    pub(in crate::host) fn automation_names(
        &self,
    ) -> Result<std::collections::HashMap<uuid::Uuid, String>, String> {
        usage::automation_names(self.db)
    }

    pub(in crate::host) fn names_directory(&self, directories: &[&Path]) -> Result<bool, String> {
        views::names_directory(self.db, directories)
    }

    pub(in crate::host) fn claimed_transcript_names(
        &self,
    ) -> Result<(std::collections::HashSet<String>, bool), String> {
        floor::claimed_transcript_names_from_db(self.db)
    }
}

/// A read-only handle to the workspace registry that validates the current
/// published schema without taking a writer lock or writing WAL frames.
pub(in crate::host) struct ReadonlyRegistry {
    db: Connection,
    validated_schema_cookie: schema::CookieCache,
}

impl ReadonlyRegistry {
    pub(in crate::host) fn open(path: &Path) -> Result<Self, String> {
        let db = schema::open_readonly(path)?;
        let registry = Self {
            db,
            validated_schema_cookie: schema::CookieCache::new(None),
        };
        schema::require_current_with_cache(&registry.db, &registry.validated_schema_cookie)?;
        Ok(registry)
    }

    pub(in crate::host) fn read_snapshot<T>(
        path: &Path,
        read: impl FnOnce(&ReadonlySnapshot<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let db = schema::open_readonly(path)?;
        let tx = db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        schema::validate_current(&tx)?;
        let value = read(&ReadonlySnapshot { db: &tx })?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(value)
    }

    fn in_snapshot<T>(
        &self,
        read: impl FnOnce(&ReadonlySnapshot<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let tx = self
            .db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        schema::require_current_with_cache(&tx, &self.validated_schema_cookie)?;
        let value = read(&ReadonlySnapshot { db: &tx })?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(value)
    }

    pub(in crate::host) fn saved_session_inventory_sequence(&self) -> Result<u64, String> {
        self.in_snapshot(|snapshot| floor::saved_session_inventory_sequence(snapshot.db))
    }

    pub(in crate::host) fn saved_session_inventory(
        &self,
    ) -> Result<BTreeSet<crate::model::TerminalId>, String> {
        let mut referenced =
            self.in_snapshot(|snapshot| floor::session_inventory_from_db(snapshot.db, false))?;
        window_sessions::append(&mut referenced, false)?;
        Ok(referenced)
    }
}

/// An edit's precondition refusal survives the transaction boundary, while
/// unrelated storage diagnostics carry no authority to rebase the edit.
#[derive(Debug, thiserror::Error)]
pub(super) enum EditError {
    #[error("{}", Registry::VIEW_REMOVAL_CONFLICT)]
    RemovalConflict,
    #[error("{}", Registry::VIEW_FOREIGN_CHAT_PROOF)]
    ForeignChatProof,
    #[error("{}", Registry::CHAT_PANE_ALREADY_SAVED)]
    ChatPaneAlreadySaved,
    #[error("{}", Registry::VIEW_SOURCE_CONFLICT)]
    SourceConflict,
    #[error("{}", Registry::VIEW_REVISION_CONFLICT)]
    RevisionConflict,
    #[error("{}", Registry::PROJECT_CHANNELS_CONFLICT)]
    ProjectChannelsConflict,
    #[error(
        "The project was closed again or its registry changed. Open the project again to confirm."
    )]
    ProjectCloseChanged,
    /// The requester hung up before the registry applied its project open.
    #[error("The project open was withdrawn before the registry applied it.")]
    ProjectOpenWithdrawn,
    #[error("{0}")]
    ChangeRefused(String),
    #[error("{0}")]
    Store(String),
}

impl From<String> for EditError {
    fn from(message: String) -> Self {
        Self::Store(message)
    }
}

impl From<EditError> for String {
    fn from(error: EditError) -> Self {
        error.to_string()
    }
}

fn file_id(path: &Path) -> Option<(u64, u64)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    metadata
        .is_file()
        .then_some((metadata.dev(), metadata.ino()))
}

/// Checked inside the write transaction, so a withdrawal it sees leaves no
/// trace, and one after it finds the project already applied.
fn unless_withdrawn(
    withdrawn: impl FnOnce() -> bool,
) -> Result<((), bool, Option<ChatSourceEdit<'static>>), EditError> {
    if withdrawn() {
        Err(EditError::ProjectOpenWithdrawn)
    } else {
        Ok(((), false, None))
    }
}

pub(in crate::host) struct OpenAccountPane {
    pub(in crate::host) kind: crate::model::CardKind,
    pub(in crate::host) label: String,
}

impl Registry {
    #[cfg(test)]
    pub(super) fn fixture_connection(&self) -> &Connection {
        &self.db
    }

    /// A confirmed close refused because the project's channels are no longer
    /// the ones the user confirmed.
    pub(crate) const PROJECT_CHANNELS_CONFLICT: &'static str =
        "The project's channels changed since they were confirmed; nothing was closed";

    pub(in crate::host) fn open_account_panes(&self) -> Result<Vec<OpenAccountPane>, String> {
        let mut panes = Vec::new();
        for view in views::occupied(&self.db)? {
            let scope_label = match &view.scope {
                crate::workspace_model::views::Scope::Channel(channel_id) => {
                    let title = self.channel(*channel_id)?.map(|channel| channel.title);
                    let title = match title.as_deref() {
                        Some("") | None => "New channel",
                        Some(title) => title,
                    };
                    format!("in the channel “{title}”")
                }
                crate::workspace_model::views::Scope::Worktree { path, .. } => {
                    let place = path.file_name().map_or_else(
                        || path.display().to_string(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                    format!("in {place}")
                }
            };
            for pane in view.panes {
                if !matches!(
                    pane.kind,
                    crate::model::CardKind::Chat(_) | crate::model::CardKind::Terminal(_)
                ) {
                    continue;
                }
                let shown = pane.shown_title().trim();
                let title = if shown.is_empty() {
                    match &pane.kind {
                        crate::model::CardKind::Chat(_) => "Chat",
                        crate::model::CardKind::Terminal(_) => "Terminal",
                        _ => "Pane",
                    }
                } else {
                    shown
                };
                let label = format!("“{title}” {scope_label}");
                panes.push(OpenAccountPane {
                    kind: pane.kind,
                    label,
                });
            }
        }
        Ok(panes)
    }

    /// Commits a WAL write whose effects need to survive only on this boot.
    /// Callers must establish any power-loss invariant with a FULL write.
    fn commit_without_sync<T>(
        &mut self,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.commit_without_sync_with(false, write)
    }

    fn commit_current_without_sync<T>(
        &mut self,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.commit_without_sync_with(true, write)
    }

    fn commit_without_sync_with<T>(
        &mut self,
        check_schema: bool,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut db = PragmaOverride::set(&mut self.db, "synchronous", "NORMAL")
            .map_err(|error| error.to_string())?;
        let validated_schema_cookie = &self.validated_schema_cookie;
        let committed = (|| {
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            if check_schema {
                schema::require_current_with_cache(&tx, validated_schema_cookie)?;
            }
            let result = write(&tx)?;
            tx.commit().map_err(|error| error.to_string())?;
            Ok(result)
        })();
        let restored = db.restore().map_err(|error| error.to_string());
        committed.and_then(|result| restored.map(|()| result))
    }

    /// Opens the registry in this installation's data directory.
    pub(crate) fn open() -> Result<Self, String> {
        let path = Self::installed_path()?;
        crate::damaged_database::finish(&path).map_err(|error| error.to_string())?;
        Self::at(&path)
    }

    /// As [`Self::open`], but replaces a damaged registry by what can still be
    /// read of it. Nothing else may have it open.
    pub(crate) fn open_or_repair() -> Result<Self, String> {
        Self::open_or_repair_at(&Self::installed_path()?)
    }

    fn open_or_repair_at(path: &Path) -> Result<Self, String> {
        crate::damaged_database::finish(path).map_err(|error| error.to_string())?;
        if crate::damaged_database::noted(path).is_some()
            && let Err(error) = damaged::repair(path)
        {
            // It may have worked until now, so a full disk that keeps it from
            // being replaced needn't keep the service from starting. Only one
            // whose replacement began can't be opened.
            tracing::error!(%error, "the damaged workspace registry could not be replaced");
            crate::damaged_database::finish(path).map_err(|error| error.to_string())?;
        }
        Self::at(path).or_else(|error| {
            // A registry that isn't there has nothing to look at.
            if path.exists() && damaged::repair(path)? {
                Self::at(path)
            } else {
                Err(error)
            }
        })
    }

    /// Has the next start repair this installation's registry if it is
    /// damaged, which one that reads only its sound pages wouldn't find.
    pub(crate) fn look_for_damage() -> Result<(), String> {
        crate::host::damaged::look(&Self::installed_path()?)
    }

    /// Opens or creates the registry at `path`.
    pub(crate) fn at(path: &Path) -> Result<Self, String> {
        let (db, cookie) = schema::open(path)?;
        let validated_file_id = file_id(path);
        execution_deltas::install(&db)?;
        automation_changes::watch(&db, AutomationsChanged::for_database(path))?;
        // Opening admits the schema in a write transaction. The daemon opens
        // its connections before it locks the host; watch what follows.
        #[cfg(debug_assertions)]
        crate::host::lock::write_order::watch(&db);
        Ok(Self::with_connection(
            path,
            db,
            Some(cookie),
            validated_file_id,
        ))
    }

    fn with_connection(
        path: &Path,
        db: Connection,
        validated_schema_cookie: Option<i64>,
        validated_file_id: Option<(u64, u64)>,
    ) -> Self {
        Self {
            db,
            path: path.to_owned(),
            validated_schema_cookie: schema::CookieCache::new(validated_schema_cookie),
            validated_file_id,
            reserved_terminal_ids: Default::default(),
            stopping: false,
            ended_providers: Default::default(),
            concurrency: std::sync::Arc::new(crate::agent_execution::concurrency::Setting::fixed(
                crate::agent_execution::concurrency::DEFAULT_TOTAL,
            )),
            mail_posted: Default::default(),
            write_turn: super::lock::WriteTurn::for_database(path),
            unsynced: std::sync::Arc::new(late_sync::Unsynced::new(path)),
            prompt_settled_generation: 0,
        }
    }

    /// Read the predecessor's committed rows while the selected daemon is
    /// reopening its writers. This connection never migrates or publishes.
    #[cfg(target_os = "linux")]
    pub(in crate::host) fn read_reopening_workspace<T>(
        read: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let dirs = crate::instance::project_dirs()
            .ok_or_else(|| "the data directory is unavailable".to_owned())?;
        let path = dirs.data_dir().join(FILE_NAME);
        Self::read_reopening_workspace_at(&path, read)
    }

    #[cfg(target_os = "linux")]
    fn read_reopening_workspace_at<T>(
        path: &Path,
        read: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let registry = Self::with_connection(path, schema::open_readonly(path)?, None, None);
        registry
            .db
            .busy_timeout(Duration::from_millis(250))
            .map_err(|error| error.to_string())?;
        let snapshot = registry
            .db
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        schema::require_published_snapshot(&snapshot)?;
        let value = read(&registry)?;
        snapshot.commit().map_err(|e| e.to_string())?;
        Ok(value)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Applies `setting`'s agent concurrency limit here and in every
    /// connection opened from this one afterwards.
    pub(crate) fn use_concurrency(
        &mut self,
        setting: crate::agent_execution::concurrency::Setting,
    ) {
        self.concurrency = std::sync::Arc::new(setting);
    }

    /// How many agent runs may be active at once now.
    pub(crate) fn concurrency(&self) -> usize {
        self.concurrency.current()
    }

    fn installed_path() -> Result<std::path::PathBuf, String> {
        let dirs = crate::instance::project_dirs()
            .ok_or_else(|| "the data directory is unavailable".to_owned())?;
        Ok(dirs.data_dir().join(FILE_NAME))
    }

    /// The schema of this installation's store, or `None` if it has none; see
    /// [`schema::stored_version`].
    pub(crate) fn stored_schema() -> Result<Option<u32>, String> {
        schema::stored_version(&Self::installed_path()?)
    }

    /// The schema of this installation's store, if only a newer release can use
    /// it.
    pub(crate) fn newer_schema() -> Result<Option<u32>, String> {
        Self::newer_schema_at(&Self::installed_path()?)
    }

    fn newer_schema_at(path: &Path) -> Result<Option<u32>, String> {
        Ok(schema::stored_version(path)?.filter(|&stored| stored > SCHEMA_VERSION))
    }

    /// Converts this installation's store back to schema `target`; see
    /// [`schema::downgrade`].
    pub(crate) fn downgrade(target: u32) -> Result<Option<u32>, String> {
        schema::downgrade(&Self::installed_path()?, target)
    }

    pub(crate) fn stored_schema_at(path: &Path) -> Result<Option<u32>, String> {
        schema::stored_version(path)
    }

    #[cfg(test)]
    pub(crate) fn downgrade_at(path: &Path, target: u32) -> Result<Option<u32>, String> {
        schema::downgrade(path, target)
    }

    /// Independent WAL connection for low-rate execution transactions. The
    /// caller can hold its own mutex without stalling terminal delivery behind
    /// the global host lock while SQLite commits or waits for another writer.
    pub(crate) fn execution_connection(&self) -> Result<Self, String> {
        let mut connection = match self.fast_execution_connection() {
            Some(connection) => connection,
            None => Self::at(&self.path)?,
        };
        connection.concurrency = self.concurrency.clone();
        connection.mail_posted = self.mail_posted.clone();
        Ok(connection)
    }

    /// Opens a sibling connection against the already-admitted WAL file
    /// without re-scanning `sqlite_schema` or taking `BEGIN IMMEDIATE`. Any
    /// file, permission, journal-mode or schema-cookie drift falls back to
    /// [`Self::at`].
    fn fast_execution_connection(&self) -> Option<Self> {
        let expected_cookie = self.validated_schema_cookie.get()?;
        let expected_file = self.validated_file_id?;
        if file_id(&self.path) != Some(expected_file) {
            return None;
        }
        let db = schema::connect(&self.path, false).ok()?;
        if db.is_readonly(rusqlite::MAIN_DB).ok()? {
            return None;
        }
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
            .ok()?;
        if db
            .pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0))
            .ok()?
            != 1
        {
            return None;
        }
        if db
            .pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
            .ok()?
            != 2
        {
            return None;
        }
        let tx = db.unchecked_transaction().ok()?;
        let version: u32 = tx
            .pragma_query_value(Some("main"), "user_version", |r| r.get(0))
            .ok()?;
        if version != SCHEMA_VERSION {
            return None;
        }
        let cookie: i64 = tx
            .pragma_query_value(Some("main"), "schema_version", |r| r.get(0))
            .ok()?;
        if cookie != expected_cookie {
            return None;
        }
        let journal: String = tx
            .pragma_query_value(Some("main"), "journal_mode", |r| r.get(0))
            .ok()?;
        if !journal.eq_ignore_ascii_case("wal") {
            return None;
        }
        tx.commit().ok()?;
        if file_id(&self.path) != Some(expected_file) {
            return None;
        }
        execution_deltas::install(&db).ok()?;
        automation_changes::watch(&db, AutomationsChanged::for_database(&self.path)).ok()?;
        #[cfg(debug_assertions)]
        crate::host::lock::write_order::watch(&db);
        Some(Self::with_connection(
            &self.path,
            db,
            Some(expected_cookie),
            Some(expected_file),
        ))
    }

    /// Locks `registry` to write it while holding the host mutex, which the
    /// caller locks after this.
    #[track_caller]
    pub(in crate::host) fn lock_for_host_writes(
        registry: &std::sync::Mutex<Self>,
    ) -> HostWrites<'_> {
        let registry = Self::lock_syncing_late(registry);
        HostWrites {
            _turn: registry.take_write_turn(),
            registry,
        }
    }

    /// Locks `registry` for writes that lock the host themselves; see
    /// [`LateSync`].
    pub(in crate::host) fn lock_syncing_late(registry: &std::sync::Mutex<Self>) -> LateSync<'_> {
        LateSync::new(registry.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// This database's write turn, for a test that writes the host's own
    /// registry while holding the host or watches the turn.
    #[cfg(test)]
    pub(in crate::host) fn write_turn(&self) -> std::sync::Arc<super::lock::WriteTurn> {
        std::sync::Arc::clone(&self.write_turn)
    }

    /// Takes this database's turn to write while holding the host mutex, or
    /// to lock the host inside a write; see [`super::lock::WriteTurn`]. Take
    /// it before locking the host.
    #[track_caller]
    pub(in crate::host) fn take_write_turn(&self) -> super::lock::TakenTurn {
        self.write_turn.take(BUSY_TIMEOUT)
    }

    /// Open projects in registry order. A single query is a coherent read.
    pub(super) fn projects(&self) -> Result<Vec<ModelProject>, String> {
        project_rows(&self.db)
    }

    pub(super) fn project_is_open(&self, repository: &Path) -> Result<bool, String> {
        let key = repository_key(repository)?;
        self.db
            .prepare_cached("SELECT 1 FROM projects WHERE repository = ?1")
            .and_then(|mut statement| statement.exists(params![key]))
            .map_err(|error| error.to_string())
    }

    /// The key of the open project whose common Git directory is `common`:
    /// that directory, or its main checkout when the project was opened as a
    /// folder before Git was set up in it.
    pub(super) fn project_of_repository(&self, common: &Path) -> Result<Option<PathBuf>, String> {
        let key = repository_key(common)?;
        let checkout = crate::project_location::main_checkout_of(common)
            .map(repository_key)
            .transpose()?;
        self.db
            .prepare_cached(
                "SELECT repository FROM projects
                 WHERE repository = ?1 OR (repository = ?2 AND kind = 'git')
                 ORDER BY repository = ?1 DESC LIMIT 1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row(params![key, checkout], |row| {
                        row.get::<_, String>(0).map(PathBuf::from)
                    })
                    .optional()
            })
            .map_err(|error| error.to_string())
    }

    pub(super) fn channel_was_deleted(&self, channel: ChannelId) -> Result<bool, String> {
        self.db
            .prepare_cached("SELECT 1 FROM deleted_channels WHERE id = ?1")
            .and_then(|mut statement| statement.exists(params![channel.to_string()]))
            .map_err(|error| error.to_string())
    }

    /// The whole model, ordered by the ranks the registry assigned.
    pub(crate) fn model(&self) -> Result<WorkspaceModel, String> {
        // Independent execution and workspace writers can commit between SQL
        // statements. Pin one WAL snapshot for metadata and every model table.
        self.in_read_snapshot(|| self.model_snapshot(SCHEMA_VERSION))
    }

    /// A directory read needs only views with panes, and of each pane only
    /// the session it shows. Keep their order and read lineage, placement and
    /// the agents of the listed sessions against the same WAL snapshot.
    pub(super) fn with_session_directory<T>(
        &self,
        read: impl FnOnce(SessionDirectorySnapshot) -> Result<T, String>,
    ) -> Result<T, String> {
        self.in_read_snapshot(|| {
            read(SessionDirectorySnapshot {
                projects: project_rows(&self.db)?,
                channels: channel_rows(&self.db, SCHEMA_VERSION)?,
                views: views::store::occupied_members(&self.db)?,
            })
        })
    }

    /// The saved pane `id`, descriptor and all.
    pub(super) fn saved_pane(
        &self,
        id: crate::model::CardId,
    ) -> Result<Option<crate::workspace_model::views::Pane>, String> {
        views::store::saved_pane(&self.db, id)
    }

    fn in_read_snapshot<T>(&self, read: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let snapshot = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let result = read()?;
        snapshot.commit().map_err(|e| e.to_string())?;
        Ok(result)
    }

    /// The authoritative owner of one pane, without inspecting unrelated descriptors.
    pub(crate) fn pane_view(
        &self,
        pane: crate::model::CardId,
    ) -> Result<Option<crate::workspace_model::views::View>, String> {
        let snapshot = self
            .db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let view = self.pane_view_in_snapshot(pane)?;
        snapshot.commit().map_err(|error| error.to_string())?;
        Ok(view)
    }

    /// The canonical pane that supplied the source of a terminal handoff.
    pub(super) fn chat_handoff_pane(
        &self,
        source: crate::model::TerminalId,
    ) -> Result<Option<crate::model::CardId>, String> {
        views::store::chat_pane(&self.db, source)
    }

    /// A window can save the return before or after its shared edit arrives.
    pub(super) fn pane_still_matches_chat_handoff(
        &self,
        card: crate::model::CardId,
        source: crate::model::TerminalId,
        replacement: crate::model::TerminalId,
    ) -> Result<bool, String> {
        self.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM panes WHERE id = ?1 AND
                  ((kind = 'chat' AND resource = ?2) OR (kind = 'terminal' AND resource = ?3)))",
            )
            .and_then(|mut statement| {
                statement.query_row(
                    rusqlite::params![
                        card.to_string(),
                        source.to_string(),
                        replacement.to_string()
                    ],
                    |row| row.get(0),
                )
            })
            .map_err(|error| error.to_string())
    }

    pub(crate) fn title_channel_for_chat(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Option<ChannelId>, String> {
        let card = match views::store::chat_pane(&self.db, id)? {
            Some(card) => Some(card),
            None => views::store::terminal_pane(&self.db, id)?,
        };
        self.title_channel(card)
    }

    pub(crate) fn title_channel_for_terminal(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Option<ChannelId>, String> {
        self.title_channel(views::store::terminal_pane(&self.db, id)?)
    }

    fn title_channel(
        &self,
        card: Option<crate::model::CardId>,
    ) -> Result<Option<ChannelId>, String> {
        let Some(card) = card else {
            return Ok(None);
        };
        match views::store::owner(&self.db, card)? {
            Some(crate::workspace_model::views::Scope::Channel(id)) => Ok(Some(id)),
            _ => Ok(None),
        }
    }

    pub(crate) fn channel(&self, id: ChannelId) -> Result<Option<ModelChannel>, String> {
        channel_row(&self.db, id)
    }

    /// The agent session lineage that created channel `id`, if an agent did.
    pub(crate) fn channel_creator(
        &self,
        id: ChannelId,
    ) -> Result<Option<crate::agent_execution::Lineage>, String> {
        self.db
            .query_row(
                "SELECT creator_lineage FROM channels WHERE id = ?1",
                [id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .flatten()
            .map(|lineage| {
                lineage
                    .parse()
                    .map(crate::agent_execution::Lineage)
                    .map_err(|_| format!("stored channel creator `{lineage}` is invalid"))
            })
            .transpose()
    }

    /// The channels that may show no name yet: none given by a person, an
    /// agent or their conversation. One named after a Muse conversation is
    /// among them, since builds before Muse's own names were told from a
    /// title saved those.
    pub(crate) fn unnamed_channels(&self) -> Result<Vec<ChannelId>, String> {
        self.db
            .prepare_cached(
                "SELECT id FROM channels
                  WHERE agent_title IS NULL AND internal = 0
                    AND (title = '' OR (title = ?1 AND title_source = ?2)
                         OR (title GLOB '[[]cagents * from *' AND title_source <> ?5)
                         OR (title_source = ?3 AND EXISTS (
                               SELECT 1 FROM view_scopes s JOIN panes p ON p.scope = s.id
                                WHERE s.channel = channels.id AND p.kind = 'chat'
                                  AND p.provider = ?4)))",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(
                        params![
                            crate::workspace_model::UNNAMED_CONVERSATION,
                            ChannelTitleSource::Prompt as i64,
                            ChannelTitleSource::Provider as i64,
                            "Muse",
                            ChannelTitleSource::Manual as i64,
                        ],
                        |row| row.get::<_, String>(0),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?
            .iter()
            .map(|id| parse_channel_id(id))
            .collect()
    }

    fn pane_view_in_snapshot(
        &self,
        pane: crate::model::CardId,
    ) -> Result<Option<crate::workspace_model::views::View>, String> {
        views::store::owner(&self.db, pane)?
            .map(|scope| views::store::read_stored(&self.db, &scope))
            .transpose()
            .map(Option::flatten)
    }

    fn identity(&self) -> Result<Uuid, String> {
        Self::identity_in(&self.db)
    }

    fn identity_in(db: &Connection) -> Result<Uuid, String> {
        let identity: String = db
            .query_row("SELECT identity FROM metadata WHERE key = 0", [], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?;
        identity
            .parse()
            .map_err(|error: uuid::Error| error.to_string())
    }

    fn sequence(&self) -> Result<u64, String> {
        self.db
            .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
                row.get::<_, i64>(0)
            })
            .map(|sequence| sequence as u64)
            .map_err(|error| error.to_string())
    }

    /// Metadata-only queries pin the same coherent WAL snapshot as full reads.
    pub(crate) fn metadata(
        &self,
        query: crate::workspace_model::metadata::Query,
    ) -> Result<crate::workspace_model::metadata::Reply, String> {
        let snapshot = self
            .db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let reply = self.metadata_in_snapshot(query)?;
        snapshot.commit().map_err(|error| error.to_string())?;
        Ok(reply)
    }

    pub(super) fn metadata_in_snapshot(
        &self,
        query: crate::workspace_model::metadata::Query,
    ) -> Result<crate::workspace_model::metadata::Reply, String> {
        use crate::workspace_model::metadata::{Query, Reply};
        let identity = self.identity()?;
        let version = || -> Result<u32, String> {
            self.db
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .map_err(|error| error.to_string())
        };
        Ok(match query {
            Query::Identity => Reply::Identity(identity),
            Query::Projects => Reply::Projects {
                identity,
                projects: project_rows(&self.db)?,
            },
            Query::Agents => Reply::Agents {
                identity,
                agents: self.workspace_agents_for_schema(version()?)?,
            },
            Query::AgentLabels => Reply::AgentLabels {
                identity,
                labels: self.agent_labels_for_schema(version()?)?,
            },
            Query::Sequence => Reply::Sequence {
                identity,
                sequence: self.sequence()?,
            },
        })
    }

    /// One coherent initial subscriber snapshot, including retained closed identities.
    pub(crate) fn subscriber_snapshot(
        &self,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), String> {
        let snapshot = self
            .db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let result = self.subscriber_snapshot_for_schema(SCHEMA_VERSION)?;
        snapshot.commit().map_err(|error| error.to_string())?;
        Ok(result)
    }

    /// Reads the version of the published layout already checked by
    /// `read_reopening_workspace`, in the same transaction as its rows.
    #[cfg(target_os = "linux")]
    pub(super) fn subscriber_snapshot_in_snapshot(
        &self,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), String> {
        let version = self
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|error| error.to_string())?;
        self.subscriber_snapshot_for_schema(version)
    }

    fn subscriber_snapshot_for_schema(
        &self,
        version: u32,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), String> {
        let model = self.model_snapshot(version)?;
        let closed = views::store::closed_pane_ids(&self.db, version)?;
        Ok((model, closed))
    }

    fn model_snapshot(&self, version: u32) -> Result<WorkspaceModel, String> {
        let (identity, sequence) = self
            .db
            .query_row(
                "SELECT identity, sequence FROM metadata WHERE key = 0",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|error| error.to_string())?;
        #[cfg(test)]
        pause(Pause::SequenceRead);
        let identity = identity.parse::<Uuid>().map_err(|error| {
            format!("stored registry identity `{identity}` is unreadable: {error}")
        })?;
        let projects = project_rows(&self.db)?;
        let channels = channel_rows(&self.db, version)?;
        let closed_projects = self
            .db
            .prepare("SELECT repository FROM closed_projects ORDER BY repository")
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let navigation_orders = self
            .db
            .prepare("SELECT repository, items FROM navigation_orders ORDER BY repository")
            .map_err(|error| error.to_string())?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|(repository, items)| {
                let items = serde_json::from_str(&items);
                Some(crate::workspace_model::NavigationOrder {
                    items: records::readable("navigation_orders", &repository, items)?,
                    repository: PathBuf::from(repository),
                })
            })
            .collect();
        Ok(WorkspaceModel {
            navigation_orders,
            project_order: project_order::read(&self.db)?,
            // A published predecessor before schema 39 has only person-owned
            // browser panes. A missing table in a newer schema is an error.
            browser_agents: if version >= BROWSER_OWNERS_SCHEMA {
                browser_owners::list(&self.db)?
            } else {
                Vec::new()
            },
            views: views::store::all_with_chat_successions(&self.db)?,
            agents: self.workspace_agents_for_schema(version)?,
            identity,
            sequence: sequence as u64,
            projects,
            channels,
            closed_projects,
        })
    }

    /// Applies one edit as a single transaction, bumping `sequence` when it
    /// changed anything.
    ///
    /// The caller has already resolved the edit's repository key; this never
    /// touches the filesystem, so an edit is decided entirely from the store.
    #[cfg(test)]
    pub(crate) fn apply(&mut self, edit: &ModelEdit) -> Result<Applied, String> {
        let applied = self.apply_delta(edit)?;
        Ok(Applied {
            model: self.model()?,
            sequence: applied.receipt.sequence,
            changed: applied.changed,
            effects: applied.receipt.effects,
        })
    }

    pub(in crate::host) fn pending_terminal_save_fixture_error() -> Result<(), String> {
        #[cfg(feature = "development")]
        if std::env::var_os("CAGENTS_EVIDENCE_FIXTURE").is_some_and(|root| {
            PathBuf::from(root)
                .join("home/.config/fixture-pending-terminal-save-error")
                .exists()
        }) {
            return Err("fixture refused the pending terminal completion save".into());
        }
        Ok(())
    }

    pub(crate) fn apply_delta(&mut self, edit: &ModelEdit) -> Result<DeltaApplied, String> {
        if matches!(edit, ModelEdit::ChangeView {
            change: crate::workspace_model::views::Change::Update { before, pane }, ..
        } if before.pending_terminal_start && !pane.pending_terminal_start)
        {
            Self::pending_terminal_save_fixture_error()?;
        }
        self.apply_delta_guarded(edit, None, None, |_, _| Ok(()))
            .map_err(String::from)
    }

    /// Acquire SQL writer admission before retaining resident serialization.
    /// The guard outlives commit, but never waits for BEGIN IMMEDIATE.
    pub(super) fn apply_delta_guarded<G>(
        &mut self,
        edit: &ModelEdit,
        serving: Option<&crate::model::HostSessionProof>,
        chat_source: Option<ChatSourceEdit<'_>>,
        guard: impl FnOnce(bool, &rusqlite::Connection) -> Result<G, EditError>,
    ) -> Result<DeltaApplied, EditError> {
        self.apply_chat_source_delta(edit, serving, None, false, |seen, sql| {
            guard(seen, sql).map(|guard| (guard, chat_source))
        })
    }

    pub(super) fn apply_chat_source_delta<'edit, G>(
        &mut self,
        edit: &ModelEdit,
        serving: Option<&crate::model::HostSessionProof>,
        creator: Option<crate::agent_execution::Lineage>,
        fire_before_commit: bool,
        guard: impl FnOnce(
            bool,
            &rusqlite::Connection,
        ) -> Result<(G, Option<ChatSourceEdit<'edit>>), EditError>,
    ) -> Result<DeltaApplied, EditError> {
        self.apply_chat_source_delta_with_channel(
            edit,
            serving,
            creator,
            None,
            fire_before_commit,
            guard,
        )
    }

    pub(super) fn apply_chat_source_delta_with_channel<'edit, G>(
        &mut self,
        edit: &ModelEdit,
        serving: Option<&crate::model::HostSessionProof>,
        creator: Option<crate::agent_execution::Lineage>,
        create_channel: Option<&CreateChannelSpec>,
        fire_before_commit: bool,
        guard: impl FnOnce(
            bool,
            &rusqlite::Connection,
        ) -> Result<(G, Option<ChatSourceEdit<'edit>>), EditError>,
    ) -> Result<DeltaApplied, EditError> {
        self.commit_delta(
            edit,
            serving,
            None,
            creator,
            create_channel,
            |seen, sql| guard(seen, sql).map(|(guard, source)| (guard, false, source)),
            true,
            fire_before_commit,
        )
    }

    /// Reopens a project through the close its requester observed, unless
    /// the requester withdrew the open first.
    pub(super) fn apply_observed_project_reopen(
        &mut self,
        edit: &ModelEdit,
        observed: crate::workspace_model::ProjectCloseObservation,
        fire_before_commit: bool,
        withdrawn: impl FnOnce() -> bool,
    ) -> Result<DeltaApplied, EditError> {
        debug_assert!(matches!(edit, ModelEdit::ReopenProject { .. }));
        self.commit_delta(
            edit,
            None,
            Some(observed),
            None,
            None,
            |_, _| unless_withdrawn(withdrawn),
            true,
            fire_before_commit,
        )
    }

    /// Like [`Registry::apply_delta_guarded`], but preserves a caller's
    /// structured resident-admission refusal. The chat guard can authorize a
    /// fallback when the provider explicitly cleared its title.
    pub(super) fn apply_title_delta<G, E>(
        &mut self,
        edit: &ModelEdit,
        fire_before_commit: bool,
        guard: impl FnOnce(&rusqlite::Connection) -> Result<(G, bool), E>,
    ) -> Result<DeltaApplied, E>
    where
        E: From<String> + From<EditError>,
    {
        self.commit_delta(
            edit,
            None,
            None,
            None,
            None,
            |_, sql| guard(sql).map(|(guard, cleared)| (guard, cleared, None)),
            true,
            fire_before_commit,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_busy_handler_for_test(
        &self,
        handler: Option<fn(i32) -> bool>,
    ) -> rusqlite::Result<()> {
        self.db.busy_handler(handler)
    }

    /// [`Registry::apply_delta_guarded`], checking the store's schema and
    /// layout first unless `check_schema` is false: only for a caller that
    /// holds the store alone and checked it once already, since another
    /// process could otherwise have migrated it between edits.
    fn commit_delta<'edit, G, E>(
        &mut self,
        edit: &ModelEdit,
        serving: Option<&crate::model::HostSessionProof>,
        observed_close: Option<crate::workspace_model::ProjectCloseObservation>,
        creator: Option<crate::agent_execution::Lineage>,
        create_channel: Option<&CreateChannelSpec>,
        guard: impl FnOnce(
            bool,
            &rusqlite::Connection,
        ) -> Result<(G, bool, Option<ChatSourceEdit<'edit>>), E>,
        check_schema: bool,
        fire_before_commit: bool,
    ) -> Result<DeltaApplied, E>
    where
        E: From<String> + From<EditError>,
    {
        debug_assert!(
            create_channel.is_none()
                || matches!(
                    edit,
                    ModelEdit::ChangeView {
                        change: crate::workspace_model::views::Change::Transfer { .. }
                            | crate::workspace_model::views::Change::Insert { .. },
                        ..
                    }
                ),
            "atomic channel creation only pairs with a pane transfer or insert"
        );
        // The guard may lock the host inside the transaction.
        let _turn = self.take_write_turn();
        let transaction = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if check_schema {
            schema::require_current_with_cache(&transaction, &self.validated_schema_cookie)?;
        }
        let seen = match edit {
            ModelEdit::ChangeView { operation, .. } => {
                views::operation_seen(&transaction, *operation)?
            }
            _ => false,
        };
        let (resident_guard, provider_title_cleared, chat_source) = guard(seen, &transaction)?;
        let mut created_channel = None;
        if !seen && let Some(spec) = create_channel {
            match insert_channel_row(&transaction, spec, creator)? {
                ChannelInsert::Created => {
                    // Do not seed an empty view here: let `views::apply_with_chat_source`
                    // create the destination scope in this same transaction so
                    // `effects.views` carries one clean `before: None, after: Some(rev)`.
                    created_channel = Some(spec.id);
                }
                ChannelInsert::AlreadyExists => {}
                ChannelInsert::Deleted => {
                    return Err(EditError::ChangeRefused(
                        "That channel was closed; run the move again".into(),
                    )
                    .into());
                }
                ChannelInsert::ProjectClosed => {
                    return Err(EditError::ChangeRefused(
                        "The destination project is no longer open".into(),
                    )
                    .into());
                }
            }
        }
        let mut recorder = views::Recorder::default();
        let mut removed_channels = Vec::new();
        let changed = match edit {
            ModelEdit::SeedView { .. } | ModelEdit::ChangeView { .. } => views::apply_with_chat_source(&transaction, edit, &mut recorder, serving, chat_source)?,
            ModelEdit::ResetNavigation { .. } | ModelEdit::ReorderNavigation { .. } => navigation::apply(&transaction, edit)?,
            ModelEdit::ReorderProjects { .. } | ModelEdit::SeedProjectOrder { .. } => project_order::apply(&transaction, edit)?,
            ModelEdit::AgentsChanged => {
                return Err("Agent model changes are committed by the execution service"
                    .to_owned()
                    .into());
            }
            ModelEdit::RetiredChannelWorkChanged => {
                return Err(crate::terminal_ipc::RETIRED_CHANNEL_WORK.to_owned().into());
            }
            ModelEdit::OpenProject {
                repository,
                name,
                kind,
            }
            | ModelEdit::ReopenProject {
                repository,
                name,
                kind,
            } => {
                let key = repository_key(repository)?;
                let explicit = matches!(edit, ModelEdit::ReopenProject { .. });
                let already_open = observed_close
                    .map(|observed| project_reopen_needed(&transaction, repository, observed))
                    .transpose()?
                    == Some(false);
                let tombstoned: bool = transaction
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM closed_projects WHERE repository = ?1)",
                        params![key],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if tombstoned && !explicit {
                    false
                } else {
                    let reopened = if explicit {
                        transaction
                            .execute(
                                "DELETE FROM closed_projects WHERE repository = ?1",
                                params![key],
                            )
                            .map_err(|error| error.to_string())?
                            > 0
                    } else {
                        false
                    };
                    let given = project_names::given(&transaction, key)?;
                    let name = given.as_ref().unwrap_or(name);
                    let existing: Option<(String, String)> = transaction
                        .query_row(
                            "SELECT name, kind FROM projects WHERE repository = ?1",
                            params![key],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(|error| error.to_string())?;
                    let own_git_open: bool = transaction
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM projects WHERE repository = ?1)",
                            params![repository_key(&repository.join(".git"))?],
                            |row| row.get(0),
                        )
                        .map_err(|error| error.to_string())?;
                    match existing {
                        Some((current, held)) => {
                            let held = parse_kind(&held)?;
                            let kind = held.opened_again(*kind, own_git_open);
                            let name = if already_open { &current } else { name };
                            if current == *name && held == kind {
                                reopened
                            } else {
                                transaction
                                    .execute(
                                        "UPDATE projects SET name = ?2, kind = ?3 \
                                         WHERE repository = ?1",
                                        params![key, name, kind_name(kind)],
                                    )
                                    .map_err(|error| error.to_string())?;
                                true
                            }
                        }
                        None => {
                            let ordinal = take_ordinal(&transaction, "next_project_ordinal")?;
                            transaction
                                .execute(
                                    "INSERT INTO projects(repository, name, ordinal, kind) \
                                 VALUES (?1, ?2, ?3, ?4)",
                                    params![key, name, ordinal, kind_name(*kind)],
                                )
                                .map_err(|error| error.to_string())?;
                            true
                        }
                    }
                }
            }
            // The channels go with it through the foreign key's cascade, which
            // `foreign_keys = ON` is verified to enforce: a channel in a project
            // nobody has open is reachable from no window's sidebar.
            ModelEdit::CloseProject { repository } => {
                close_project(&transaction, repository, None, &mut recorder, &mut removed_channels)?
            }
            ModelEdit::CloseConfirmedProject {
                repository,
                channels,
            } => close_project(
                &transaction,
                repository,
                Some(channels),
                &mut recorder,
                &mut removed_channels,
            )?,
            ModelEdit::CreateChannel {
                id,
                repository,
                title,
                title_source,
                checkout,
            } => {
                let spec = CreateChannelSpec {
                    id: *id,
                    repository: repository.clone(),
                    title: title.clone(),
                    title_source: *title_source,
                    checkout: checkout.clone(),
                };
                match insert_channel_row(&transaction, &spec, creator)? {
                    ChannelInsert::Created => {
                        // A named channel survives an unattended empty view. Seed
                        // it here so opening its first pane needs one fewer write.
                        if title_source.is_given() && !title.is_empty() {
                            views::apply_recorded(
                                &transaction,
                                &ModelEdit::SeedView {
                                    scope: crate::workspace_model::views::Scope::Channel(*id),
                                    panes: Vec::new(),
                                    closed: Vec::new(),
                                },
                                &mut recorder,
                                serving,
                            )?;
                        }
                        true
                    }
                    ChannelInsert::AlreadyExists | ChannelInsert::Deleted => false,
                    ChannelInsert::ProjectClosed => {
                        let key = repository_key(repository)?;
                        return Err(format!(
                            "no project owns `{key}`; open the project before creating a channel in it"
                        )
                        .into());
                    }
                }
            }
            // An unknown id is a no-op rather than an error: a retitle that
            // raced a delete must not resurrect the channel the delete removed,
            // and the window that issued it has nothing useful to do with a
            // failure.
            ModelEdit::RetitleChannel { id, title } => {
                transaction
                    .execute(
                        "UPDATE channels SET title = ?2, title_source = 2 WHERE id = ?1 AND (title <> ?2 OR title_source <> 2)",
                        params![id.to_string(), title],
                    )
                    .map_err(|error| error.to_string())?
                    > 0
            }
            // The agent's name is kept apart from the person's, which it
            // never changes; the channel's row says which one shows.
            ModelEdit::AgentRetitleChannel { id, title } => {
                let title = (!title.is_empty()).then_some(title);
                transaction
                    .execute(
                        "UPDATE channels SET agent_title = ?2 WHERE id = ?1 AND agent_title IS NOT ?2",
                        params![id.to_string(), title],
                    )
                    .map_err(|error| error.to_string())?
                    > 0
            }
            ModelEdit::SuggestChannelTitle { id, title, source } => {
                if source.is_given() || title.is_empty() {
                    return Err("channel title suggestions require a nonempty inferred title"
                        .to_owned()
                        .into());
                }
                transaction.execute(
                    "UPDATE channels SET title = ?2, title_source = ?3 WHERE id = ?1 AND (title = '' OR title_source < ?3)",
                    params![id.to_string(), title, *source as i64],
                ).map_err(|error| error.to_string())? > 0
            }
            ModelEdit::SuggestConversationTitle { id, card, expected_revision, title, source } => {
                if source.is_given() || (title.is_empty() && !provider_title_cleared) {
                    return Err("channel title suggestions require a nonempty inferred title"
                        .to_owned()
                        .into());
                }
                let view = views::read(&transaction, &crate::workspace_model::views::Scope::Channel(*id))?;
                if view.revision != *expected_revision || !view.may_name_channel(*card) {
                    return Err(
                        "The channel's primary conversation changed; title suggestion refused"
                            .to_owned()
                            .into(),
                    );
                }
                let retitled = transaction.execute(
                    "UPDATE channels SET title = ?2, title_source = ?3 WHERE id = ?1 \
                       AND (title = '' OR title_source <= ?3 OR (?4 AND title_source = ?5)) \
                       AND (?2 <> '' OR title_source = ?5) AND (title <> ?2 OR title_source <> ?3)",
                    params![id.to_string(), title, *source as i64, provider_title_cleared, ChannelTitleSource::Provider as i64],
                ).map_err(|error| error.to_string())? > 0;
                if retitled {
                    recorder.retitled(*id);
                }
                retitled
            }
            ModelEdit::RetireEmptyChannel { home, expected_view_revision }
            | ModelEdit::RetireUnnamedChannel { home, expected_view_revision } => {
                let preserve_name = matches!(edit, ModelEdit::RetireUnnamedChannel { .. });
                if channel_retirement::may_retire_in(&transaction, home, *expected_view_revision, preserve_name)? {
                    views::record_channel_removal(&transaction, home.channel, &mut recorder)?;
                    transaction.execute("DELETE FROM channels WHERE id=?1", params![home.channel.to_string()]).map_err(|e| e.to_string())? > 0
                } else { false }
            }
            ModelEdit::DeleteChannel { id } => {
                views::record_channel_removal(&transaction, *id, &mut recorder)?;
                // A lost creation reply can be retried after this deletion.
                // Keep its identity independently of the project and live row;
                // automatic empty-channel retirement still permits revival.
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO deleted_channels(id) \
                         SELECT id FROM channels WHERE id = ?1",
                        params![id.to_string()],
                    )
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute(
                        "DELETE FROM channels WHERE id = ?1",
                        params![id.to_string()],
                    )
                    .map_err(|error| error.to_string())?
                    > 0
            }
        };
        if let Some(channel_id) = created_channel {
            let destination = crate::workspace_model::views::Scope::Channel(channel_id);
            let landed = match edit {
                ModelEdit::ChangeView {
                    change: crate::workspace_model::views::Change::Transfer { id, .. },
                    ..
                } => views::owner(&transaction, *id)? == Some(destination),
                ModelEdit::ChangeView {
                    change: crate::workspace_model::views::Change::Insert { pane, .. },
                    ..
                } => views::owner(&transaction, pane.id)? == Some(destination),
                _ => false,
            };
            if !landed {
                let message = match edit {
                    ModelEdit::ChangeView {
                        change: crate::workspace_model::views::Change::Insert { .. },
                        ..
                    } => {
                        "A window showed this session in a pane meanwhile; run the move again to move that pane"
                    }
                    _ => "The pane changed while it moved; run the move again",
                };
                return Err(EditError::ChangeRefused(message.into()).into());
            }
        }
        let channel_created = created_channel.is_some()
            || (changed && matches!(edit, ModelEdit::CreateChannel { .. }));
        if changed {
            transaction
                .execute(
                    "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                    [],
                )
                .map_err(|error| error.to_string())?;
        }
        let sequence = transaction
            .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| error.to_string())? as u64;
        let mut effects = recorder.finish(&transaction)?;
        public_effects(&transaction, edit, &mut effects)?;
        if let Some(channel_id) = created_channel {
            record_channel(&transaction, channel_id, &mut effects)?;
        }
        effects.removed_channels.extend(removed_channels);
        // Opening a pane records its owner; closing one, or its channel or
        // project, forgets it through the foreign key.
        if execution_deltas::browser_owners_changed(&transaction)? {
            effects.browser_agents = Some(browser_owners::list(&transaction)?);
        }
        let identity: String = transaction
            .query_row("SELECT identity FROM metadata WHERE key = 0", [], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?;
        let identity = identity
            .parse()
            .map_err(|error: uuid::Error| error.to_string())?;
        // The edit publishes its own effects; its trigger inventory goes with
        // the transaction, so a committed edit cannot then report failure.
        execution_deltas::discard_execution_delta_in(&transaction)?;
        #[cfg(test)]
        pause(Pause::BeforeCommit);
        crate::host::torture_fault::hit_if(
            fire_before_commit && changed,
            crate::host::torture_fault::WORKSPACE_EDIT_BEFORE_COMMIT,
        );
        transaction.commit().map_err(|error| error.to_string())?;
        drop(resident_guard);
        #[cfg(test)]
        pause(Pause::AfterCommit);
        Ok(DeltaApplied {
            changed,
            channel_created,
            receipt: crate::workspace_model::delta::EditReceipt {
                identity,
                sequence,
                effects,
            },
        })
    }
}

fn insert_channel_row(
    transaction: &rusqlite::Transaction<'_>,
    spec: &CreateChannelSpec,
    creator: Option<crate::agent_execution::Lineage>,
) -> Result<ChannelInsert, EditError> {
    let key = repository_key(&spec.repository)?;
    let id = spec.id.to_string();
    let live: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE id = ?1)",
            [id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if live {
        return Ok(ChannelInsert::AlreadyExists);
    }
    let deleted: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM deleted_channels WHERE id = ?1)",
            [id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if deleted {
        return Ok(ChannelInsert::Deleted);
    }
    let owned: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE repository = ?1)",
            params![key],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !owned {
        return Ok(ChannelInsert::ProjectClosed);
    }
    let ordinal = take_ordinal(transaction, "next_channel_ordinal")?;
    // An agent's name is kept apart, over a channel that still awaits its
    // conversation's name. `ModelChannel::created` mirrors `agent_title` into
    // `created.title` for display, so keep SQLite's person/conversation
    // `title` column empty when the channel was created with an agent title;
    // otherwise the stored row looks manually named by the person and shadows
    // later agent renames.
    let created = ModelChannel::created(
        spec.id,
        spec.repository.clone(),
        spec.title.clone(),
        spec.title_source,
        None,
    );
    let stored_title = if created.title_source == ChannelTitleSource::Agent {
        ""
    } else {
        created.title.as_str()
    };
    transaction
        .execute(
            "INSERT INTO channels(id, repository, title, ordinal, title_source, checkout, agent_title, creator_lineage) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id.as_str(),
                key,
                stored_title,
                ordinal,
                stored_title_source(created.title_source),
                spec.checkout.as_deref().map(checkout_key).transpose()?,
                created.agent_title,
                creator.map(|lineage| lineage.to_string()),
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(ChannelInsert::Created)
}

/// Removes a project, and every channel inside it through the foreign key's
/// cascade, which `foreign_keys = ON` is verified to enforce: a channel in a
/// project nobody has open is reachable from no window's sidebar.
///
/// With `confirmed`, the channels the store holds for the project must be
/// exactly those, read in this same transaction, or nothing is removed.
fn close_project(
    transaction: &rusqlite::Transaction<'_>,
    repository: &Path,
    confirmed: Option<&BTreeSet<ChannelId>>,
    recorder: &mut views::Recorder,
    removed_channels: &mut Vec<ChannelId>,
) -> Result<bool, EditError> {
    let key = repository_key(repository)?;
    let channels = transaction
        .prepare("SELECT id FROM channels WHERE repository = ?1")
        .and_then(|mut statement| {
            statement
                .query_map(params![key], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?
        .iter()
        .map(|id| parse_channel_id(id))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if confirmed.is_some_and(|confirmed| *confirmed != channels) {
        return Err(EditError::ProjectChannelsConflict);
    }
    views::record_project_removal(transaction, repository, recorder)?;
    // A publisher can retry a creation whose receipt it missed after a
    // project close and reopen. Fence those IDs as for an explicit deletion.
    transaction
        .execute(
            "INSERT OR IGNORE INTO deleted_channels(id) SELECT id FROM channels WHERE repository = ?1",
            [key],
        )
        .map_err(|error| error.to_string())?;
    removed_channels.extend(channels);
    let removed = transaction
        .execute("DELETE FROM projects WHERE repository = ?1", params![key])
        .map_err(|error| error.to_string())?
        > 0;
    let recorded = transaction
        .execute(
            "INSERT OR IGNORE INTO closed_projects(repository) VALUES (?1)",
            params![key],
        )
        .map_err(|error| error.to_string())?
        > 0;
    if recorded {
        // This real close advances the same registry sequence at commit.
        // Repeating an already recorded close keeps the sequence it first had.
        transaction
            .execute(
                "INSERT INTO project_close_sequences(repository, close_sequence)
             SELECT ?1, sequence + 1 FROM metadata WHERE key=0",
                [key],
            )
            .map_err(|error| error.to_string())?;
    }
    if removed || recorded {
        automations::close_project(transaction, key, crate::chat::now_ms().unwrap_or(0))?;
    }
    Ok(removed || recorded)
}

fn project_reopen_needed(
    db: &Connection,
    repository: &Path,
    observed: crate::workspace_model::ProjectCloseObservation,
) -> Result<bool, EditError> {
    let key = repository_key(repository)?;
    let (registry, sequence) = db
        .query_row(
            "SELECT identity,sequence FROM metadata WHERE key=0",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
        )
        .map_err(|error| error.to_string())?;
    if registry != observed.registry.to_string() || sequence < observed.through {
        return Err(EditError::ProjectCloseChanged);
    }
    let close = db
        .query_row(
            "SELECT stamp.close_sequence FROM closed_projects AS closed
         LEFT JOIN project_close_sequences AS stamp USING(repository)
         WHERE closed.repository=?1",
            [key],
            |row| row.get::<_, Option<u64>>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let held = match close {
        Some(sequence) => sequence.is_some_and(|sequence| sequence <= observed.through),
        None => db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
                [key],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?,
    };
    if !held {
        return Err(EditError::ProjectCloseChanged);
    }
    // An earlier publication or another window already lifted this close.
    // The receipt reports its current row without applying stale metadata.
    Ok(close.is_some())
}

fn channel_rows(db: &Connection, version: u32) -> Result<Vec<ModelChannel>, String> {
    let columns = if version >= AGENT_NAMES_SCHEMA {
        CHANNEL_COLUMNS
    } else if version >= INTERNAL_CHANNELS_SCHEMA {
        CHANNEL_COLUMNS_BEFORE_AGENT_NAMES
    } else {
        CHANNEL_COLUMNS_BEFORE_INTERNAL
    };
    db.prepare_cached(&format!("SELECT {columns} FROM channels ORDER BY ordinal"))
        .map_err(|error| error.to_string())?
        .query_map([], channel_columns)
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(ChannelColumns::channel)
        .collect()
}

fn kind_name(kind: ProjectKind) -> &'static str {
    match kind {
        ProjectKind::Git => "git",
        ProjectKind::Folder => "folder",
    }
}

fn parse_kind(name: &str) -> Result<ProjectKind, String> {
    match name {
        "git" => Ok(ProjectKind::Git),
        "folder" => Ok(ProjectKind::Folder),
        _ => Err(format!("unknown project kind {name}")),
    }
}

fn project_rows(db: &Connection) -> Result<Vec<ModelProject>, String> {
    db.prepare_cached("SELECT repository, name, ordinal, kind FROM projects ORDER BY ordinal")
        .map_err(|error| error.to_string())?
        .query_map([], |row| {
            Ok(ModelProject {
                repository: PathBuf::from(row.get::<_, String>(0)?),
                name: row.get(1)?,
                ordinal: row.get::<_, i64>(2)? as u32,
                kind: parse_kind(&row.get::<_, String>(3)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        error.into(),
                    )
                })?,
            })
        })
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())
}

/// Canonical rows for a request's keys, including no-op receipts. A stale
/// client's optimistic value is not evidence of what the transaction kept.
fn public_effects(
    db: &Connection,
    edit: &ModelEdit,
    effects: &mut crate::workspace_model::delta::EditEffects,
) -> Result<(), String> {
    use crate::workspace_model::NavigationOrder;
    match edit {
        ModelEdit::OpenProject { repository, .. } | ModelEdit::ReopenProject { repository, .. } => {
            let row = db
                .query_row(
                    "SELECT name, ordinal, kind FROM projects WHERE repository = ?1",
                    [repository_key(repository)?],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(|error| error.to_string())?;
            match row {
                Some((name, ordinal, kind)) => effects.projects.push(ModelProject {
                    repository: repository.clone(),
                    name,
                    ordinal: ordinal as u32,
                    kind: parse_kind(&kind)?,
                }),
                None => effects.removed_projects.push(repository.clone()),
            }
        }
        ModelEdit::CloseProject { repository }
        | ModelEdit::CloseConfirmedProject { repository, .. } => {
            effects.removed_projects.push(repository.clone())
        }
        ModelEdit::CreateChannel { id, .. }
        | ModelEdit::RetitleChannel { id, .. }
        | ModelEdit::AgentRetitleChannel { id, .. }
        | ModelEdit::SuggestChannelTitle { id, .. }
        | ModelEdit::SuggestConversationTitle { id, .. }
        | ModelEdit::DeleteChannel { id } => record_channel(db, *id, effects)?,
        ModelEdit::RetireEmptyChannel { home, .. }
        | ModelEdit::RetireUnnamedChannel { home, .. } => {
            record_channel(db, home.channel, effects)?
        }
        ModelEdit::ResetNavigation { repository }
        | ModelEdit::ReorderNavigation { repository, .. } => {
            let encoded: Option<String> = db
                .query_row(
                    "SELECT items FROM navigation_orders WHERE repository = ?1",
                    [repository_key(repository)?],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            let items = encoded
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| error.to_string())?
                .unwrap_or_default();
            effects.navigation_orders.push(NavigationOrder {
                repository: repository.clone(),
                items,
            });
        }
        ModelEdit::ReorderProjects { .. } | ModelEdit::SeedProjectOrder { .. } => {
            effects.project_order = Some(project_order::read(db)?);
        }
        ModelEdit::SeedView { .. }
        | ModelEdit::ChangeView { .. }
        | ModelEdit::AgentsChanged
        | ModelEdit::RetiredChannelWorkChanged => {}
    }
    Ok(())
}

fn record_channel(
    db: &Connection,
    id: ChannelId,
    effects: &mut crate::workspace_model::delta::EditEffects,
) -> Result<(), String> {
    effects.channels.retain(|channel| channel.id != id);
    if let Some(channel) = channel_row(db, id)? {
        effects.channels.push(channel);
    } else {
        effects.removed_channels.push(id);
    }
    Ok(())
}

const CHANNEL_COLUMNS: &str =
    "id, repository, title, ordinal, title_source, checkout, internal, agent_title";
/// [`CHANNEL_COLUMNS`] of a published schema from before agents named
/// channels (59), as a reopening daemon reads its predecessor's.
const CHANNEL_COLUMNS_BEFORE_AGENT_NAMES: &str =
    "id, repository, title, ordinal, title_source, checkout, internal, NULL";
/// [`CHANNEL_COLUMNS`] of a published schema from before channels were
/// marked internal (51).
const CHANNEL_COLUMNS_BEFORE_INTERNAL: &str =
    "id, repository, title, ordinal, title_source, checkout, 0, NULL";

/// A `channels` row as [`CHANNEL_COLUMNS`] selects it.
struct ChannelColumns {
    id: String,
    repository: String,
    title: String,
    ordinal: i64,
    title_source: i64,
    checkout: Option<String>,
    internal: bool,
    agent_title: Option<String>,
}

fn channel_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChannelColumns> {
    Ok(ChannelColumns {
        id: row.get(0)?,
        repository: row.get(1)?,
        title: row.get(2)?,
        ordinal: row.get(3)?,
        title_source: row.get(4)?,
        checkout: row.get(5)?,
        internal: row.get(6)?,
        agent_title: row.get(7)?,
    })
}

impl ChannelColumns {
    /// The channel as the model lists it: `title` and `title_source` hold
    /// the person's name or else the conversation's, and an agent's name
    /// shows over the conversation's but not over the person's.
    fn channel(self) -> Result<ModelChannel, String> {
        let title_source = match self.title_source {
            0 => ChannelTitleSource::Prompt,
            1 => ChannelTitleSource::Provider,
            2 => ChannelTitleSource::Manual,
            _ => return Err("invalid stored channel title source".into()),
        };
        // Builds before a chat could be a new one called one that opened with
        // nothing to name it "Conversation", which is no name. Nor is the
        // line cagents heads another chat's message with.
        let unnamed = title_source == ChannelTitleSource::Prompt
            && self.title == crate::workspace_model::UNNAMED_CONVERSATION
            || title_source != ChannelTitleSource::Manual
                && crate::agent_execution::mailbox::opens_with_heading(&self.title);
        let mut title = if unnamed { String::new() } else { self.title };
        // Nor did they shorten a prompt as it is shortened now.
        crate::workspace_model::tidy_channel_title(&mut title, title_source);
        let named_by_person = title_source == ChannelTitleSource::Manual && !title.is_empty();
        let (title, title_source) = match &self.agent_title {
            Some(agent) if !named_by_person => (agent.clone(), ChannelTitleSource::Agent),
            _ => (title, title_source),
        };
        Ok(ModelChannel {
            title_source,
            id: parse_channel_id(&self.id)?,
            repository: PathBuf::from(self.repository),
            title,
            ordinal: self.ordinal as u32,
            checkout: self.checkout.map(PathBuf::from),
            internal: self.internal,
            agent_title: self.agent_title,
        })
    }
}

/// One channel as the model lists it, or `None` once it is gone.
fn channel_row(db: &Connection, id: ChannelId) -> Result<Option<ModelChannel>, String> {
    db.prepare_cached(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channels WHERE id = ?1"
    ))
    .and_then(|mut statement| {
        statement
            .query_row([id.to_string()], channel_columns)
            .optional()
    })
    .map_err(|error| error.to_string())?
    .map(ChannelColumns::channel)
    .transpose()
}

/// Reserves the next rank of `column` and returns it.
///
/// A rank is never reused, so deleting the newest channel does not hand its
/// number to the next one: two windows compare ranks to agree on order, and a
/// reused rank would make a new channel sort where the deleted one used to be.
/// The `channels.title_source` of the person's or the conversation's name.
/// An agent's name is kept in `agent_title` instead, so never stored here.
fn stored_title_source(source: ChannelTitleSource) -> i64 {
    match source {
        ChannelTitleSource::Prompt => 0,
        ChannelTitleSource::Provider => 1,
        ChannelTitleSource::Manual | ChannelTitleSource::Agent => 2,
    }
}

fn take_ordinal(transaction: &rusqlite::Transaction<'_>, column: &str) -> Result<i64, String> {
    let ordinal: i64 = transaction
        .query_row(
            &format!("SELECT {column} FROM metadata WHERE key = 0"),
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            &format!("UPDATE metadata SET {column} = {column} + 1 WHERE key = 0"),
            [],
        )
        .map_err(|error| error.to_string())?;
    Ok(ordinal)
}

/// The stored spelling of a repository key.
///
/// Every key that can reach the daemon over the wire is already UTF-8, because
/// serde cannot serialize a non-UTF-8 `PathBuf` at all. Storing text rather than
/// bytes therefore loses nothing and keeps the store readable with `sqlite3`,
/// which is worth a great deal when diagnosing what two windows disagree about.
fn repository_key(repository: &Path) -> Result<&str, String> {
    repository.to_str().ok_or_else(|| {
        format!(
            "repository path `{}` is not valid UTF-8",
            repository.display()
        )
    })
}

fn checkout_key(checkout: &Path) -> Result<&str, String> {
    checkout
        .to_str()
        .ok_or_else(|| format!("checkout path `{}` is not valid UTF-8", checkout.display()))
}

fn parse_channel_id(value: &str) -> Result<ChannelId, String> {
    value
        .parse::<ChannelId>()
        .map_err(|error| format!("stored channel id `{value}` is unreadable: {error}"))
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(DIRECTORY_MODE)
        .create(path)
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// The identity is minted by what makes the store rather than in `at`, because
/// only that can tell a store being created from one being reopened: the ignored
/// insert is what makes minting happen exactly once, and a reopened registry has
/// to keep the identity every window recorded against it.
fn mint_identity(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "INSERT OR IGNORE INTO metadata(
             key, identity, sequence, next_project_ordinal, next_channel_ordinal
         ) VALUES (0, ?1, 0, 1, 1)",
        [Uuid::new_v4().to_string()],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Makes an empty store what [`migrate_through`] makes of one, at once: with no
/// row to carry over, only the last layout counts and the rows that start it.
fn create(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    schema::lay_out(tx)?;
    mint_identity(tx)?;
    // SQLite draws `randomblob` from the operating system's entropy.
    tx.execute_batch(
        "INSERT INTO mailbox_key(key, secret) VALUES (0, randomblob(32));
         INSERT INTO view_revision_clock(id, last) VALUES (1, 0);",
    )
    .map_err(|error| error.to_string())
}

/// Runs the published migration bodies inside the caller's writer transaction.
/// The header is published only after every body and the final layout validate.
///
/// A new store skips all of this. A step that adds or changes a row every store
/// starts with needs the same in [`create`], which
/// `a_new_store_is_what_every_migration_makes_of_an_empty_one` checks.
fn migrate_through(
    tx: &rusqlite::Transaction<'_>,
    version: u32,
    target: u32,
) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS projects(
             repository TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             ordinal INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS navigation_orders(
             repository TEXT PRIMARY KEY REFERENCES projects(repository) ON DELETE CASCADE,
             items TEXT NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS channels(
             id TEXT PRIMARY KEY,
             repository TEXT NOT NULL REFERENCES projects(repository) ON DELETE CASCADE,
             title TEXT NOT NULL,
             ordinal INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS channels_by_repository ON channels(repository);
         CREATE TABLE IF NOT EXISTS closed_projects(
             repository TEXT PRIMARY KEY
         ) STRICT;
         CREATE TABLE IF NOT EXISTS metadata(
             key INTEGER PRIMARY KEY CHECK(key = 0),
             identity TEXT NOT NULL,
             sequence INTEGER NOT NULL,
             next_project_ordinal INTEGER NOT NULL,
             next_channel_ordinal INTEGER NOT NULL
         ) STRICT;",
    )
    .map_err(|error| error.to_string())?;
    let has_kind: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name = 'kind')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_kind {
        tx.execute_batch("ALTER TABLE projects ADD COLUMN kind TEXT NOT NULL DEFAULT 'git' CHECK(kind IN ('git', 'folder'));")
            .map_err(|error| error.to_string())?;
    }
    mint_identity(tx)?;
    if version < 1 && target >= 1 {
        execution::migrate(tx)?;
        schema::migration_checkpoint(1)?;
    }
    if version < 2 && target >= 2 {
        automations::migrate(tx)?;
        schema::migration_checkpoint(2)?;
    }
    if version < 3 && target >= 3 {
        tx.execute_batch("ALTER TABLE channels ADD COLUMN title_source INTEGER NOT NULL DEFAULT 2 CHECK(title_source BETWEEN 0 AND 2);")
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(3)?;
    }
    if version < 4 && target >= 4 {
        lineage::migrate(tx)?;
        schema::migration_checkpoint(4)?;
    }
    if version < 5 && target >= 5 {
        mailbox::migrate(tx)?;
        schema::migration_checkpoint(5)?;
    }
    if version < 6 && target >= 6 {
        terminal_owners::migrate(tx)?;
        schema::migration_checkpoint(6)?;
    }
    if version < 8 && target >= 8 {
        views::migrate(tx)?;
        schema::migration_checkpoint(8)?;
    }
    // Version nine changed the wire contract without changing the layout.
    if version < 9 && target >= 9 {
        schema::migration_checkpoint(9)?;
    }
    if version < 10 && target >= 10 {
        execution::migrate_names(tx)?;
        schema::migration_checkpoint(10)?;
    }
    if version < 11 && target >= 11 {
        automation_proposals::migrate(tx)?;
        schema::migration_checkpoint(11)?;
    }
    if version < 12 && target >= 12 {
        mailbox::migrate_attention(tx)?;
        schema::migration_checkpoint(12)?;
    }
    if version < 13 && target >= 13 {
        views::migrate_terminal_sources(tx)?;
        schema::migration_checkpoint(13)?;
    }
    if version < 14 && target >= 14 {
        native_actor::migrate(tx)?;
        schema::migration_checkpoint(14)?;
    }
    if version < 15 && target >= 15 {
        native_actor_retirement::migrate(tx)?;
        schema::migration_checkpoint(15)?;
    }
    if version < 16 && target >= 16 {
        automation_audit::migrate(tx)?;
        schema::migration_checkpoint(16)?;
    }
    if version < 17 && target >= 17 {
        tx.execute_batch(retired_channel_work::TABLES)
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(17)?;
    }
    if version < 18 && target >= 18 {
        tx.execute_batch(retired_channel_work::PLACEMENT)
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(18)?;
    }
    if version < 19 && target >= 19 {
        automation_notifications::migrate(tx)?;
        schema::migration_checkpoint(19)?;
    }
    if version < 20 && target >= 20 {
        terminal_retention::migrate(tx)?;
        schema::migration_checkpoint(20)?;
    }
    if version < 21 && target >= 21 {
        automation_attention::migrate(tx)?;
        schema::migration_checkpoint(21)?;
    }
    if version < 22 && target >= 22 {
        automations::migrate_history(tx)?;
        schema::migration_checkpoint(22)?;
    }
    if version < 23 && target >= 23 {
        views::store::migrate(tx)?;
        schema::migration_checkpoint(23)?;
    }
    if version < 24 && target >= 24 {
        console_relaunch::migrate(tx)?;
        schema::migration_checkpoint(24)?;
    }
    if version < 25 && target >= 25 {
        lineage::migrate_channels(tx)?;
        schema::migration_checkpoint(25)?;
    }
    if version < 26 && target >= 26 {
        views::bindings::migrate(tx)?;
        schema::migration_checkpoint(26)?;
    }
    if version < 27 && target >= 27 {
        retired_channel_work::remove(tx)?;
        schema::migration_checkpoint(27)?;
    }
    if version < 28 && target >= 28 {
        pane_chat_starts::migrate(tx)?;
        schema::migration_checkpoint(28)?;
    }
    if version < 29 && target >= 29 {
        tx.execute_batch("CREATE TABLE deleted_channels(id TEXT PRIMARY KEY) STRICT;")
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(29)?;
    }
    // Every channel before this works in its project's main checkout, which
    // is what an absent checkout means.
    if version < 30 && target >= 30 {
        tx.execute_batch("ALTER TABLE channels ADD COLUMN checkout TEXT;")
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(30)?;
    }
    if version < 31 && target >= 31 {
        execution::migrate_courier_runs(tx)?;
        schema::migration_checkpoint(31)?;
    }
    if version < 32 && target >= 32 {
        automation_notifications::migrate_attention_resolution(tx)?;
        schema::migration_checkpoint(32)?;
    }
    if version < 33 && target >= 33 {
        lineage::migrate_predecessors(tx)?;
        schema::migration_checkpoint(33)?;
    }
    if version < 34 && target >= 34 {
        project_order::migrate(tx)?;
        schema::migration_checkpoint(34)?;
    }
    if version < 35 && target >= 35 {
        views::migrate_chat_pane_successions(tx)?;
        schema::migration_checkpoint(35)?;
    }
    if version < 36 && target >= 36 {
        tx.execute_batch(views::store::RETIRED_PANES_BY_ID)
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(36)?;
    }
    if version < 37 && target >= 37 {
        execution::migrate_agent_continuations(tx)?;
        schema::migration_checkpoint(37)?;
    }
    if version < 38 && target >= 38 {
        execution::migrate_console_provider_aliases(tx)?;
        schema::migration_checkpoint(38)?;
    }
    if version < 39 && target >= 39 {
        browser_owners::migrate(tx)?;
        schema::migration_checkpoint(39)?;
    }
    if version < 40 && target >= 40 {
        execution::migrate_update_suspensions(tx)?;
        schema::migration_checkpoint(40)?;
    }
    if version < 41 && target >= 41 {
        execution::migrate_update_resumptions(tx)?;
        schema::migration_checkpoint(41)?;
    }
    if version < 42 && target >= 42 {
        pane_chat_starts::migrate_local_drafts(tx)?;
        schema::migration_checkpoint(42)?;
    }
    if version < 43 && target >= 43 {
        tx.execute_batch("ALTER TABLE messages ADD COLUMN delivery_claim BLOB;")
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(43)?;
    }
    if version < 44 && target >= 44 {
        command_schema::migrate(tx)?;
        schema::migration_checkpoint(44)?;
    }
    if version < 45 && target >= 45 {
        tx.execute_batch("ALTER TABLE messages ADD COLUMN exact_recipient TEXT;")
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(45)?;
    }
    if version < 46 && target >= 46 {
        commands::migrate(tx)?;
        command_runs::migrate(tx)?;
        schema::migration_checkpoint(46)?;
    }
    if version < 47 && target >= 47 {
        pane_chat_starts::migrate_prepared_resumes(tx)?;
        schema::migration_checkpoint(47)?;
    }
    if version < 48 && target >= 48 {
        pane_chat_starts::migrate_allocation_index(tx)?;
        schema::migration_checkpoint(48)?;
    }
    if version < 49 && target >= 49 {
        tx.execute_batch(
            "CREATE TABLE project_close_sequences(
                 repository TEXT PRIMARY KEY REFERENCES closed_projects(repository) ON DELETE CASCADE,
                 close_sequence INTEGER NOT NULL
             ) STRICT;
             INSERT INTO project_close_sequences
                 SELECT repository,sequence FROM closed_projects JOIN metadata ON metadata.key=0;",
        )
        .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(49)?;
    }
    // Index the actor census by allocation and boot, and pane changes by
    // scope, so neither lookup reads the whole table.
    if version < 50 && target >= 50 {
        native_actor_retirement::migrate_census_columns(tx)?;
        tx.execute_batch(views::store::OPERATIONS_BY_SCOPE)
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(50)?;
    }
    // Mark the channels the Permission reviewer's sessions run in as
    // internal, which windows leave out of their lists.
    if version < INTERNAL_CHANNELS_SCHEMA && target >= INTERNAL_CHANNELS_SCHEMA {
        automation_prompts::migrate_internal_channels(tx)?;
        schema::migration_checkpoint(INTERNAL_CHANNELS_SCHEMA)?;
    }
    // Remember which allocations Start a new conversation replaced in an
    // unpublished pane, so they resume only from History.
    if version < 52 && target >= 52 {
        pane_chat_starts::migrate_local_replacements(tx)?;
        schema::migration_checkpoint(52)?;
    }
    if version < SCOPE_RETIREMENTS_SCHEMA && target >= SCOPE_RETIREMENTS_SCHEMA {
        views::store::migrate_scope_retirements(tx)?;
        schema::migration_checkpoint(SCOPE_RETIREMENTS_SCHEMA)?;
    }
    if version < 54 && target >= 54 {
        views::store::migrate_operation_tombstones(tx)?;
        schema::migration_checkpoint(54)?;
    }
    if version < AUTOMATION_PANES_SCHEMA && target >= AUTOMATION_PANES_SCHEMA {
        tx.execute_batch(
            "ALTER TABLE automation_firings ADD COLUMN auto_open INTEGER
                 CHECK(auto_open IN (0,1));
             CREATE TABLE automation_auto_panes (
                 agent TEXT PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
                 hidden INTEGER NOT NULL CHECK(hidden IN (0,1))
             ) STRICT;",
        )
        .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(AUTOMATION_PANES_SCHEMA)?;
    }
    if version < WORKSPACE_AGENT_VISIBILITY_SCHEMA && target >= WORKSPACE_AGENT_VISIBILITY_SCHEMA {
        execution::migrate_workspace_agent_visibility(tx)?;
        automations::migrate_detachment(tx)?;
        schema::migration_checkpoint(WORKSPACE_AGENT_VISIBILITY_SCHEMA)?;
    }
    if version < LIVE_AGENTS_SCHEMA && target >= LIVE_AGENTS_SCHEMA {
        execution::migrate_live_agents(tx)?;
        browser_owners::migrate_live_agents(tx)?;
        schema::migration_checkpoint(LIVE_AGENTS_SCHEMA)?;
    }
    if version < DEVICE_RELAY_SCHEMA && target >= DEVICE_RELAY_SCHEMA {
        device_relay::migrate(tx)?;
        schema::migration_checkpoint(DEVICE_RELAY_SCHEMA)?;
    }
    if version < AGENT_NAMES_SCHEMA && target >= AGENT_NAMES_SCHEMA {
        tx.execute_batch(
            "ALTER TABLE panes ADD COLUMN agent_title TEXT;
             ALTER TABLE channels ADD COLUMN agent_title TEXT;",
        )
        .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(AGENT_NAMES_SCHEMA)?;
    }
    if version < AUTOMATION_TRIGGERS_SCHEMA && target >= AUTOMATION_TRIGGERS_SCHEMA {
        automations::migrate_when(tx)?;
        automation_prompts::migrate(tx)?;
        schema::migration_checkpoint(AUTOMATION_TRIGGERS_SCHEMA)?;
    }
    if version < UNNAMED_MAIN_CHANNELS_SCHEMA && target >= UNNAMED_MAIN_CHANNELS_SCHEMA {
        main_channel_names::migrate(tx)?;
        schema::migration_checkpoint(UNNAMED_MAIN_CHANNELS_SCHEMA)?;
    }
    if version < DEVICE_PEER_LINEAGE_SEEN_SCHEMA && target >= DEVICE_PEER_LINEAGE_SEEN_SCHEMA {
        device_relay::migrate_seen(tx)?;
        schema::migration_checkpoint(DEVICE_PEER_LINEAGE_SEEN_SCHEMA)?;
    }
    if version < AUTOMATION_MERGES_SCHEMA && target >= AUTOMATION_MERGES_SCHEMA {
        automation_merges::migrate(tx)?;
        schema::migration_checkpoint(AUTOMATION_MERGES_SCHEMA)?;
    }
    if version < CHANNEL_CREATOR_SCHEMA && target >= CHANNEL_CREATOR_SCHEMA {
        tx.execute_batch("ALTER TABLE channels ADD COLUMN creator_lineage TEXT;")
            .map_err(|error| error.to_string())?;
        schema::migration_checkpoint(CHANNEL_CREATOR_SCHEMA)?;
    }
    if version < AUTOMATION_STEWARD_SCHEMA && target >= AUTOMATION_STEWARD_SCHEMA {
        retired_automation_steward::migrate(tx)?;
        schema::migration_checkpoint(AUTOMATION_STEWARD_SCHEMA)?;
    }
    if version < 66 && target >= 66 {
        execution::limits::migrate(tx)?;
        schema::migration_checkpoint(66)?;
    }
    if version < STEWARD_QUEUE_RETIRED_SCHEMA && target >= STEWARD_QUEUE_RETIRED_SCHEMA {
        retired_automation_steward::remove(tx)?;
        schema::migration_checkpoint(STEWARD_QUEUE_RETIRED_SCHEMA)?;
    }
    if version < 68 && target >= 68 {
        limit_waits::migrate(tx)?;
        execution::saved_conversation::restore(tx)?;
        schema::migration_checkpoint(68)?;
    }
    if version < 69 && target >= 69 {
        execution::limits::migrate_cuts(tx)?;
        schema::migration_checkpoint(69)?;
    }
    if version < 70 && target >= 70 {
        automation_sign_ins::migrate(tx)?;
        schema::migration_checkpoint(70)?;
    }
    if version < STEWARD_QUEUE_SCHEMA && target >= STEWARD_QUEUE_SCHEMA {
        steward_queue::migrate(tx)?;
        schema::migration_checkpoint(STEWARD_QUEUE_SCHEMA)?;
    }
    if version < AGENT_SANDBOX_SCHEMA && target >= AGENT_SANDBOX_SCHEMA {
        execution::sandbox::migrate(tx)?;
        schema::migration_checkpoint(AGENT_SANDBOX_SCHEMA)?;
    }
    // Changes nothing the store has. An earlier release refuses one with any
    // table it doesn't know.
    if version < ADDITIONS_SCHEMA && target >= ADDITIONS_SCHEMA {
        schema::migration_checkpoint(ADDITIONS_SCHEMA)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_setting_is_restored_after_a_panicking_operation() {
        let mut db = Connection::open_in_memory().unwrap();
        db.busy_timeout(BUSY_TIMEOUT).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let overridden = PragmaOverride::set(&mut db, "busy_timeout", 0).unwrap();
            let timeout: i64 = overridden
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            assert_eq!(timeout, 0);
            panic!("the operation failed");
        }));
        assert!(outcome.is_err());
        let timeout: u128 = db
            .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(timeout, BUSY_TIMEOUT.as_millis());
    }

    /// One writer locks the host inside its write transaction while another
    /// writes while holding the host. Without a common turn taken first, each
    /// waits on the lock the other holds until SQLite's busy timeout fails the
    /// second write.
    #[test]
    fn writers_on_either_side_of_the_host_mutex_take_turns() {
        let (mut registry, _directory) = registry();
        registry.apply(&open("/lock-order")).unwrap();
        let execution = std::sync::Mutex::new(registry.execution_connection().unwrap());
        let turn = registry.write_turn();
        let host = crate::host::lock::HostMutex::new(());
        let (began, beginning) = std::sync::mpsc::channel();
        let (locked, locking) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            let host = &host;
            scope.spawn(move || {
                let edit = create(ChannelId::new(), "/lock-order", "inside");
                registry
                    .apply_delta_guarded(&edit, None, None, |_, _| {
                        began.send(()).unwrap();
                        // Lock the host once the other writer waits for the
                        // turn, or, were there no turn, holds the host.
                        while turn.waiting() == 0 && locking.try_recv().is_err() {
                            std::thread::yield_now();
                        }
                        Ok(host.lock().unwrap())
                    })
                    .unwrap();
            });
            beginning.recv().unwrap();
            let mut writes = Registry::lock_for_host_writes(&execution);
            let _held = host.lock().unwrap();
            let _ = locked.send(());
            let edit = create(ChannelId::new(), "/lock-order", "under");
            assert!(writes.apply(&edit).unwrap().changed);
        });
        assert!(started.elapsed() < BUSY_TIMEOUT);
    }

    /// Functional coverage for the two independently retained production WAL
    /// connections. This is not a reproduction of SQLite's rare reset race.
    /// Use published model rows so strict schema admission stays in force.
    #[test]
    fn model_and_execution_connections_preserve_commits_during_checkpoints() {
        fn write(
            mut registry: Registry,
            lane: i64,
            start: std::sync::Arc<std::sync::Barrier>,
        ) -> (Registry, Vec<(ChannelId, String)>) {
            let mut committed = Vec::new();
            start.wait();
            for turn in 0..32_i64 {
                let channel = ChannelId::new();
                let payload = format!("lane={lane} turn={turn} {}", "x".repeat(8192));
                let applied = registry
                    .apply(&create(channel, "/sqlite-contract", &payload))
                    .unwrap();
                assert!(applied.changed);
                committed.push((channel, payload));
                let (busy, _, _): (i64, i64, i64) = registry
                    .db
                    .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .unwrap();
                assert!(matches!(busy, 0 | 1));
            }
            (registry, committed)
        }
        fn payloads(registry: &Registry) -> std::collections::BTreeMap<String, String> {
            registry
                .model()
                .unwrap()
                .channels
                .into_iter()
                .map(|channel| (channel.id.to_string(), channel.title))
                .collect()
        }
        let (mut registry, directory) = registry();
        let path = registry.path.clone();
        registry.apply(&open("/sqlite-contract")).unwrap();
        let execution = registry.execution_connection().unwrap();
        for connection in [&registry.db, &execution.db] {
            connection
                .pragma_update(None, "wal_autocheckpoint", 1)
                .unwrap();
            let journal: String = connection
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(journal, "wal");
        }
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let other_start = start.clone();
        let writer = std::thread::spawn(move || write(execution, 1, other_start));
        let (mut registry, mut committed) = write(registry, 0, start);
        let (execution, other_committed) = writer.join().unwrap();
        committed.extend(other_committed);
        let mut expected: std::collections::BTreeMap<_, _> = committed
            .into_iter()
            .map(|(channel, payload)| (channel.to_string(), payload))
            .collect();
        assert_eq!(expected.len(), 64);
        assert_eq!(payloads(&registry), expected);
        assert_eq!(payloads(&execution), expected);
        let channel = ChannelId::new();
        registry
            .apply(&create(channel, "/sqlite-contract", "retained"))
            .unwrap();
        expected.insert(channel.to_string(), "retained".into());
        assert_eq!(payloads(&execution), expected);
        let integrity: String = execution
            .db
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        drop(execution);
        drop(registry);
        let reopened = Registry::at(&path).unwrap();
        assert_eq!(payloads(&reopened), expected);
        let version: u32 = reopened
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        println!(
            "SQLITE_REGISTRY_WAL_CONNECTIONS_VERIFIED schema={version} rows={} {}",
            expected.len(),
            directory.path().display()
        );
    }

    /// #4450: the order of projects is the registry's, so every window on it,
    /// a device window among them, lists the projects alike.
    #[test]
    fn project_order_is_shared_survives_restart_and_forgets_closed_projects() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("project-order.sqlite3");
        let mut registry = Registry::at(&database).unwrap();
        for repository in ["/a", "/b", "/c"] {
            registry.apply(&open(repository)).unwrap();
        }
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let shown = paths(&["/a", "/b", "/c"]);
        let to_end = ModelEdit::ReorderProjects {
            source: "/c".into(),
            before: None,
            fallback: shown.clone(),
        };
        assert!(!registry.apply(&to_end).unwrap().changed);
        assert!(registry.model().unwrap().project_order.is_empty());
        // A stale window names a project closed meanwhile; it is left out.
        let edit = ModelEdit::ReorderProjects {
            source: "/c".into(),
            before: Some("/a".into()),
            fallback: paths(&["/a", "/gone", "/b", "/c"]),
        };
        let applied = registry.apply(&edit).unwrap();
        assert!(applied.changed);
        assert_eq!(applied.model.project_order, paths(&["/c", "/a", "/b"]));
        assert!(!registry.apply(&edit).unwrap().changed, "idempotent");
        let mut effects = Default::default();
        public_effects(&registry.db, &edit, &mut effects).unwrap();
        assert_eq!(effects.project_order, Some(paths(&["/c", "/a", "/b"])));
        // A seed never replaces an arrangement.
        let seed = ModelEdit::SeedProjectOrder {
            order: paths(&["/b", "/a"]),
        };
        assert!(!registry.apply(&seed).unwrap().changed);
        drop(registry);
        let mut registry = Registry::at(&database).unwrap();
        assert_eq!(
            registry.model().unwrap().project_order,
            paths(&["/c", "/a", "/b"])
        );
        assert!(
            !registry
                .apply(&ModelEdit::ReorderProjects {
                    source: "/gone".into(),
                    before: None,
                    fallback: Vec::new(),
                })
                .unwrap()
                .changed
        );
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/a".into(),
            })
            .unwrap();
        assert_eq!(
            registry.model().unwrap().project_order,
            paths(&["/c", "/b"])
        );
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/c".into(),
            })
            .unwrap();
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/b".into(),
            })
            .unwrap();
        assert!(registry.model().unwrap().project_order.is_empty());
        // With nothing arranged, a window's earlier order is taken, less what
        // is not open.
        for repository in ["/a", "/b"] {
            registry
                .apply(&ModelEdit::ReopenProject {
                    repository: repository.into(),
                    name: repository.into(),
                    kind: Default::default(),
                })
                .unwrap();
        }
        let seed = ModelEdit::SeedProjectOrder {
            order: paths(&["/b", "/gone", "/b", "/a"]),
        };
        assert!(registry.apply(&seed).unwrap().changed);
        assert_eq!(
            registry.model().unwrap().project_order,
            paths(&["/b", "/a"])
        );
        assert!(
            registry
                .apply(&ModelEdit::SeedProjectOrder {
                    order: vec![
                        PathBuf::from("/a");
                        crate::workspace_model::MAX_ORDERED_PROJECTS + 1
                    ],
                })
                .is_err()
        );
    }

    #[test]
    fn navigation_rejects_cross_project_channels_and_relative_paths_without_writing() {
        use crate::workspace_model::NavigationItem;
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("navigation.sqlite3")).unwrap();
        registry.apply(&open("/repo")).unwrap();
        registry.apply(&open("/other")).unwrap();
        let channel = ChannelId::new();
        registry
            .apply(&create(channel, "/other", "Other channel"))
            .unwrap();
        let sequence = registry.model().unwrap().sequence;
        for source in [
            NavigationItem::Channel(channel),
            NavigationItem::Worktree("relative".into()),
        ] {
            let edit = ModelEdit::ReorderNavigation {
                repository: "/repo".into(),
                source: source.clone(),
                before: None,
                fallback: vec![source],
            };
            assert!(registry.apply(&edit).is_err());
            let restored = registry.model().unwrap();
            assert_eq!(restored.sequence, sequence);
            assert!(restored.navigation_orders.is_empty());
        }
    }

    #[test]
    fn navigation_reorder_is_shared_idempotent_and_survives_restart() {
        use crate::workspace_model::NavigationItem;
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("navigation.sqlite3");
        let mut registry = Registry::at(&database).unwrap();
        registry.apply(&open("/repo")).unwrap();
        let channel = ChannelId::new();
        registry
            .apply(&create(channel, "/repo", "Channel"))
            .unwrap();
        let first = NavigationItem::Worktree("/repo".into());
        let second = NavigationItem::Worktree("/repo/.worktrees/feature".into());
        let chat = NavigationItem::Channel(channel);
        let no_move = ModelEdit::ReorderNavigation {
            repository: "/repo".into(),
            source: second.clone(),
            before: None,
            fallback: vec![chat.clone(), first.clone(), second.clone()],
        };
        assert!(!registry.apply(&no_move).unwrap().changed);
        assert!(registry.model().unwrap().navigation_orders.is_empty());
        let edit = ModelEdit::ReorderNavigation {
            repository: "/repo".into(),
            source: second.clone(),
            before: Some(chat.clone()),
            fallback: vec![chat.clone(), first.clone(), second.clone()],
        };
        let applied = registry.apply(&edit).unwrap();
        assert!(applied.changed);
        assert_eq!(
            applied.model.navigation_orders[0].items,
            vec![second.clone(), chat.clone(), first.clone()]
        );
        assert!(!registry.apply(&edit).unwrap().changed);
        drop(registry);
        let mut registry = Registry::at(&database).unwrap();
        assert_eq!(
            registry.model().unwrap().navigation_orders,
            applied.model.navigation_orders
        );
        // A stale window moves one sibling without replacing another window's order.
        let next = ModelEdit::ReorderNavigation {
            repository: "/repo".into(),
            source: first.clone(),
            before: Some(second.clone()),
            fallback: vec![chat.clone(), first.clone(), second.clone()],
        };
        assert_eq!(
            registry.apply(&next).unwrap().model.navigation_orders[0].items,
            vec![first, second, chat]
        );
        let reset = ModelEdit::ResetNavigation {
            repository: "/repo".into(),
        };
        assert!(registry.apply(&reset).unwrap().changed);
        assert!(!registry.apply(&reset).unwrap().changed);
        drop(registry);
        let mut registry = Registry::at(&database).unwrap();
        assert!(registry.model().unwrap().navigation_orders.is_empty());
        assert!(registry.apply(&edit).unwrap().changed);
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/repo".into(),
            })
            .unwrap();
        assert!(registry.model().unwrap().navigation_orders.is_empty());
    }

    #[test]
    fn a_noop_drag_keeps_new_channels_above_saved_order_in_peers_and_restart() {
        use crate::workspace_model::NavigationItem;
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("navigation.sqlite3");
        let mut registry = Registry::at(&database).unwrap();
        registry.apply(&open("/repo")).unwrap();
        let old = ChannelId::new();
        registry
            .apply(&create(old, "/repo", "Saved conversation"))
            .unwrap();
        let worktree = NavigationItem::Worktree("/repo".into());
        let old = NavigationItem::Channel(old);
        let manual = ModelEdit::ReorderNavigation {
            repository: "/repo".into(),
            source: worktree.clone(),
            before: Some(old.clone()),
            fallback: vec![old.clone(), worktree.clone()],
        };
        let saved = registry.apply(&manual).unwrap().model;
        assert_eq!(
            saved.navigation_orders[0].items,
            vec![worktree.clone(), old.clone()]
        );
        let newest = ChannelId::new();
        let create = create(newest, "/repo", "New conversation");
        let created = registry.apply(&create).unwrap().model;
        let newest = NavigationItem::Channel(newest);
        let added_worktree = NavigationItem::Worktree("/repo/.worktrees/new".into());
        // This is precisely the visible list after creation. Dropping W before
        // its existing next sibling O is visually unchanged, including N above.
        let visible = vec![
            newest.clone(),
            worktree.clone(),
            old.clone(),
            added_worktree.clone(),
        ];
        let drag = ModelEdit::ReorderNavigation {
            repository: "/repo".into(),
            source: worktree.clone(),
            before: Some(old.clone()),
            fallback: visible.clone(),
        };
        let applied = registry.apply(&drag).unwrap();
        assert_eq!(applied.model.navigation_orders[0].items, visible);
        assert_eq!(
            applied.model.channels, created.channels,
            "drag changes no channel identity, title or rank"
        );
        let repeated = registry.apply(&drag).unwrap();
        assert!(!repeated.changed);
        assert_eq!(repeated.model.sequence, applied.model.sequence);
        let peer = Registry::at(&database).unwrap();
        assert_eq!(
            peer.model().unwrap().navigation_orders,
            applied.model.navigation_orders
        );
        drop(registry);
        let mut registry = Registry::at(&database).unwrap();
        assert_eq!(
            registry.model().unwrap().navigation_orders,
            applied.model.navigation_orders
        );
        // An intentional later move of N is still authoritative.
        let move_newest = ModelEdit::ReorderNavigation {
            repository: "/repo".into(),
            source: newest.clone(),
            before: None,
            fallback: visible,
        };
        let moved = registry.apply(&move_newest).unwrap();
        assert!(moved.changed);
        assert_eq!(
            moved.model.navigation_orders[0].items,
            vec![worktree, old, added_worktree, newest]
        );
        assert_eq!(
            peer.model().unwrap().navigation_orders,
            moved.model.navigation_orders
        );
    }

    /// A title an earlier version cut from a prompt, ellipsis and all, is
    /// read as it would be cut now; a name someone gave keeps its own.
    #[test]
    fn a_prompt_title_saved_with_its_cut_mark_reads_without_it() {
        let (mut registry, _) = registry();
        registry.apply(&open("/project")).unwrap();
        for (title, title_source) in [
            ("Work out why the first paint…", ChannelTitleSource::Prompt),
            ("To be continued…", ChannelTitleSource::Manual),
        ] {
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: ChannelId::new(),
                    repository: "/project".into(),
                    title: title.into(),
                    title_source,
                    checkout: None,
                })
                .unwrap();
        }
        let mut titles: Vec<_> = registry
            .model()
            .unwrap()
            .channels
            .into_iter()
            .map(|channel| channel.title)
            .collect();
        titles.sort();
        assert_eq!(titles, ["To be continued…", "Work out why the first paint"]);
    }

    #[test]
    fn inferred_names_upgrade_once_and_manual_renames_win_even_when_text_matches() {
        let (mut registry, _) = registry();
        registry.apply(&open("/project")).unwrap();
        let id = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: "/project".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let suggest = |title: &str, source| ModelEdit::SuggestChannelTitle {
            id,
            title: title.into(),
            source,
        };
        assert!(
            registry
                .apply(&suggest("Fix navigation", ChannelTitleSource::Prompt))
                .unwrap()
                .changed
        );
        assert!(
            registry
                .apply(&suggest(
                    "Repair channel navigation",
                    ChannelTitleSource::Provider
                ))
                .unwrap()
                .changed
        );
        assert!(
            !registry
                .apply(&suggest("Later prompt", ChannelTitleSource::Prompt))
                .unwrap()
                .changed
        );
        assert!(
            registry
                .apply(&ModelEdit::RetitleChannel {
                    id,
                    title: "Repair channel navigation".into()
                })
                .unwrap()
                .changed
        );
        assert!(
            !registry
                .apply(&suggest(
                    "Stale provider title",
                    ChannelTitleSource::Provider
                ))
                .unwrap()
                .changed
        );
        let channel = registry.model().unwrap().channels.remove(0);
        assert_eq!(channel.title, "Repair channel navigation");
        assert_eq!(channel.title_source, ChannelTitleSource::Manual);
        registry.apply(&ModelEdit::DeleteChannel { id }).unwrap();
        assert!(
            !registry
                .apply(&suggest("Do not resurrect", ChannelTitleSource::Provider))
                .unwrap()
                .changed
        );
    }

    #[test]
    fn conversation_title_refresh_is_bound_to_current_primary_view_and_manual_names() {
        use crate::model::{CardId, CardKind, TerminalId};
        use crate::workspace_model::views::{Change, Pane, Scope};
        let (mut registry, directory) = registry();
        registry.apply(&open("/project")).unwrap();
        let id = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: "/project".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let chat = || Pane {
            id: CardId::new(),
            title: "Chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: Some("/project".into()),
            kind: CardKind::Chat(crate::chat::Session {
                id: TerminalId::new(),
                native_continuity: Default::default(),
                owned_codex_listener: None,
                proof: None,
                terminal: None,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    session_id: None,
                    recipe: crate::model::LaunchRecipe {
                        program: "claude".into(),
                        arguments: Vec::new(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                        working_directory: "/project".into(),
                    },
                    draft_model: None,
                },
            }),
        };
        let a = chat();
        let b = chat();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(id),
                panes: vec![a.clone(), b.clone()],
                closed: Vec::new(),
            })
            .unwrap();
        let revision = registry.model().unwrap().views[0].revision;
        let suggest = |card, expected_revision, title: &str| ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title: title.into(),
            source: ChannelTitleSource::Provider,
        };
        assert!(
            registry
                .apply(&suggest(a.id, revision, "Bundle encryption"))
                .unwrap()
                .changed
        );
        assert!(
            registry
                .apply(&suggest(a.id, revision, "Encryption and performance audit"))
                .unwrap()
                .changed
        );
        let before = registry.model().unwrap().sequence;
        assert!(
            !registry
                .apply(&suggest(a.id, revision, "Encryption and performance audit"))
                .unwrap()
                .changed
        );
        assert_eq!(registry.model().unwrap().sequence, before);
        let fallback = |title: &str| ModelEdit::SuggestConversationTitle {
            id,
            card: a.id,
            expected_revision: revision,
            title: title.into(),
            source: ChannelTitleSource::Prompt,
        };
        assert!(
            !registry
                .apply(&fallback("Unproven fallback"))
                .unwrap()
                .changed
        );
        assert!(registry.apply(&fallback("")).is_err());
        let removed = registry
            .apply_title_delta::<_, String>(&fallback(""), false, |_| Ok(((), true)))
            .unwrap();
        assert!(removed.changed);
        let channel = &removed.receipt.effects.channels[0];
        assert!(channel.title.is_empty());
        assert_eq!(channel.title_source, ChannelTitleSource::Prompt);
        assert!(
            registry
                .apply(&suggest(b.id, revision, "Sibling must not rename"))
                .is_err()
        );
        registry
            .apply(&ModelEdit::ChangeView {
                scope: Scope::Channel(id),
                expected_revision: revision,
                operation: Uuid::new_v4(),
                change: Change::Move {
                    id: b.id,
                    before: Some(a.id),
                },
            })
            .unwrap();
        let current = registry.model().unwrap().views[0].revision;
        assert!(
            registry
                .apply(&suggest(a.id, revision, "Delayed old primary"))
                .is_err()
        );
        assert!(
            registry
                .apply(&suggest(b.id, revision, "Old view revision"))
                .is_err()
        );
        assert_eq!(registry.model().unwrap().channels[0].title, "");
        assert!(
            registry
                .apply(&ModelEdit::SuggestConversationTitle {
                    id,
                    card: b.id,
                    expected_revision: current,
                    title: "Review another task".into(),
                    source: ChannelTitleSource::Prompt
                })
                .unwrap()
                .changed
        );
        assert!(
            registry
                .apply(&suggest(b.id, current, "New primary conversation"))
                .unwrap()
                .changed
        );
        registry
            .apply(&ModelEdit::RetitleChannel {
                id,
                title: "My encrypted bundle project".into(),
            })
            .unwrap();
        assert!(
            !registry
                .apply(&suggest(b.id, current, "Late provider name"))
                .unwrap()
                .changed
        );
        registry
            .apply(&ModelEdit::ChangeView {
                scope: Scope::Channel(id),
                expected_revision: current,
                operation: Uuid::new_v4(),
                change: Change::Move {
                    id: a.id,
                    before: Some(b.id),
                },
            })
            .unwrap();
        assert_eq!(
            registry.model().unwrap().channels[0].title,
            "My encrypted bundle project"
        );

        drop(registry);
        let restored = Registry::at(&directory.path().join("model.sqlite3"))
            .unwrap()
            .model()
            .unwrap();
        assert_eq!(restored.channels[0].title, "My encrypted bundle project");
        assert_eq!(
            restored.channels[0].title_source,
            ChannelTitleSource::Manual
        );
    }

    #[test]
    fn legacy_channel_names_migrate_as_authoritative() {
        let (mut registry, _directory) = registry();
        registry.apply(&open("/project")).unwrap();
        let id = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: "/project".into(),
                title: "My channel".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let path = automation_proposals::published_fixture_from_rows(&registry, 2);
        let mut restored = Registry::at(&path).unwrap();
        assert!(
            !restored
                .apply(&ModelEdit::SuggestChannelTitle {
                    id,
                    title: "Provider title".into(),
                    source: ChannelTitleSource::Provider
                })
                .unwrap()
                .changed
        );
        assert_eq!(restored.model().unwrap().channels[0].title, "My channel");
        assert_eq!(
            restored.model().unwrap().channels[0].title_source,
            ChannelTitleSource::Manual
        );
    }

    /// Schema 30 adds the channel's checkout. Channels a schema 29 store holds
    /// work in their project's main checkout, and a checkout recorded from
    /// then on survives reopening the store, in the model and in the effects
    /// a watcher is sent.
    #[test]
    fn schema_thirty_keeps_existing_channels_in_the_main_checkout_and_persists_checkouts() {
        let (mut registry, directory) = registry();
        registry.apply(&open("/project/.git")).unwrap();
        let existing = ChannelId::new();
        registry
            .apply(&create(existing, "/project/.git", "Existing"))
            .unwrap();
        drop(registry);
        let path = directory.path().join("model.sqlite3");
        assert_eq!(schema::downgrade(&path, 29).unwrap(), Some(SCHEMA_VERSION));
        let mut upgraded = Registry::at(&path).unwrap();
        assert_eq!(schema::stored_version(&path).unwrap(), Some(SCHEMA_VERSION));
        assert_eq!(upgraded.model().unwrap().channels[0].checkout, None);
        let linked = ChannelId::new();
        let checkout = PathBuf::from("/project/worktrees/feature");
        let applied = upgraded
            .apply_delta(&ModelEdit::CreateChannel {
                id: linked,
                repository: "/project/.git".into(),
                title: "Feature".into(),
                title_source: Default::default(),
                checkout: Some(checkout.clone()),
            })
            .unwrap();
        assert_eq!(
            applied.receipt.effects.channels[0].checkout.as_ref(),
            Some(&checkout)
        );
        drop(upgraded);
        let reopened = Registry::at(&path).unwrap().model().unwrap();
        assert_eq!(reopened.channel(existing).unwrap().checkout, None);
        assert_eq!(reopened.channel(linked).unwrap().checkout, Some(checkout));
    }

    fn registry() -> (Registry, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        (registry, directory)
    }

    fn open(repository: &str) -> ModelEdit {
        ModelEdit::OpenProject {
            kind: Default::default(),
            repository: PathBuf::from(repository),
            name: repository.rsplit('/').next().unwrap().to_owned(),
        }
    }

    fn create(id: ChannelId, repository: &str, title: &str) -> ModelEdit {
        ModelEdit::CreateChannel {
            id,
            repository: PathBuf::from(repository),
            title: title.to_owned(),
            title_source: Default::default(),
            checkout: None,
        }
    }

    /// Every real edit advances the sequence a watcher orders edges by, and
    /// creating a channel that already exists is not a real edit: the CLI, the
    /// window that made it and a reconnecting window all send the same create.
    #[test]
    fn project_kind_survives_registry_reopen_and_upserts_until_explicit_removal() {
        let (mut registry, directory) = registry();
        let path = directory.path().join("model.sqlite3");
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/folder".into(),
                name: "Folder".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.model().unwrap().projects[0].kind,
            ProjectKind::Folder
        );
        let repeat = ModelEdit::ReopenProject {
            repository: "/folder".into(),
            name: "Renamed".into(),
            kind: ProjectKind::Git,
        };
        let applied = registry.apply(&repeat).unwrap();
        assert_eq!(applied.model.projects[0].kind, ProjectKind::Git);
        let stale = ModelEdit::ReopenProject {
            repository: "/folder".into(),
            name: "Renamed".into(),
            kind: ProjectKind::Folder,
        };
        let applied = registry.apply(&stale).unwrap();
        assert!(!applied.changed);
        assert_eq!(applied.model.projects[0].kind, ProjectKind::Git);
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/folder".into(),
            })
            .unwrap();
        let reopened = registry.apply(&stale).unwrap();
        assert_eq!(reopened.model.projects[0].kind, ProjectKind::Folder);
    }

    #[test]
    fn a_folder_that_becomes_a_git_project_keeps_all_that_is_in_it() {
        use crate::workspace_model::{NavigationItem, views::Scope};

        let (mut registry, _directory) = registry();
        let folder = PathBuf::from("/work/notes");
        let opened = |kind| ModelEdit::OpenProject {
            repository: folder.clone(),
            name: "Notes".into(),
            kind,
        };
        registry.apply(&open("/work/before/.git")).unwrap();
        registry.apply(&opened(ProjectKind::Folder)).unwrap();
        registry.apply(&open("/work/after/.git")).unwrap();
        let channels = [ChannelId::new(), ChannelId::new()];
        for channel in channels {
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: folder.clone(),
                    title: "Draft".into(),
                    title_source: Default::default(),
                    checkout: None,
                })
                .unwrap();
        }
        // Panes no longer open in a project's own view, but one saved there by
        // an earlier version is still in it.
        for scope in [
            Scope::Channel(channels[0]),
            Scope::Worktree {
                repository: folder.clone(),
                path: folder.clone(),
            },
        ] {
            registry
                .apply(&ModelEdit::SeedView {
                    scope,
                    panes: vec![views::browser_pane("Reference")],
                    closed: Vec::new(),
                })
                .unwrap();
        }
        registry
            .apply(&ModelEdit::ReorderNavigation {
                repository: folder.clone(),
                source: NavigationItem::Channel(channels[1]),
                before: Some(NavigationItem::Channel(channels[0])),
                fallback: channels.map(NavigationItem::Channel).into(),
            })
            .unwrap();
        registry
            .apply(&ModelEdit::ReorderProjects {
                source: folder.clone(),
                before: Some("/work/before/.git".into()),
                fallback: vec![
                    "/work/before/.git".into(),
                    folder.clone(),
                    "/work/after/.git".into(),
                ],
            })
            .unwrap();

        let before = registry.model().unwrap();
        assert_eq!(before.navigation_orders.len(), 1);
        assert_eq!(before.views.iter().flat_map(|view| &view.panes).count(), 2);
        assert_eq!(before.project_order.first(), Some(&folder));
        let applied = registry.apply(&opened(ProjectKind::Git)).unwrap();
        assert!(applied.changed);
        let mut expected = before;
        expected.sequence = applied.model.sequence;
        expected
            .projects
            .iter_mut()
            .find(|project| project.repository == folder)
            .unwrap()
            .kind = ProjectKind::Git;
        assert_eq!(applied.model, expected);

        // A window that has yet to hear of it still publishes a folder.
        let stale = registry.apply(&opened(ProjectKind::Folder)).unwrap();
        assert!(!stale.changed);
        assert_eq!(stale.model, expected);
    }

    #[test]
    fn a_folder_stays_one_while_its_repository_is_open_on_its_own() {
        let (mut registry, _directory) = registry();
        let opened = |repository: &str, kind| ModelEdit::OpenProject {
            repository: repository.into(),
            name: "Notes".into(),
            kind,
        };
        registry
            .apply(&opened("/work/notes", ProjectKind::Folder))
            .unwrap();
        registry
            .apply(&opened("/work/notes/.git", ProjectKind::Git))
            .unwrap();
        let repeat = registry
            .apply(&opened("/work/notes", ProjectKind::Git))
            .unwrap();
        assert!(!repeat.changed);
        assert_eq!(
            repeat
                .model
                .projects
                .iter()
                .map(|project| project.kind)
                .collect::<Vec<_>>(),
            [ProjectKind::Folder, ProjectKind::Git]
        );
        let common = Path::new("/work/notes/.git");
        assert_eq!(
            registry.project_of_repository(common).unwrap().as_deref(),
            Some(common)
        );
    }

    #[test]
    fn a_closed_folder_with_a_repository_reopens_only_when_asked_for() {
        let (mut registry, _directory) = registry();
        let folder = PathBuf::from("/work/notes");
        let common = folder.join(".git");
        let edit = |kind| ModelEdit::OpenProject {
            repository: folder.clone(),
            name: "Notes".into(),
            kind,
        };
        registry.apply(&edit(ProjectKind::Folder)).unwrap();
        assert_eq!(registry.project_of_repository(&common).unwrap(), None);
        registry.apply(&edit(ProjectKind::Git)).unwrap();
        assert_eq!(
            registry.project_of_repository(&common).unwrap(),
            Some(folder.clone())
        );
        registry
            .apply(&ModelEdit::CloseProject {
                repository: folder.clone(),
            })
            .unwrap();
        for kind in [ProjectKind::Folder, ProjectKind::Git] {
            let stale = registry.apply(&edit(kind)).unwrap();
            assert!(!stale.changed && stale.model.projects.is_empty());
        }
        let reopened = registry
            .apply(&ModelEdit::ReopenProject {
                repository: folder.clone(),
                name: "Notes".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        assert_eq!(reopened.model.projects[0].repository, folder);
        assert_eq!(reopened.model.projects[0].kind, ProjectKind::Git);
        assert!(reopened.model.closed_projects.is_empty());
    }

    #[test]
    fn observed_project_reopen_cannot_lift_a_close_that_it_missed() {
        let (mut registry, directory) = registry();
        let repository = PathBuf::from("/project-to-reopen");
        registry.apply(&open(repository.to_str().unwrap())).unwrap();
        let close = ModelEdit::CloseProject {
            repository: repository.clone(),
        };
        let reopen = ModelEdit::ReopenProject {
            repository: repository.clone(),
            name: "Restore project".into(),
            kind: ProjectKind::Git,
        };
        let first = registry.apply(&close).unwrap().model;
        let observed = crate::workspace_model::ProjectCloseObservation {
            registry: first.identity,
            through: first.sequence,
        };
        let checked = |registry: &mut Registry, observation| {
            registry.apply_observed_project_reopen(&reopen, observation, false, || false)
        };
        registry.apply(&open("/unrelated")).unwrap();
        assert!(!registry.apply(&close).unwrap().changed);
        assert!(checked(&mut registry, observed).unwrap().changed);
        let later = registry.apply(&close).unwrap().model;
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert!(matches!(
            checked(&mut registry, observed),
            Err(EditError::ProjectCloseChanged)
        ));
        assert_eq!(registry.model().unwrap(), later);
        let renewed = crate::workspace_model::ProjectCloseObservation {
            through: later.sequence,
            ..observed
        };
        assert!(matches!(
            checked(
                &mut registry,
                crate::workspace_model::ProjectCloseObservation {
                    registry: Uuid::new_v4(),
                    ..renewed
                }
            ),
            Err(EditError::ProjectCloseChanged)
        ));
        assert!(matches!(
            checked(
                &mut registry,
                crate::workspace_model::ProjectCloseObservation {
                    through: later.sequence + 1,
                    ..renewed
                }
            ),
            Err(EditError::ProjectCloseChanged)
        ));
        assert!(checked(&mut registry, renewed).unwrap().changed);
        let peer = registry
            .apply(&ModelEdit::OpenProject {
                repository,
                name: "Name chosen by the peer".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        let receipt = checked(&mut registry, renewed).unwrap();
        assert!(!receipt.changed);
        assert_eq!(receipt.receipt.sequence, peer.sequence);
        assert_eq!(
            receipt.receipt.effects.projects[0].name,
            "Name chosen by the peer"
        );
    }

    #[test]
    fn registry_project_kind_migration_defaults_existing_rows_to_git() {
        let (mut registry, directory) = registry();
        registry.apply(&open("/old/.git")).unwrap();
        registry
            .db
            .execute_batch("ALTER TABLE projects DROP COLUMN kind;")
            .unwrap();
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(registry.model().unwrap().projects[0].kind, ProjectKind::Git);
    }

    #[test]
    fn sequence_advances_once_per_real_edit_and_a_repeated_create_is_not_one() {
        let (mut registry, _directory) = registry();
        assert_eq!(registry.model().unwrap().sequence, 0);
        let first = registry.apply(&open("/tmp/repo")).unwrap();
        assert!(first.changed);
        assert_eq!(first.model.sequence, 1);

        let id = ChannelId::new();
        let created = registry.apply(&create(id, "/tmp/repo", "probe")).unwrap();
        assert!(created.changed);
        assert_eq!(created.model.sequence, 2);
        assert_eq!(created.model.channels.len(), 1);

        let repeated = registry.apply(&create(id, "/tmp/repo", "other")).unwrap();
        assert!(!repeated.changed, "a create is idempotent by id");
        assert_eq!(
            repeated.model.sequence, 2,
            "a no-op cannot bump the sequence"
        );
        assert_eq!(repeated.model.channels.len(), 1);
        assert_eq!(
            repeated.model.channels[0].title, "probe",
            "the first create's title stands; a repeat is not a retitle"
        );
    }

    /// A reader compares the metadata sequence with the model it holds, so
    /// the two must name the same model before and after an edit.
    #[test]
    fn the_metadata_sequence_names_the_model_a_full_read_returns() {
        use crate::workspace_model::metadata::{Query, Reply};
        let (mut registry, _directory) = registry();
        let names = |registry: &Registry| {
            let model = registry.model().unwrap();
            let Reply::Sequence { identity, sequence } =
                registry.metadata(Query::Sequence).unwrap()
            else {
                panic!("a sequence reply")
            };
            assert_eq!((identity, sequence), (model.identity, model.sequence));
            sequence
        };
        let before = names(&registry);
        registry.apply(&open("/tmp/repo")).unwrap();
        assert_eq!(names(&registry), before + 1);
    }

    /// A channel lives inside a project. Closing the project has to take its
    /// channels with it, or they would survive as rows no sidebar can reach.
    #[test]
    fn closing_a_project_takes_its_channels_and_leaves_its_neighbours() {
        let (mut registry, _directory) = registry();
        registry.apply(&open("/tmp/one")).unwrap();
        registry.apply(&open("/tmp/two")).unwrap();
        let doomed = ChannelId::new();
        let survivor = ChannelId::new();
        registry.apply(&create(doomed, "/tmp/one", "a")).unwrap();
        registry.apply(&create(survivor, "/tmp/two", "b")).unwrap();

        let closed = registry
            .apply(&ModelEdit::CloseProject {
                repository: PathBuf::from("/tmp/one"),
            })
            .unwrap();
        assert!(closed.changed);
        assert!(closed.model.channel(doomed).is_none());
        assert!(closed.model.channel(survivor).is_some());
        assert_eq!(closed.model.projects.len(), 1);
        assert_eq!(closed.model.closed_projects, [PathBuf::from("/tmp/one")]);

        let reopened = Registry::at(&_directory.path().join("model.sqlite3"))
            .unwrap()
            .model()
            .unwrap();
        assert_eq!(reopened.closed_projects, [PathBuf::from("/tmp/one")]);
        let stale = registry.apply(&open("/tmp/one")).unwrap();
        assert!(!stale.changed, "a queued upsert cannot undo a removal");
        assert_eq!(stale.model.closed_projects, [PathBuf::from("/tmp/one")]);
        let opened = registry
            .apply(&ModelEdit::ReopenProject {
                kind: Default::default(),
                repository: PathBuf::from("/tmp/one"),
                name: "one".into(),
            })
            .unwrap();
        assert!(opened.model.closed_projects.is_empty());
    }

    /// An edit that changes nothing must be indistinguishable from not having
    /// been sent, because a retitle racing a delete and a second window's
    /// duplicate delete both arrive as one.
    #[test]
    fn an_edit_on_an_unknown_channel_changes_nothing_and_does_not_advance() {
        let (mut registry, _directory) = registry();
        registry.apply(&open("/tmp/repo")).unwrap();
        let sequence = registry.model().unwrap().sequence;
        let unknown = ChannelId::new();

        let retitled = registry
            .apply(&ModelEdit::RetitleChannel {
                id: unknown,
                title: "ghost".into(),
            })
            .unwrap();
        assert!(!retitled.changed);
        assert_eq!(retitled.model.sequence, sequence);
        assert!(retitled.model.channel(unknown).is_none());

        let deleted = registry
            .apply(&ModelEdit::DeleteChannel { id: unknown })
            .unwrap();
        assert!(!deleted.changed);
        assert_eq!(deleted.model.sequence, sequence);
    }

    /// A retitle to the title the channel already has is equally a no-op: every
    /// window derives a title from its own cards, and the second one to derive
    /// the same title must not wake every other window.
    #[test]
    fn retitling_to_the_current_title_changes_nothing() {
        let (mut registry, _directory) = registry();
        registry.apply(&open("/tmp/repo")).unwrap();
        let id = ChannelId::new();
        registry.apply(&create(id, "/tmp/repo", "")).unwrap();
        let renamed = registry
            .apply(&ModelEdit::RetitleChannel {
                id,
                title: "Explain the parser".into(),
            })
            .unwrap();
        assert!(renamed.changed);

        let repeated = registry
            .apply(&ModelEdit::RetitleChannel {
                id,
                title: "Explain the parser".into(),
            })
            .unwrap();
        assert!(!repeated.changed);
        assert_eq!(repeated.model.sequence, renamed.model.sequence);
    }

    /// The identity is what lets a window tell "the registry I have been
    /// talking to" from a replaced daemon or a wiped data directory. It must be
    /// minted once and survive every reopening, because a window that saw a new
    /// identity treats everything it holds as never shared.
    #[test]
    fn the_identity_is_minted_once_and_never_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let minted = {
            let registry = Registry::at(&path).unwrap();
            registry.model().unwrap().identity
        };
        assert_ne!(
            minted,
            crate::workspace_model::NO_REGISTRY,
            "a real registry never presents the nil identity, which is what a \
             window reads as having no registry at all"
        );
        let reopened = Registry::at(&path).unwrap().model().unwrap().identity;
        assert_eq!(minted, reopened);

        let replacement = Registry::at(&directory.path().join("other.sqlite3"))
            .unwrap()
            .model()
            .unwrap()
            .identity;
        assert_ne!(
            minted, replacement,
            "a different store is a different registry, or a window would trust \
             a wiped data directory about channels it never shared with it"
        );
    }

    /// A rank is the creation order two windows agree on, so it has to keep
    /// increasing and a deleted channel's number can never come back: reusing it
    /// would make a brand new channel sort where the deleted one used to be.
    #[test]
    fn a_rank_increases_and_is_never_reused_after_a_delete() {
        let (mut registry, _directory) = registry();
        registry.apply(&open("/tmp/repo")).unwrap();
        let older = ChannelId::new();
        let newer = ChannelId::new();
        registry.apply(&create(older, "/tmp/repo", "a")).unwrap();
        let second = registry.apply(&create(newer, "/tmp/repo", "b")).unwrap();
        let older_rank = second.model.channel(older).unwrap().ordinal;
        let newer_rank = second.model.channel(newer).unwrap().ordinal;
        assert!(
            newer_rank > older_rank,
            "a later channel outranks an earlier"
        );

        registry
            .apply(&ModelEdit::DeleteChannel { id: newer })
            .unwrap();
        let replacement = ChannelId::new();
        let after = registry
            .apply(&create(replacement, "/tmp/repo", "c"))
            .unwrap();
        assert!(
            after.model.channel(replacement).unwrap().ordinal > newer_rank,
            "the deleted channel's rank is retired with it"
        );
    }

    /// A channel in a project nobody has open is reachable from no sidebar, so
    /// creating one is refused rather than stored where it cannot be seen.
    #[test]
    fn a_channel_needs_its_project() {
        let (mut registry, _directory) = registry();
        let error = registry
            .apply(&create(ChannelId::new(), "/tmp/unknown", "orphan"))
            .expect_err("an unowned channel is refused");
        assert!(error.contains("no project owns"), "{error}");
        assert_eq!(registry.model().unwrap().sequence, 0);
    }

    /// The registry is durable: a channel the CLI created with no window running
    /// has to still be there when a window finally starts, which means surviving
    /// the daemon that created it.
    #[test]
    fn the_model_survives_reopening_the_store() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let id = ChannelId::new();
        {
            let mut registry = Registry::at(&path).unwrap();
            registry.apply(&open("/tmp/repo")).unwrap();
            registry.apply(&create(id, "/tmp/repo", "probe")).unwrap();
        }
        let reopened = Registry::at(&path).unwrap();
        let model = reopened.model().unwrap();
        assert_eq!(model.channel(id).unwrap().title, "probe");
        assert_eq!(
            model.channel(id).unwrap().ordinal,
            1,
            "the rank is durable too"
        );
    }
}
