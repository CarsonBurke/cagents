//! Batched read-only terminal inventory and lineage lookups for window recovery.
//!
//! Restoring many terminal panes in one window otherwise opens a separate
//! control connection and repeats a paged terminal inventory (plus per-source
//! lineage requests) for each pane. This cache shares one quiet, proof-pinned
//! control connection and its read-only inventory snapshot per daemon socket
//! across the active recovery burst, while preserving exact proof checks:
//!
//! - Exact live/lineage attachments may use a pre-admission snapshot without
//!   waiting for general startup readiness.
//! - An omission (or unknown-exit completion) never proves absence from a
//!   pre-admission snapshot: it confirms admission on the same proof-pinned
//!   connection and refreshes the inventory once admission succeeds.
//! - Each daemon socket owns its own lock and generation counter, so a slow
//!   remote device cannot starve local recovery or thrash local snapshots.
//! - Any reconnect, explicit retry/relaunch/open, observed terminal creation,
//!   changed daemon proof, non-quiet socket, transport/timeout error, or
//!   draining of the recovery burst invalidates the cached observation and
//!   closes the idle control connection.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    control::{ControlClient, ControlError},
    model::{HostSessionProof, TerminalId, TerminalSession},
    terminal::{
        ReadyDaemon,
        ipc::{ProtocolErrorCode, TERMINAL_INVENTORY_CHANGED, TerminalDescriptor},
        recovery,
    },
};

const MAX_LINEAGE_RESTARTS: usize = 2;
const TERMINAL_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// Which daemon admission check proved a snapshot post-startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum AdmissionGate {
    /// `ensure_admitted` (`StartupState::Ready`) succeeded before listing.
    StartupState,
    /// `daemon_version` (`BuildInfo`) succeeded before listing.
    BuildInfo,
}

/// Read-only inventory snapshot obtained from one authenticated daemon.
#[derive(Clone, Debug)]
pub(in crate::app) struct InventorySnapshot {
    pub(in crate::app) socket: PathBuf,
    pub(in crate::app) proof: HostSessionProof,
    pub(in crate::app) terminals: Vec<TerminalDescriptor>,
}

/// Shared, non-blocking-to-invalidate recovery inventory cache owned by a window.
///
/// The outer map lock is held only to look up or insert per-socket [`SocketSlot`]
/// handles and is never held across daemon I/O.
#[derive(Clone, Default)]
pub(in crate::app) struct RecoveryInventory {
    slots: Arc<Mutex<HashMap<PathBuf, Arc<SocketSlot>>>>,
}

#[derive(Default)]
struct SocketSlot {
    generation: AtomicU64,
    /// Leaf metadata lock (never held across I/O) so the UI thread can compare
    /// proofs and observed terminal IDs without blocking or falsely thrashing
    /// an in-flight read against the same daemon.
    meta: Mutex<SlotMeta>,
    /// Per-socket lock held during that socket's batched recovery I/O.
    session: Mutex<Option<CachedSession>>,
}

#[derive(Default)]
struct SlotMeta {
    cached_proof: Option<HostSessionProof>,
    cached_terminal_ids: HashSet<TerminalId>,
    observed_proof: Option<HostSessionProof>,
}

struct CachedSession {
    generation: u64,
    socket: PathBuf,
    client: ControlClient,
    proof: HostSessionProof,
    /// Whether this connection passed `connect_ready_daemon_at` (which checks
    /// compatibility and may start a local daemon) rather than a non-starting
    /// `ControlClient::connect`.
    ready_daemon: bool,
    terminals: Vec<TerminalDescriptor>,
    admitted_startup: bool,
    admitted_build_info: bool,
    /// Sources whose lineage against `terminals` has already been queried.
    lineage_queried: HashMap<TerminalId, Vec<TerminalSession>>,
}

enum LineageRefresh {
    Ready { queried: bool },
    InventoryChanged,
}

