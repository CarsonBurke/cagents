//! Daemon lifecycle, shutdown preflight, chat capacity, and paged inventory wire types.

use serde::{Deserialize, Serialize};

use super::{
    ClientRequest, EXITED_QUEUE_PAGE_BYTES, MAX_CHAT_INVENTORY_BYTES, MAX_EXITED_QUEUE_BYTES,
    ServerResponse,
};
use crate::model::{HostSessionProof, TerminalId};

/// Part of the immutable inventory captured by the first ChatList request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInventoryPage {
    pub receipt: uuid::Uuid,
    pub offset: u32,
    pub sessions: Vec<crate::chat::Session>,
    pub complete: bool,
}

impl ChatInventoryPage {
    /// Collect the snapshot over the same authenticated connection. Offsets
    /// preserve the original list's order, including any ambiguous identities
    /// its consumers need to detect.
    pub fn collect<E>(
        mut request: impl FnMut(ClientRequest) -> Result<ServerResponse, E>,
        invalid: impl Fn(&'static str) -> E,
    ) -> Result<Vec<crate::chat::Session>, E> {
        let mut page = match request(ClientRequest::ChatList)? {
            ServerResponse::ChatListed { sessions } => return Ok(sessions),
            ServerResponse::ChatListedPage(page) => page,
            _ => return Err(invalid("The daemon did not return a chat inventory")),
        };
        let receipt = page.receipt;
        let mut sessions = Vec::new();
        let mut encoded_bytes = 0;
        loop {
            if receipt.is_nil()
                || page.receipt != receipt
                || page.offset as usize != sessions.len()
                || (page.sessions.is_empty() && !page.complete)
            {
                return Err(invalid(
                    "The daemon returned an invalid chat inventory page",
                ));
            }
            for session in &page.sessions {
                encoded_bytes += postcard::experimental::serialized_size(session)
                    .map_err(|_| invalid("Could not measure the chat inventory page"))?;
            }
            if encoded_bytes > MAX_CHAT_INVENTORY_BYTES {
                return Err(invalid("The chat inventory exceeds the listing size limit"));
            }
            sessions.extend(page.sessions);
            if page.complete {
                return Ok(sessions);
            }
            page = match request(ClientRequest::ChatListPage {
                receipt,
                offset: sessions.len() as u32,
            })? {
                ServerResponse::ChatListedPage(page) => page,
                _ => return Err(invalid("The daemon did not continue the chat inventory")),
            };
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatCloseOutcome {
    Missing,
    Pending,
    Finished(Result<(), String>),
}

impl ChatCloseOutcome {
    /// The daemon went away before it recorded the outcome.
    pub const INTERRUPTED: &str =
        "The background service stopped before it recorded whether this chat closed.";
    /// [`Self::INTERRUPTED`] as older services say it and older
    /// windows saved it.
    const INTERRUPTED_BEFORE: &str =
        "The daemon stopped before it recorded whether this chat closed.";
    /// The record is there and can't be made out.
    pub const UNREADABLE: &str =
        "The record of this stop is damaged, so Cagents can't tell whether the chat stopped.";

    /// Whether `reason`, why a close didn't finish well, is that nobody knows
    /// how it ended, rather than that the chat wasn't stopped.
    pub fn is_unknown(reason: &str) -> bool {
        [Self::INTERRUPTED, Self::UNREADABLE].contains(&Self::in_current_words(reason))
    }

    /// `reason` as this version words it, whichever version gave it.
    pub fn in_current_words(reason: &str) -> &str {
        if reason == Self::INTERRUPTED_BEFORE {
            Self::INTERRUPTED
        } else {
            reason
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitedQueuePage {
    pub receipt: uuid::Uuid,
    pub total: u32,
    pub offset: u32,
    pub bytes: Vec<u8>,
}

/// One exact transfer, validated before its payload can reach a surface.
pub(crate) struct ExitedQueueCollector {
    source: TerminalId,
    receipt: uuid::Uuid,
    total: usize,
    bytes: Vec<u8>,
}

impl ExitedQueueCollector {
    pub(crate) fn start(source: TerminalId, first: ExitedQueuePage) -> Result<Self, ()> {
        let total = first.total as usize;
        if first.receipt.is_nil() || total == 0 || total > MAX_EXITED_QUEUE_BYTES {
            return Err(());
        }
        let mut collector = Self {
            source,
            receipt: first.receipt,
            total,
            bytes: Vec::new(),
        };
        collector.append(source, first)?;
        Ok(collector)
    }

    pub(crate) fn append(&mut self, source: TerminalId, page: ExitedQueuePage) -> Result<(), ()> {
        if source != self.source
            || page.receipt != self.receipt
            || page.total as usize != self.total
            || page.offset as usize != self.bytes.len()
            || self.bytes.len() == self.total
            || page.bytes.len() != (self.total - self.bytes.len()).min(EXITED_QUEUE_PAGE_BYTES)
        {
            return Err(());
        }
        if self.bytes.is_empty() {
            self.bytes.try_reserve_exact(self.total).map_err(|_| ())?;
        }
        self.bytes.extend(page.bytes);
        Ok(())
    }

    pub(crate) fn next_request(&self) -> Option<ClientRequest> {
        (self.bytes.len() < self.total).then_some(ClientRequest::ChatReadExitedQueuePage {
            source: self.source,
            receipt: self.receipt,
            offset: self.bytes.len() as u32,
        })
    }

    pub(crate) fn finish(self) -> Result<crate::chat::ExitedQueue, ()> {
        if self.bytes.len() != self.total {
            return Err(());
        }
        let (queue, trailing): (crate::chat::ExitedQueue, _) =
            postcard::take_from_bytes(&self.bytes).map_err(|_| ())?;
        if trailing.is_empty() && queue.messages.len() <= crate::chat::QueuedMessage::LIMIT {
            return Ok(queue);
        }
        Err(())
    }
}

/// Assemble one immutable queue before handing it to a caller.
pub(crate) fn collect_exited_queue<E>(
    source: TerminalId,
    first: ExitedQueuePage,
    mut read: impl FnMut(ClientRequest) -> Result<ServerResponse, E>,
    invalid: impl Fn() -> E,
) -> Result<crate::chat::ExitedQueue, E> {
    let mut collector = ExitedQueueCollector::start(source, first).map_err(|()| invalid())?;
    while let Some(request) = collector.next_request() {
        match read(request)? {
            ServerResponse::ChatExitedQueuePage { source, page } => {
                collector.append(source, page).map_err(|()| invalid())?;
            }
            _ => return Err(invalid()),
        }
    }
    collector.finish().map_err(|()| invalid())
}

/// The daemon's startup recovery, as [`ClientRequest::StartupState`] reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupState {
    /// Startup finished; ordinary requests are admitted.
    Ready,
    /// Adopted original owners whose startup outcome is still pending.
    Restoring { awaiting: u64 },
    /// Startup failed and kept original ownership. This does not resolve by
    /// waiting: only inspection and explicit Close are admitted.
    Retained { detail: String },
}

/// Whether ordinary exit is underway or retained after failed owner cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownState {
    Running,
    Draining,
    CleanupFailed { failed_attempts: u8 },
}

/// A read-only snapshot of the serving daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub startup: StartupState,
    /// Absent for an older source observed through the legacy status requests.
    pub shutdown: Option<ShutdownState>,
}

/// Maximum compact inventory rows in one capacity response.
pub const MAX_CHAT_CAPACITY_ROWS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCapacity {
    /// Distinct admission slots; recovery can reserve an already resident ID.
    pub used: u32,
    /// Residents that hold a slot. Read-only history readers, and writers
    /// whose provider stopped with nothing unsettled, are listed in
    /// `residents` but hold none.
    pub resident: u32,
    pub spawning: u32,
    pub limit: u32,
    pub residents: Vec<ChatCapacityResident>,
    pub omitted_residents: u32,
}

/// Cheap resident inventory; eligibility still requires a per-ID inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCapacityResident {
    pub chat_id: TerminalId,
    pub provider: crate::agent::Provider,
    pub status: String,
    /// None means verification is still required, never permission to release.
    pub release_blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatReleaseProof {
    pub session: crate::chat::Session,
    pub execution_instance: uuid::Uuid,
    pub generation: u64,
}

/// One process, as it was when it was listed: a PID, and the start time
/// that tells it apart from a later process given the same PID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessStart {
    pub pid: i32,
    /// Clock ticks after boot, as `/proc/<pid>/stat` gives it.
    pub start: u64,
}

/// A process that still runs for a conversation whose Cagents helper died.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostProcess {
    pub process: ProcessStart,
    /// The executable's short name, as `ps` shows it.
    pub name: String,
    /// Its command line, shortened; empty when it shows none.
    pub command: String,
    /// Whether it is proved to be the conversation's, so that Cagents may
    /// end it. One that isn't is only named, and still holds the Close.
    pub proved: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatReleaseInspection {
    pub proof: ChatReleaseProof,
    pub release_blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalCloseResult {
    Closed,
    Active,
    Unknown(String),
    /// The terminal's root exited, but cleanup of lingering processes could not
    /// be proved so Cagents signalled nothing, or it stopped all but these:
    /// the `proved` processes, which another user's rights put beyond its
    /// reach, and others that may be the daemon or hold another session.
    /// The caller may keep the pane or explicitly retire the exited terminal
    /// while leaving them running.
    Unconfirmed {
        reason: String,
        processes: Vec<LostProcess>,
    },
}

impl TerminalCloseResult {
    pub(crate) fn serialize_for_peer<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if let Self::Unconfirmed { reason, .. } = self
            && super::encoding_before(super::UNCONFIRMED_TERMINAL_CLEANUP)
        {
            return Self::Unknown(reason.clone()).serialize(serializer);
        }
        self.serialize(serializer)
    }
}

pub const SHUTDOWN_VERSION: u16 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShutdownOperation {
    Preflight,
    Stop {
        require_empty: bool,
        expected_generation: Option<u64>,
    },
    Confirm {
        capability: ShutdownCapability,
    },
}

/// A short-lived, daemon-bound authority for precisely one observed inventory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownCapability {
    pub proof: HostSessionProof,
    pub token: String,
    pub inventory_generation: u64,
    pub live_terminals: u64,
    pub background_subagents: u64,
    /// Exact running background tasks, independent of transcript tokens.
    pub background_identity: String,
    pub expires_at_unix_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownPreflight {
    pub capability: ShutdownCapability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownOutcome {
    Accepted {
        live_terminals_before: u64,
        termination_requested: bool,
    },
    /// The caller asked for an empty daemon and the daemon is not empty.
    EmptyRequired {
        current_count: u64,
    },
    InventoryChanged {
        current_count: u64,
    },
    Expired,
    DaemonRestarted,
    InvalidCapability,
    AlreadyShuttingDown,
    /// Native chats still own work, so an unconditional stop was refused: the
    /// operator has to observe the inventory and re-issue through the
    /// preflight/confirm capability. Appended last, so the postcard variant
    /// index of every variant above is unchanged.
    ConfirmationRequired {
        current_count: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedAccount {
    pub provider: crate::agent::Provider,
    pub key: uuid::Uuid,
    /// The daemon found a kept home eligible for a sign-in check.
    pub restorable_home: bool,
}
