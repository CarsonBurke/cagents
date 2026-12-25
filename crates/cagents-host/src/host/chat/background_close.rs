//! A pane close is accepted once its receipt exists. Provider teardown and
//! its outcome outlive the submitting socket and the window that owned it.
use super::{CloseTarget, Session, SharedHost, close_captured, close_retained_from_pane};
use crate::{
    agent_execution::{HostedSession, same_chat_process},
    model::TerminalId,
    terminal_ipc::{ChatCloseOutcome, ProtocolError, ProtocolErrorCode},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use uuid::Uuid;

use super::super::{
    control_gate::{ControlGate, OwnedShared},
    service,
};

const MAX_RUNNING: usize = 32;
const ACKNOWLEDGED_LIMIT: usize = 256;
const WRITE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
// Shorter than the control client's read timeout. The worker wakes readers
// immediately, so no polling delay is added to an ordinary reopen.
const READ_WAIT: Duration = Duration::from_secs(2);

pub(in crate::host) struct Journal {
    directory: PathBuf,
    state: Mutex<Receipts>,
    changed: Condvar,
    retry: crossbeam_channel::Sender<()>,
}

/// Joins storage writes before the serving daemon can release its state claim.
pub(in crate::host) struct WriteRetry {
    stop: crossbeam_channel::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for WriteRetry {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
struct Receipts {
    running: BTreeMap<Uuid, TerminalId>,
    unwritten: BTreeMap<Uuid, Receipt>,
    missing: VecDeque<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    /// Absent once its file can no longer say which chat it was for.
    chat: Option<TerminalId>,
    result: Option<Result<(), String>>,
}

impl Receipt {
    /// Whether it says how its close ended. One still pending or damaged
    /// doesn't, and gives way to a copy that does.
    fn tells(&self) -> bool {
        self.chat.is_some() && self.result.is_some()
    }
}

pub(in crate::host) fn journal(host: &SharedHost) -> Result<Arc<Journal>, ProtocolError> {
    host.services()
        .background_chat_closes()
        .ok_or_else(|| storage_failed(&io::Error::other("its storage is unavailable")))
}

impl Journal {
    pub(in crate::host) fn start(
        directory: PathBuf,
        gate: Arc<ControlGate>,
    ) -> (Arc<Self>, WriteRetry) {
        let (retry, wake) = crossbeam_channel::bounded(1);
        let (stop, stopping) = crossbeam_channel::bounded(1);
        let journal = Arc::new(Self {
            directory,
            state: Mutex::default(),
            changed: Condvar::new(),
            retry,
        });
        let weak = Arc::downgrade(&journal);
        let mut pending = false;
        let worker = match service::spawn("chat-close-storage", WRITE_RETRY_INTERVAL, move || {
            if !pending {
                crossbeam_channel::select! {
                    recv(stopping) -> _ => return service::Next::Stop,
                    recv(wake) -> request => {
                        if request.is_err() {
                            return service::Next::Stop;
                        }
                    }
                }
            }
            if stopping.recv_timeout(WRITE_RETRY_INTERVAL).is_ok() {
                return service::Next::Stop;
            }
            let Some(journal) = weak.upgrade() else {
                return service::Next::Stop;
            };
            pending = gate
                .try_shared()
                .is_none_or(|_admission| journal.retry_unwritten());
            service::Next::Continue
        }) {
            Ok(worker) => Some(worker),
            Err(error) => {
                tracing::warn!(%error, "could not start chat close storage retries");
                None
            }
        };
        (journal, WriteRetry { stop, worker })
    }

    pub(in crate::host) fn begin(
        self: &Arc<Self>,
        host: &SharedHost,
        id: Uuid,
        session: Session,
        admission: OwnedShared,
        abandoned: impl FnOnce() -> bool,
    ) -> Result<(), ProtocolError> {
        if id.is_nil() {
            return Err(invalid(
                "A chat close receipt must have a nonempty identity",
            ));
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let existing = if let Some(receipt) = state.unwritten.get(&id) {
            Some(receipt.chat)
        } else {
            self.load(id)?.map(|receipt| receipt.chat)
        };
        if let Some(chat) = existing {
            return if chat.is_none_or(|chat| chat == session.id) {
                Ok(())
            } else {
                Err(invalid("This receipt belongs to a different chat close"))
            };
        }
        if state.missing.contains(&id) {
            return Err(invalid("A window already settled this close as unaccepted").not_admitted());
        }
        // When storage is back, one successful write frees an admission
        // without waiting for the background retry or an old receipt reader.
        if state.running.len() + state.unwritten.len() >= MAX_RUNNING
            && let Some((&id, receipt)) = state.unwritten.first_key_value()
            && Self::save_at(&self.directory, id, receipt).is_ok()
        {
            state.unwritten.remove(&id);
        }
        if state.running.len() + state.unwritten.len() >= MAX_RUNNING
            || state.running.values().any(|chat| *chat == session.id)
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "A chat close is already in progress. Wait for it to finish.",
                true,
            ));
        }

        // The next window can read a missing receipt as soon as the old
        // socket goes away. Check that socket under the same lock as the
        // read, before creating a receipt or doing any provider work.
        if abandoned() {
            return Err(invalid(
                "The window disconnected before the daemon accepted the chat close",
            )
            .not_admitted());
        }
        let chat = session.id;
        let receipt = Receipt {
            chat: Some(chat),
            result: None,
        };
        Self::publish_at(&self.directory, id, &receipt)?;
        // A published pending receipt cannot be reported as a failed admission.
        if let Err(error) = sync_directory(&self.directory) {
            tracing::warn!(%id, %error, "could not sync the pending chat close receipt");
        }
        // Capture the admitted resident attachment before the window is told
        // it can leave. No work subsequently follows a reused session ID.
        // One on its way to another account closes where it arrives. A close
        // refused above leaves its move alone.
        let moving = super::super::agent_execution::continuation::closed(host, session.id);
        let target = match moving {
            Some(_) => Ok(None),
            None => capture(host, &session),
        };
        state.running.insert(id, chat);
        self.changed.notify_all();

        let journal = Arc::clone(self);
        let host = Arc::clone(host);
        let worker = std::thread::Builder::new()
            .name("chat-pane-close".into())
            .spawn(move || {
                // Held until the receipt is written, so that the daemon can't
                // exit in between and lose how the close ended.
                let gate = admission.gate();
                let mut admission = Some(admission);
                let mut entered = None;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Some(moving) = moving else {
                        return stop(&host, &session, target?);
                    };
                    // The move needs the control gate this close was admitted
                    // at, so the close enters again after it.
                    admission = None;
                    let session = moving.settled()?.unwrap_or(session);
                    entered = gate.shared_or_exit();
                    if entered.is_none() {
                        return Err("The daemon closed before it closed this chat.".into());
                    }
                    let target = capture(&host, &session)?;
                    stop(&host, &session, target)
                }))
                .unwrap_or_else(|_| Err("The daemon failed while stopping the chat.".into()));
                journal.finish(id, chat, result);
                drop((admission, entered));
                crate::daemon::wake();
            });
        drop(state);
        if let Err(error) = worker {
            self.finish(
                id,
                chat,
                Err(format!("Could not start the chat close: {error}")),
            );
        }
        Ok(())
    }

    fn finish(&self, id: Uuid, chat: TerminalId, result: Result<(), String>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let receipt = Receipt {
            chat: Some(chat),
            result: Some(result),
        };
        if let Err(error) = Self::save_at(&self.directory, id, &receipt) {
            tracing::error!(%id, error = %error.message, "could not record a chat close outcome");
            state.unwritten.insert(id, receipt);
            let _ = self.retry.try_send(());
        }
        state.running.remove(&id);
        self.changed.notify_all();
    }

    fn retry_unwritten(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let before = state.unwritten.len();
        state
            .unwritten
            .retain(|id, receipt| Self::save_at(&self.directory, *id, receipt).is_err());
        if state.unwritten.len() != before {
            self.changed.notify_all();
        }
        !state.unwritten.is_empty()
    }

    pub(in crate::host) fn read(&self, id: Uuid) -> Result<ChatCloseOutcome, ProtocolError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = Instant::now() + READ_WAIT;
        loop {
            let pending = state.running.contains_key(&id);
            if !pending {
                if let Some(receipt) = state.unwritten.get(&id) {
                    let result = receipt
                        .result
                        .clone()
                        .expect("settled close has an outcome");
                    if Self::save_at(&self.directory, id, receipt).is_ok() {
                        state.unwritten.remove(&id);
                    }
                    return Ok(ChatCloseOutcome::Finished(result));
                }
                if let Some(receipt) = self.load(id)? {
                    let result = receipt
                        .result
                        .unwrap_or_else(|| Err(ChatCloseOutcome::INTERRUPTED.into()));
                    return Ok(ChatCloseOutcome::Finished(result));
                }
                if state.missing.contains(&id) {
                    return Ok(ChatCloseOutcome::Missing);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if pending {
                    return Ok(ChatCloseOutcome::Pending);
                }
                // A named window can read its copied receipt while the source
                // window is handing it off. Give that handoff time to arrive,
                // then settle the absence under the same lock as Begin.
                if state.missing.len() == ACKNOWLEDGED_LIMIT {
                    state.missing.pop_front();
                }
                state.missing.push_back(id);
                return Ok(ChatCloseOutcome::Missing);
            }
            (state, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    pub(in crate::host) fn acknowledge(&self, id: Uuid) -> Result<(), ProtocolError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.running.contains_key(&id) {
            return Err(invalid("The chat close is still pending"));
        }
        // Keep a bounded history for copies made by earlier windows that
        // could acknowledge before checking whether another copy needed it.
        let acknowledged = self.directory.join("acknowledged");
        let stored;
        let receipt = if let Some(receipt) = state.unwritten.get(&id) {
            Some(receipt)
        } else {
            stored = Self::load_at(&self.directory, id)?;
            if stored.as_ref().is_some_and(Receipt::tells) {
                stored.as_ref()
            } else if Self::load_at(&acknowledged, id)?.is_some() {
                // A previous attempt may have published the exact outcome
                // while leaving a pending active name. Finish its move.
                sync_directory(&acknowledged).map_err(|error| store_error(&acknowledged, error))?;
                None
            } else if stored.is_none() {
                return Ok(());
            } else {
                stored.as_ref()
            }
        };
        if let Some(receipt) = receipt {
            Self::save_at(&acknowledged, id, receipt)?;
        }
        match fs::remove_file(self.directory.join(id.to_string())) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(store_error(&self.directory, error)),
        }
        sync_directory(&self.directory).map_err(|error| store_error(&self.directory, error))?;
        state.unwritten.remove(&id);
        if let Err(error) = prune_acknowledged(&acknowledged) {
            tracing::warn!(%error, "could not trim acknowledged chat close outcomes");
        }
        Ok(())
    }

    fn load(&self, id: Uuid) -> Result<Option<Receipt>, ProtocolError> {
        let active = Self::load_at(&self.directory, id)?;
        if active.as_ref().is_some_and(Receipt::tells) {
            return Ok(active);
        }
        // A still-present pending or damaged name must not shadow a durable
        // outcome after an acknowledgement was interrupted during removal.
        Ok(Self::load_at(&self.directory.join("acknowledged"), id)?.or(active))
    }

    /// A receipt that is no receipt reads the same however often it is asked
    /// for, so it settles the close, as one whose outcome isn't known.
    fn load_at(directory: &Path, id: Uuid) -> Result<Option<Receipt>, ProtocolError> {
        let file = match fs::File::open(directory.join(id.to_string())) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(store_error(directory, error)),
        };
        match serde_json::from_reader(file) {
            Ok(receipt) => Ok(Some(receipt)),
            Err(error) if error.is_io() => Err(store_error(directory, error)),
            Err(error) => {
                tracing::error!(%id, %error, "a chat close receipt is damaged");
                Ok(Some(Receipt {
                    chat: None,
                    result: Some(Err(ChatCloseOutcome::UNREADABLE.into())),
                }))
            }
        }
    }

    fn save_at(directory: &Path, id: Uuid, receipt: &Receipt) -> Result<(), ProtocolError> {
        Self::publish_at(directory, id, receipt)?;
        sync_directory(directory).map_err(|error| store_error(directory, error))
    }

    fn publish_at(directory: &Path, id: Uuid, receipt: &Receipt) -> Result<(), ProtocolError> {
        let parent = directory.parent();
        match fs::create_dir(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            // It is the parent that doesn't take it.
            Err(error) => return Err(store_error(parent.unwrap_or(directory), error)),
        }
        // Also sync a directory that a previous attempt may have created
        // before its parent could be synced.
        if let Some(parent) = parent {
            sync_directory(parent).map_err(|error| store_error(parent, error))?;
        }
        let write = || -> io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(directory)?;
            serde_json::to_writer(file.as_file_mut(), receipt)?;
            file.as_file().sync_all()?;
            file.persist(directory.join(id.to_string()))?;
            Ok(())
        };
        write().map_err(|error| store_error(directory, error))
    }
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    fs::File::open(directory)?.sync_all()
}