enum AdmissionFailure {
    /// The daemon answered cleanly on the framed stream (e.g. `Restoring`,
    /// `Retained`, or `NotAdmitted`). The connection remains synchronized.
    Refused(String),
    /// Transport, timeout, framing, or unexpected response error. The stream
    /// may be desynchronized and must be evicted unconditionally.
    Transport(String),
}

impl RecoveryInventory {
    fn slot(&self, socket: &Path) -> Arc<SocketSlot> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            slots
                .entry(socket.to_owned())
                .or_insert_with(|| Arc::new(SocketSlot::default())),
        )
    }

    /// Invalidates every cached observation and closes idle connections without
    /// blocking the caller (safe on the UI update thread).
    pub(in crate::app) fn invalidate(&self) {
        let slots: Vec<_> = {
            let mut map = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            slot.invalidate();
        }
    }

    /// Invalidates `socket`'s cached observation when an observer snapshot shows
    /// a different daemon proof, a terminal ID missing from the cached snapshot,
    /// or an empty snapshot replacing a non-empty cache — without touching other
    /// devices' sockets or blocking the UI thread.
    pub(in crate::app) fn invalidate_socket_for_snapshot(
        &self,
        socket: &Path,
        terminals: &[TerminalDescriptor],
    ) {
        let slot = self.slot(socket);
        let snapshot_proof = terminals
            .iter()
            .find_map(|terminal| terminal.session.continuity.live_proof());
        let invalidate = {
            let mut meta = slot
                .meta
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(proof) = &snapshot_proof {
                meta.observed_proof = Some(proof.clone());
            }
            let proof_changed = meta.cached_proof.as_ref().is_some_and(|cached| {
                snapshot_proof
                    .as_ref()
                    .is_some_and(|observed| observed != cached)
            });
            let new_terminal_observed = meta.cached_proof.is_some()
                && terminals
                    .iter()
                    .any(|terminal| !meta.cached_terminal_ids.contains(&terminal.session.id));
            let emptied = meta.cached_proof.is_some()
                && terminals.is_empty()
                && !meta.cached_terminal_ids.is_empty();
            proof_changed || new_terminal_observed || emptied
        };
        if invalidate {
            slot.invalidate();
        }
    }

    /// Returns a read-only inventory snapshot for `socket`, reusing a quiet
    /// cached connection and snapshot when valid, and batching lineage lookups
    /// for `sources` when `include_lineage` is true.
    pub(in crate::app) fn snapshot_for_sources(
        &self,
        socket: &Path,
        require_ready_daemon: bool,
        sources: &[TerminalSession],
        include_lineage: bool,
        connect: impl FnOnce() -> Result<ReadyDaemon, String>,
    ) -> Result<InventorySnapshot, String> {
        let slot = self.slot(socket);
        let mut session_guard = slot
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = slot.generation.load(Ordering::Acquire);

        let reusable = session_guard.as_ref().is_some_and(|session| {
            session.generation == generation
                && (!require_ready_daemon || session.ready_daemon)
                && session.client.is_quiet()
        });
        if !reusable {
            *session_guard = None;
            slot.clear_cached_meta();
        }

        if let Some(session) = session_guard.as_mut() {
            let mut performed_io = false;
            if include_lineage {
                match ensure_lineage(session, sources) {
                    Ok(LineageRefresh::Ready { queried }) => performed_io = queried,
                    Ok(LineageRefresh::InventoryChanged) => {
                        performed_io = true;
                        if session.client.is_quiet() {
                            match list_with_lineage(
                                &mut session.client,
                                &session.proof,
                                sources,
                                true,
                            ) {
                                Ok((terminals, lineage_queried)) => {
                                    session.terminals = terminals;
                                    session.lineage_queried = lineage_queried;
                                    slot.record_cached_meta(&session.proof, &session.terminals);
                                }
                                Err(error) => {
                                    *session_guard = None;
                                    slot.clear_cached_meta();
                                    return Err(error);
                                }
                            }
                        } else {
                            *session_guard = None;
                            slot.clear_cached_meta();
                        }
                    }
                    Err(error) => {
                        *session_guard = None;
                        slot.clear_cached_meta();
                        return Err(error);
                    }
                }
            }
            if let Some(session) = session_guard.as_ref() {
                let snapshot = session.snapshot();
                if performed_io
                    && (slot.generation.load(Ordering::Acquire) != generation
                        || !session.client.is_quiet())
                {
                    *session_guard = None;
                    slot.clear_cached_meta();
                }
                return Ok(snapshot);
            }
        }

        let ReadyDaemon {
            socket: connected_socket,
            mut client,
        } = connect()?;
        let proof = client.proof().clone();
        let (terminals, lineage_queried) =
            list_with_lineage(&mut client, &proof, sources, include_lineage)?;
        let snapshot = InventorySnapshot {
            socket: connected_socket.clone(),
            proof: proof.clone(),
            terminals: terminals.clone(),
        };
        if slot.generation.load(Ordering::Acquire) == generation
            && client.is_quiet()
            && slot.proof_still_current(&proof)
        {
            slot.record_cached_meta(&proof, &terminals);
            *session_guard = Some(CachedSession {
                generation,
                socket: connected_socket,
                client,
                proof,
                ready_daemon: require_ready_daemon,
                terminals,
                admitted_startup: false,
                admitted_build_info: false,
                lineage_queried,
            });
        }
        Ok(snapshot)
    }

    /// Confirms daemon admission via `gate` and returns a fresh post-admission
    /// inventory snapshot on the same quiet connection (or a newly connected
    /// daemon when `expected_proof` is `None`).
    ///
    /// If `expected_proof` is `Some(proof)` and the daemon restarted or changed
    /// proof, this fails rather than mixing observations across incarnations.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn admitted_snapshot(
        &self,
        socket: &Path,
        expected_proof: Option<&HostSessionProof>,
        require_ready_daemon: bool,
        gate: AdmissionGate,
        sources: &[TerminalSession],
        include_lineage: bool,
        connect: impl FnOnce() -> Result<ReadyDaemon, String>,
    ) -> Result<InventorySnapshot, String> {
        let slot = self.slot(socket);
        let mut session_guard = slot
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = slot.generation.load(Ordering::Acquire);

        let reusable = session_guard.as_ref().is_some_and(|session| {
            session.generation == generation
                && (!require_ready_daemon || session.ready_daemon)
                && session.client.is_quiet()
        });
        if !reusable {
            *session_guard = None;
            slot.clear_cached_meta();
        }

        if let Some(session) = session_guard.as_mut() {
            if expected_proof.is_some_and(|expected| &session.proof != expected) {
                *session_guard = None;
                slot.clear_cached_meta();
                return Err("The terminal service changed during recovery".into());
            }
            if session.is_admitted(gate) {
                let mut performed_io = false;
                if include_lineage {
                    match ensure_lineage(session, sources) {
                        Ok(LineageRefresh::Ready { queried }) => performed_io = queried,
                        Ok(LineageRefresh::InventoryChanged) => {
                            performed_io = true;
                            if session.client.is_quiet() {
                                match list_with_lineage(
                                    &mut session.client,
                                    &session.proof,
                                    sources,
                                    true,
                                ) {
                                    Ok((terminals, lineage_queried)) => {
                                        session.terminals = terminals;
                                        session.lineage_queried = lineage_queried;
                                        slot.record_cached_meta(&session.proof, &session.terminals);
                                    }
                                    Err(error) => {
                                        *session_guard = None;
                                        slot.clear_cached_meta();
                                        return Err(error);
                                    }
                                }
                            } else {
                                *session_guard = None;
                                slot.clear_cached_meta();
                            }
                        }
                        Err(error) => {
                            *session_guard = None;
                            slot.clear_cached_meta();
                            return Err(error);
                        }
                    }
                }
                if let Some(session) = session_guard.as_ref() {
                    let snapshot = session.snapshot();
                    if performed_io
                        && (slot.generation.load(Ordering::Acquire) != generation
                            || !session.client.is_quiet())
                    {
                        *session_guard = None;
                        slot.clear_cached_meta();
                    }
                    return Ok(snapshot);
                }
            } else {
                match check_admission(&mut session.client, gate) {
                    Ok(()) => {}
                    Err(AdmissionFailure::Refused(error)) => {
                        if !session.client.is_quiet() {
                            *session_guard = None;
                            slot.clear_cached_meta();
                        }
                        return Err(error);
                    }
                    Err(AdmissionFailure::Transport(error)) => {
                        *session_guard = None;
                        slot.clear_cached_meta();
                        return Err(error);
                    }
                }
                match list_with_lineage(
                    &mut session.client,
                    &session.proof,
                    sources,
                    include_lineage,
                ) {
                    Ok((terminals, lineage_queried)) => {
                        session.terminals = terminals;
                        session.lineage_queried = lineage_queried;
                        session.mark_admitted(gate);
                        slot.record_cached_meta(&session.proof, &session.terminals);
                        let snapshot = session.snapshot();
                        if slot.generation.load(Ordering::Acquire) != generation
                            || !session.client.is_quiet()
                        {
                            *session_guard = None;
                            slot.clear_cached_meta();
                        }
                        return Ok(snapshot);
                    }
                    Err(error) => {
                        *session_guard = None;
                        slot.clear_cached_meta();
                        return Err(error);
                    }
                }
            }
        }

        let ReadyDaemon {
            socket: connected_socket,
            mut client,
        } = connect()?;
        let proof = client.proof().clone();
        if expected_proof.is_some_and(|expected| &proof != expected) {
            return Err("The terminal service changed during recovery".into());
        }
        check_admission(&mut client, gate).map_err(AdmissionFailure::into_message)?;
        let (terminals, lineage_queried) =
            list_with_lineage(&mut client, &proof, sources, include_lineage)?;
        let snapshot = InventorySnapshot {
            socket: connected_socket.clone(),
            proof: proof.clone(),
            terminals: terminals.clone(),
        };
        if slot.generation.load(Ordering::Acquire) == generation
            && client.is_quiet()
            && slot.proof_still_current(&proof)
        {
            slot.record_cached_meta(&proof, &terminals);
            let mut cached = CachedSession {
                generation,
                socket: connected_socket,
                client,
                proof,
                ready_daemon: require_ready_daemon,
                terminals,
                admitted_startup: false,
                admitted_build_info: false,
                lineage_queried,
            };
            cached.mark_admitted(gate);
            *session_guard = Some(cached);
        }
        Ok(snapshot)
    }
}

impl SocketSlot {
    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.clear_cached_meta();
        if let Ok(mut session) = self.session.try_lock() {
            *session = None;
        }
    }

    fn clear_cached_meta(&self) {
        let mut meta = self
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        meta.cached_proof = None;
        meta.cached_terminal_ids.clear();
    }

    fn record_cached_meta(&self, proof: &HostSessionProof, terminals: &[TerminalDescriptor]) {
        let mut meta = self
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        meta.cached_proof = Some(proof.clone());
        meta.cached_terminal_ids = terminals.iter().map(|t| t.session.id).collect();
    }

    fn proof_still_current(&self, proof: &HostSessionProof) -> bool {
        let meta = self
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        meta.observed_proof
            .as_ref()
            .is_none_or(|observed| observed == proof)
    }
}

impl CachedSession {
    fn snapshot(&self) -> InventorySnapshot {
        InventorySnapshot {
            socket: self.socket.clone(),
            proof: self.proof.clone(),
            terminals: self.terminals.clone(),
        }
    }

    fn is_admitted(&self, gate: AdmissionGate) -> bool {
        match gate {
            AdmissionGate::StartupState => self.admitted_startup,
            AdmissionGate::BuildInfo => self.admitted_build_info,
        }
    }

    fn mark_admitted(&mut self, gate: AdmissionGate) {
        match gate {
            AdmissionGate::StartupState => self.admitted_startup = true,
            AdmissionGate::BuildInfo => self.admitted_build_info = true,
        }
    }
}