fn prune_acknowledged(directory: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| Uuid::parse_str(name).is_ok())
        {
            files.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    let excess = files.len().saturating_sub(ACKNOWLEDGED_LIMIT);
    if excess > 0 {
        files.sort_unstable();
        for (_, path) in files.into_iter().take(excess) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn invalid(message: &str) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// Why the receipts in `directory` can't be used. Storage that is full or
/// busy may take the next try. Storage that may not be used stays so until
/// someone changes that, so it says where.
fn store_error(directory: &Path, error: impl Into<io::Error>) -> ProtocolError {
    let error = error.into();
    let folder = directory.display();
    let message = match error.kind() {
        io::ErrorKind::PermissionDenied => format!(
            "Cagents isn't allowed to use {folder}, where it records which chats it stopped. Check that folder's permissions. ({error})"
        ),
        io::ErrorKind::ReadOnlyFilesystem => format!(
            "Cagents records which chats it stopped in {folder}, and that disk is read-only. Make it writable, then try again. ({error})"
        ),
        _ => return storage_failed(&error),
    };
    ProtocolError::new(ProtocolErrorCode::Internal, message, false)
}

fn storage_failed(error: &io::Error) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::Internal,
        format!("Cagents couldn't use its record of which chats it stopped: {error}"),
        true,
    )
}

fn capture(host: &SharedHost, source: &Session) -> Result<Option<CloseTarget>, String> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.chat_spawning.contains_key(&source.id) || state.chat_handoffs.contains_key(&source.id)
    {
        return Err(
            "The conversation is changing. Wait for it to finish before closing it.".into(),
        );
    }
    let Some(record) = state.chats.get(&source.id) else {
        return Ok(None);
    };
    if record.session() != *source && record.current_session() != *source {
        return Err("The hosted chat changed before close. Its replacement was kept.".into());
    }
    CloseTarget::capture(&state, record)
        .map(Some)
        .map_err(|error| error.message)
}

fn stop(host: &SharedHost, source: &Session, target: Option<CloseTarget>) -> Result<(), String> {
    let retired_source = target
        .as_ref()
        .map_or(source, |target| &target.source)
        .clone();
    let was_resident = target.is_some();
    if let Some(target) = target {
        close_captured(host, target).map_err(|error| error.message)?;
    }

    // The ordinary close ends the resident actor and its pair. A reopened
    // but unused managed chat may still have an agent bound to that stopped
    // process. Explicitly closing its pane retires that agent as well.
    let agent_remains = match super::super::agent_execution::registry(host) {
        Ok(registry) => registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(source.id)?
            .is_some_and(|agent| {
                !agent.closed
                    && matches!(&agent.session, Some(HostedSession::Chat(bound))
                        if same_chat_process(bound, &retired_source))
            }),
        Err(_) => false,
    };
    let may_be_retained = source.terminal.is_some()
        || source.owned_codex_listener.is_some()
        || source.native_continuity.retains_provider();
    if agent_remains || (!was_resident && may_be_retained) {
        close_retained_from_pane(host, &retired_source)?;
    }
    super::super::agent_execution::continuation::closed_for_good(host, source.id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        chat::{
            Command, Launch,
            protocol::{Adapter, ProcessSpec, Step},
            runtime::{self, Handle},
        },
        control::ControlClient,
        host::{
            chat::Record,
            client::serve_fixture_user,
            state::{ClientId, HostLock, HostState},
        },
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe},
        terminal_ipc::ClientRequest,
    };
    use std::{os::unix::net::UnixStream, thread};

    fn host(root: &std::path::Path) -> (SharedHost, Session, WriteRetry) {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("chat-close"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let state = HostState::new(proof.clone());
        let (journal, retry) =
            Journal::start(root.join("receipts"), Arc::clone(&state.control_gate));
        state.services.set_background_chat_closes(Some(journal));
        let source = Session {
            id: TerminalId::new(),
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: Launch {
                provider: Provider::Omp,
                recipe: LaunchRecipe {
                    program: "/bin/cat".into(),
                    arguments: Vec::new(),
                    working_directory: root.to_path_buf(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
        };
        (Arc::new(HostLock::new(state)), source, retry)
    }

    fn install(host: &SharedHost, session: Session, handle: Handle) {
        host.lock().unwrap().chats.insert(session.id, {
            let __exec_instance = Uuid::new_v4();
            let __session = session;
            let __handle = handle;
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                Default::default(),
                Default::default(),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
    }

    fn connect(host: &SharedHost, id: ClientId) -> (ControlClient, thread::JoinHandle<()>) {
        let (client, server) = UnixStream::pair().unwrap();
        let host = Arc::clone(host);
        let server = thread::spawn(move || serve_fixture_user(server, id, host));
        (ControlClient::from_stream(client).unwrap(), server)
    }

    #[test]
    fn accepted_close_outlives_the_submitter_and_repeated_receipt() {
        struct Blocked {
            entered: crossbeam_channel::Sender<()>,
            release: crossbeam_channel::Receiver<()>,
        }
        impl Adapter for Blocked {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step::default())
            }

            fn command(&mut self, _: Command) -> Result<Step, String> {
                self.entered.send(()).map_err(|error| error.to_string())?;
                self.release
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|error| error.to_string())?;
                Ok(Step::default())
            }

            fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
                Ok(Step::default())
            }
        }

        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let spec = ProcessSpec::from(&source.launch.recipe);
        let mut initial = Step::default();
        let store = runtime::preflight(&spec, &mut initial).unwrap();
        let (entered, pending) = crossbeam_channel::bounded(1);
        let (release, released) = crossbeam_channel::bounded(1);
        let actor = Handle::start(
            spec,
            Box::new(Blocked {
                entered,
                release: released,
            }),
            initial,
            store,
            None,
            |_| {},
        )
        .unwrap();
        install(&host, source.clone(), actor.clone());
        let command = thread::spawn(move || actor.command(Command::Interrupt));
        pending.recv_timeout(Duration::from_secs(2)).unwrap();

        let receipt = Uuid::new_v4();
        let (mut first, server) = connect(&host, 1);
        first.begin_chat_close(receipt, source.clone()).unwrap();
        drop(first);
        server.join().unwrap();

        let (mut next, server) = connect(&host, 2);
        assert_eq!(
            next.read_chat_close(receipt).unwrap(),
            ChatCloseOutcome::Pending
        );
        assert!(next.acknowledge_chat_close(receipt).is_err());
        next.begin_chat_close(receipt, source.clone()).unwrap();
        assert!(host.lock().unwrap().control_gate.try_exclusive().is_none());
        release.send(()).unwrap();
        let _ = command.join().unwrap();

        assert_eq!(
            next.read_chat_close(receipt).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
        // The original close may be retried after a lost acknowledgement.
        // A completed receipt still answers without following the new owner.
        install(&host, source.clone(), Handle::fixture_waiting_remote());
        next.begin_chat_close(receipt, source.clone()).unwrap();
        assert_eq!(
            next.read_chat_close(receipt).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
        next.acknowledge_chat_close(receipt).unwrap();
        assert_eq!(
            next.read_chat_close(receipt).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
        assert!(
            !root
                .path()
                .join("receipts")
                .join(receipt.to_string())
                .exists()
        );
        drop(next);
        server.join().unwrap();
    }

    #[test]
    fn a_full_unwritten_queue_recovers_without_any_receipt_reader() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let journal = journal(&host).unwrap();
        let pending = (0..MAX_RUNNING)
            .map(|_| (Uuid::new_v4(), TerminalId::new()))
            .collect::<Vec<_>>();
        for &(id, chat) in &pending {
            let receipt = Receipt {
                chat: Some(chat),
                result: None,
            };
            Journal::save_at(&journal.directory, id, &receipt).unwrap();
            journal.state.lock().unwrap().running.insert(id, chat);
        }

        let displaced = root.path().join("displaced");
        fs::rename(&journal.directory, &displaced).unwrap();
        fs::write(&journal.directory, "").unwrap();
        for &(id, chat) in &pending {
            journal.finish(id, chat, Ok(()));
        }
        let state = journal.state.lock().unwrap();
        assert!(state.running.is_empty());
        assert_eq!(state.unwritten.len(), MAX_RUNNING);
        fs::remove_file(&journal.directory).unwrap();
        fs::rename(displaced, &journal.directory).unwrap();

        let (state, _) = journal
            .changed
            .wait_timeout_while(state, WRITE_RETRY_INTERVAL * 3, |state| {
                !state.unwritten.is_empty()
            })
            .unwrap();
        assert!(state.unwritten.is_empty());
        drop(state);

        let fresh = Uuid::new_v4();
        let (mut client, server) = connect(&host, 1);
        client.begin_chat_close(fresh, source).unwrap();
        assert_eq!(
            client.read_chat_close(fresh).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
        drop(client);
        server.join().unwrap();

        // A successor can read the actual persisted results. Reading from the
        // first journal could repair unwritten receipts and mask a regression.
        let (next, _, _next_retry) = self::host(root.path());
        let next = self::journal(&next).unwrap();
        for (id, chat) in pending {
            let saved = next.load(id).unwrap().unwrap();
            assert_eq!(saved.chat, Some(chat));
            assert_eq!(saved.result, Some(Ok(())));
        }
    }

    #[test]
    fn repeating_an_interrupted_acknowledgement_keeps_the_finished_outcome() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let journal = journal(&host).unwrap();
        let id = Uuid::new_v4();
        Journal::save_at(
            &journal.directory,
            id,
            &Receipt {
                chat: Some(source.id),
                result: None,
            },
        )
        .unwrap();
        Journal::save_at(
            &journal.directory.join("acknowledged"),
            id,
            &Receipt {
                chat: Some(source.id),
                result: Some(Ok(())),
            },
        )
        .unwrap();

        journal.acknowledge(id).unwrap();
        journal.acknowledge(id).unwrap();
        assert!(!journal.directory.join(id.to_string()).exists());
        assert_eq!(
            journal.read(id).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
    }

    /// A damaged receipt settles its close, saying that nobody knows how it
    /// went, rather than failing every read of it for ever.
    #[test]
    fn a_damaged_receipt_settles_its_close_as_unknown() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let journal = journal(&host).unwrap();
        fs::create_dir(&journal.directory).unwrap();
        for damaged in ["", "{\"chat\":", "null"] {
            let id = Uuid::new_v4();
            let path = journal.directory.join(id.to_string());
            fs::write(&path, damaged).unwrap();
            let unknown = ChatCloseOutcome::Finished(Err(ChatCloseOutcome::UNREADABLE.into()));

            assert_eq!(journal.read(id).unwrap(), unknown, "{damaged:?}");
            journal.acknowledge(id).unwrap();
            assert!(!path.exists(), "{damaged:?}");
            journal.acknowledge(id).unwrap();
            assert_eq!(journal.read(id).unwrap(), unknown, "{damaged:?}");
        }

        // The person can still have the chat stopped, under a new receipt.
        let again = Uuid::new_v4();
        let (mut client, server) = connect(&host, 1);
        client.begin_chat_close(again, source).unwrap();
        assert_eq!(
            client.read_chat_close(again).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
        drop(client);
        server.join().unwrap();
    }

    /// An acknowledgement cut short leaves the outcome beside the active
    /// name. Damage to that name neither hides nor replaces the outcome.
    #[test]
    fn a_damaged_receipt_gives_way_to_its_intact_copy() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let journal = journal(&host).unwrap();
        let id = Uuid::new_v4();
        let finished = Receipt {
            chat: Some(source.id),
            result: Some(Ok(())),
        };
        Journal::save_at(&journal.directory, id, &finished).unwrap();
        Journal::save_at(&journal.directory.join("acknowledged"), id, &finished).unwrap();
        let active = journal.directory.join(id.to_string());
        fs::write(&active, "").unwrap();

        let stopped = ChatCloseOutcome::Finished(Ok(()));
        assert_eq!(journal.read(id).unwrap(), stopped);
        journal.acknowledge(id).unwrap();
        assert!(!active.exists());
        assert_eq!(journal.read(id).unwrap(), stopped);
    }

    /// Only storage that can work again by itself is worth another try. What
    /// the person has to put right names the folder and what is wrong.
    #[test]
    fn storage_cagents_may_not_use_is_not_worth_another_try() {
        let folder = Path::new("/state/chat-closes");
        for (kind, said) in [
            (io::ErrorKind::PermissionDenied, Some("permissions")),
            (io::ErrorKind::ReadOnlyFilesystem, Some("read-only")),
            (io::ErrorKind::StorageFull, None),
            (io::ErrorKind::Interrupted, None),
        ] {
            let error = store_error(folder, io::Error::new(kind, "why"));
            assert_eq!(error.retryable, said.is_none(), "{kind:?}");
            if let Some(said) = said {
                assert!(error.message.contains(said), "{}", error.message);
                assert!(
                    error.message.contains("/state/chat-closes"),
                    "{}",
                    error.message
                );
                assert_eq!(
                    error.message.contains("isn't allowed"),
                    kind == io::ErrorKind::PermissionDenied
                );
            }
        }
    }

    #[test]
    fn a_missing_read_and_a_disconnected_submitter_each_fence_a_late_close() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let journal = journal(&host).unwrap();
        let receipt = Uuid::new_v4();
        let gate = Arc::clone(&host.lock().unwrap().control_gate);
        let shared = gate.shared();

        assert_eq!(journal.read(receipt).unwrap(), ChatCloseOutcome::Missing);
        assert!(
            journal
                .begin(
                    &host,
                    receipt,
                    source.clone(),
                    shared.retain(Arc::clone(&gate)),
                    || false
                )
                .is_err()
        );
        assert_eq!(journal.read(receipt).unwrap(), ChatCloseOutcome::Missing);

        let abandoned = Uuid::new_v4();
        assert!(
            journal
                .begin(
                    &host,
                    abandoned,
                    source,
                    shared.retain(Arc::clone(&gate)),
                    || true
                )
                .is_err()
        );
        assert!(journal.load(abandoned).unwrap().is_none());
    }

    #[test]
    fn a_close_does_not_report_success_while_another_client_starts_the_chat() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        host.lock()
            .unwrap()
            .chat_spawning
            .insert(source.id, source.clone());

        let receipt = Uuid::new_v4();
        let (mut client, server) = connect(&host, 1);
        client.begin_chat_close(receipt, source.clone()).unwrap();
        assert!(matches!(
            client.read_chat_close(receipt).unwrap(),
            ChatCloseOutcome::Finished(Err(reason)) if reason.contains("conversation is changing")
        ));
        assert!(host.lock().unwrap().chat_spawning.contains_key(&source.id));
        drop(client);
        server.join().unwrap();
    }

    /// Closing a chat is the person's Stop. A window that only stops showing
    /// it, or whose process ends without that, is none.
    #[test]
    fn a_chat_the_person_closed_is_stopped() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let (chats, _writer) =
            crate::host::unfinished::Handle::at(&root.path().join("chats.sqlite3")).unwrap();
        host.services().set_unfinished(Some(chats));
        let registry =
            crate::host::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
        let halted = || crate::host::unfinished::is_halted(&host, &registry, source.id).unwrap();
        let (handle, _) =
            crate::host::chat::tests::direct_completion_actor("exec /bin/cat", root.path(), |_| {});
        install(&host, source.clone(), handle);

        let (mut client, server) = connect(&host, 1);
        let window = 2;
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .stream()
            .subscribers
            .insert(window, true);
        let detach = ClientRequest::ChatDetach { chat_id: source.id };
        crate::host::chat::process(&host, window, detach).unwrap();
        assert_eq!(halted(), Some(false));
        client.close_chat(source.clone()).unwrap();
        assert_eq!(halted(), Some(false));

        let receipt = Uuid::new_v4();
        client.begin_chat_close(receipt, source.clone()).unwrap();
        assert_eq!(
            client.read_chat_close(receipt).unwrap(),
            ChatCloseOutcome::Finished(Ok(()))
        );
        assert_eq!(halted(), Some(true));
        drop(client);
        server.join().unwrap();
    }

    /// What a chat was asked and said goes when its pane closes, hosted or
    /// not, and stays while a close is refused.
    #[test]
    fn a_closed_chats_lines_go_with_it() {
        let root = tempfile::tempdir().unwrap();
        let (host, source, _retry) = host(root.path());
        let (record, _writer) =
            crate::host::unfinished::Handle::at(&root.path().join("chats.sqlite3")).unwrap();
        host.services().set_unfinished(Some(record.clone()));
        record.latest(
            source.id,
            &crate::chat::latest::Latest {
                asked: "Rank the results".into(),
                started_at: Some(1),
                ..Default::default()
            },
        );
        let kept = || record.latest_since(Default::default()).chats.len();
        let (mut client, server) = connect(&host, 1);
        let mut close = || {
            let receipt = Uuid::new_v4();
            client.begin_chat_close(receipt, source.clone()).unwrap();
            client.read_chat_close(receipt).unwrap()
        };
        host.lock()
            .unwrap()
            .chat_spawning
            .insert(source.id, source.clone());
        assert!(matches!(close(), ChatCloseOutcome::Finished(Err(_))));
        assert_eq!(kept(), 1);
        host.lock().unwrap().chat_spawning.remove(&source.id);
        assert_eq!(close(), ChatCloseOutcome::Finished(Ok(())));
        assert_eq!(kept(), 0);
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn an_exact_source_refusal_can_be_read_after_the_daemon_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let (original, mut source, _original_retry) = host(root.path());
        install(&original, source.clone(), Handle::fixture_waiting_remote());
        source.launch.session_id = Some("a different provider conversation".into());
        let receipt = Uuid::new_v4();
        let (mut first, server) = connect(&original, 1);
        first.begin_chat_close(receipt, source.clone()).unwrap();
        drop(first);
        server.join().unwrap();
        let expected = journal(&original).unwrap().read(receipt).unwrap();
        assert!(matches!(&expected, ChatCloseOutcome::Finished(Err(reason))
            if reason.contains("hosted chat changed")));
        assert!(original.lock().unwrap().chats.contains_key(&source.id));

        let (successor, _, _successor_retry) = host(root.path());
        let (mut next, server) = connect(&successor, 2);
        assert_eq!(next.read_chat_close(receipt).unwrap(), expected);
        assert_eq!(next.read_chat_close(receipt).unwrap(), expected);
        next.acknowledge_chat_close(receipt).unwrap();
        next.acknowledge_chat_close(receipt).unwrap();
        assert_eq!(next.read_chat_close(receipt).unwrap(), expected);
        drop(next);
        server.join().unwrap();

        let (other, _, _other_retry) = host(root.path());
        assert_eq!(journal(&other).unwrap().read(receipt).unwrap(), expected);
    }
}