impl AdmissionFailure {
    fn into_message(self) -> String {
        match self {
            Self::Refused(message) | Self::Transport(message) => message,
        }
    }
}

fn check_admission(
    client: &mut ControlClient,
    gate: AdmissionGate,
) -> Result<(), AdmissionFailure> {
    match gate {
        AdmissionGate::StartupState => match client.startup_state() {
            Ok(state) => recovery::admitted(state).map_err(AdmissionFailure::Refused),
            Err(
                error @ ControlError::Remote {
                    code: ProtocolErrorCode::NotAdmitted,
                    ..
                },
            ) => Err(AdmissionFailure::Refused(error.to_string())),
            Err(error) => Err(AdmissionFailure::Transport(error.to_string())),
        },
        AdmissionGate::BuildInfo => match client.daemon_version() {
            Ok(_) => Ok(()),
            Err(
                error @ ControlError::Remote {
                    code: ProtocolErrorCode::NotAdmitted,
                    ..
                },
            ) => Err(AdmissionFailure::Refused(error.to_string())),
            Err(error) => Err(AdmissionFailure::Transport(error.to_string())),
        },
    }
}

fn is_inventory_changed(error: &ControlError) -> bool {
    matches!(
        error,
        ControlError::Remote {
            code: ProtocolErrorCode::NotAdmitted,
            message,
            retryable: true,
        } if message == TERMINAL_INVENTORY_CHANGED
    )
}

/// Ensures `primary` is always present in the sources list passed to batched
/// inventory/lineage queries even if a caller supplied an empty or partial slice.
pub(in crate::app) fn sources_including<'a>(
    window_sources: &'a [TerminalSession],
    primary: &TerminalSession,
) -> std::borrow::Cow<'a, [TerminalSession]> {
    if window_sources.iter().any(|source| source == primary) {
        std::borrow::Cow::Borrowed(window_sources)
    } else {
        let mut owned = Vec::with_capacity(window_sources.len() + 1);
        owned.push(primary.clone());
        owned.extend_from_slice(window_sources);
        std::borrow::Cow::Owned(owned)
    }
}

/// Collects the deduplicated subset of `sources` that require a
/// `ReadTerminalLineage` RPC against `terminals`:
/// - the matching row in `terminals` carries `lineage.is_some()`,
/// - the saved source carries a `live_proof()` different from `proof`, and
/// - the source was not already queried in `already_queried`.
fn collect_needed_lineage<'a>(
    terminals: &[TerminalDescriptor],
    proof: &HostSessionProof,
    sources: &'a [TerminalSession],
    already_queried: &HashMap<TerminalId, Vec<TerminalSession>>,
    recorded: &mut HashMap<TerminalId, Vec<TerminalSession>>,
) -> Vec<&'a TerminalSession> {
    let rows_with_lineage: HashSet<TerminalId> = terminals
        .iter()
        .filter(|row| row.lineage.is_some())
        .map(|row| row.session.id)
        .collect();
    let mut needed = Vec::new();
    for source in sources {
        if already_queried
            .get(&source.id)
            .is_some_and(|seen| seen.contains(source))
        {
            continue;
        }
        let seen = recorded.entry(source.id).or_default();
        if seen.contains(source) {
            continue;
        }
        seen.push(source.clone());
        if rows_with_lineage.contains(&source.id)
            && source
                .continuity
                .live_proof()
                .is_some_and(|saved| &saved != proof)
        {
            needed.push(source);
        }
    }
    needed
}

fn merge_queried(
    target: &mut HashMap<TerminalId, Vec<TerminalSession>>,
    added: HashMap<TerminalId, Vec<TerminalSession>>,
) {
    for (id, sessions) in added {
        let entry = target.entry(id).or_default();
        for session in sessions {
            if !entry.contains(&session) {
                entry.push(session);
            }
        }
    }
}

fn ensure_lineage(
    session: &mut CachedSession,
    sources: &[TerminalSession],
) -> Result<LineageRefresh, String> {
    let mut pending = HashMap::new();
    let needed = collect_needed_lineage(
        &session.terminals,
        &session.proof,
        sources,
        &session.lineage_queried,
        &mut pending,
    );
    if needed.is_empty() {
        merge_queried(&mut session.lineage_queried, pending);
        return Ok(LineageRefresh::Ready { queried: false });
    }
    let deadline = Instant::now() + TERMINAL_LIST_TIMEOUT;
    match session
        .client
        .read_terminal_lineage(&mut session.terminals, needed, deadline)
    {
        Ok(()) => {
            merge_queried(&mut session.lineage_queried, pending);
            Ok(LineageRefresh::Ready { queried: true })
        }
        Err(error) if is_inventory_changed(&error) => Ok(LineageRefresh::InventoryChanged),
        Err(error) => Err(error.to_string()),
    }
}

fn list_with_lineage(
    client: &mut ControlClient,
    proof: &HostSessionProof,
    sources: &[TerminalSession],
    include_lineage: bool,
) -> Result<
    (
        Vec<TerminalDescriptor>,
        HashMap<TerminalId, Vec<TerminalSession>>,
    ),
    String,
> {
    let empty = HashMap::new();
    for attempt in 0..=MAX_LINEAGE_RESTARTS {
        let deadline = Instant::now() + TERMINAL_LIST_TIMEOUT;
        let mut terminals = client.list().map_err(|error| error.to_string())?;
        if !include_lineage {
            tracing::debug!(
                target: "cagents::pane_open",
                stage = "recovery_inventory_read",
                sources = sources.len(),
                terminals = terminals.len(),
                lineage_queries = 0usize,
            );
            return Ok((terminals, HashMap::new()));
        }
        let mut queried = HashMap::new();
        let needed = collect_needed_lineage(&terminals, proof, sources, &empty, &mut queried);
        let lineage_queries = needed.len();
        if needed.is_empty() {
            tracing::debug!(
                target: "cagents::pane_open",
                stage = "recovery_inventory_read",
                sources = sources.len(),
                terminals = terminals.len(),
                lineage_queries,
            );
            return Ok((terminals, queried));
        }
        match client.read_terminal_lineage(&mut terminals, needed, deadline) {
            Ok(()) => {
                tracing::debug!(
                    target: "cagents::pane_open",
                    stage = "recovery_inventory_read",
                    sources = sources.len(),
                    terminals = terminals.len(),
                    lineage_queries,
                );
                return Ok((terminals, queried));
            }
            Err(error) if is_inventory_changed(&error) && attempt < MAX_LINEAGE_RESTARTS => {
                continue;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    unreachable!("loop always returns on the final attempt")
}

/// Adapts a batched [`InventorySnapshot`] to [`recovery::Inventory`] for
/// read-only discovery under a held recovery lease.
pub(super) struct SnapshotInventory<'a, F> {
    pub(super) snapshot: InventorySnapshot,
    pub(super) inventory: &'a RecoveryInventory,
    pub(super) sources: &'a [TerminalSession],
    pub(super) require_ready_daemon: bool,
    pub(super) connect: F,
}

impl<F> recovery::Inventory for SnapshotInventory<'_, F>
where
    F: Fn() -> Result<ReadyDaemon, String>,
{
    fn host_proof(&self) -> &HostSessionProof {
        &self.snapshot.proof
    }

    fn for_source(&mut self, _source: &TerminalSession) -> Result<Vec<TerminalDescriptor>, String> {
        Ok(self.snapshot.terminals.clone())
    }

    fn require_ready(&mut self) -> Result<(), String> {
        let socket = self.snapshot.socket.clone();
        let refreshed = self.inventory.admitted_snapshot(
            &socket,
            Some(&self.snapshot.proof),
            self.require_ready_daemon,
            AdmissionGate::StartupState,
            self.sources,
            true,
            &self.connect,
        )?;
        self.snapshot = refreshed;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
