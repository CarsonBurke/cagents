//! Window custody of the producer's existing recovery authority. No new
//! reservation, reconstructed filesystem operation, or Drop I/O occurs here.
use crate::recovery_authority::RecoveryAuthority;
use cosmic::iced::Task;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub type Shared = Arc<Mutex<State>>;

#[derive(Default)]
pub struct State {
    /// In the order they were asked for, which is the order they run in.
    operations: BTreeMap<u64, PendingOperation>,
    next_operation: u64,
    /// Told whenever an operation ends, for those waiting on it.
    ended: Arc<tokio::sync::Notify>,
    authority: Option<RecoveryAuthority>,
    scopes: BTreeSet<PathBuf>,
    unknown_scope: bool,
    pending: Option<RetryReceipt>,
    message: &'static str,
    /// The failing step's own words, beneath the message.
    detail: String,
    close_blocked: bool,
}

/// How many operations may run at once, each holding its own directories open.
const MAX_RUNNING: usize = 32;

const UNFINISHED: &str = "A file change didn't finish.";

/// What the window has to say about its file changes; see [`State::notice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A change left files behind that only another try puts right.
    Recovery {
        message: &'static str,
        detail: String,
        authority: RecoveryAuthority,
        retrying: bool,
    },
    /// A change under `checkout` ended without saying how.
    Unknown { checkout: PathBuf },
    /// A change still being made holds up a close.
    Finishing,
}

struct PendingOperation {
    scope: PathBuf,
    started: bool,
    interrupted: bool,
    // An unknown worker retains the SAME original read root, not a pathname
    // recapture. This clone adds no descriptor and grants no cleanup action.
    _root: Arc<crate::fs_safety::Root>,
}

/// The window installs this plain custody record before returning a lazy Task.
/// The actual blocking worker keeps it through typed result retention. Drop
/// only records interruption; it cannot discard an unknown filesystem result.
pub struct OperationTicket {
    state: Shared,
    id: Option<u64>,
}
/// Upper bound on distinct checkout roots recorded for save recovery.
pub const MAX_CHECKOUT_ROOTS: usize = 256;

const TOO_MANY_CHECKOUT_ROOTS_MESSAGE: &str =
    "Too many known checkout roots to safely place file recovery; no save was started.";

/// Collects the deduplicated set of checkout roots known to an editor host so
/// save recovery can verify placement without exceeding [`MAX_CHECKOUT_ROOTS`].
#[derive(Default)]
pub struct CheckoutCensus {
    paths: BTreeSet<PathBuf>,
}

impl CheckoutCensus {
    pub fn add_path(&mut self, path: PathBuf) {
        self.paths.insert(path);
    }

    pub fn add_projects(&mut self, projects: &[crate::sidebar::SidebarProject]) {
        for project in projects {
            self.paths.insert(project.repository.clone());
            for worktree in &project.worktrees {
                self.paths.insert(worktree.path.clone());
            }
        }
    }

    pub fn add_repository(&mut self, runtime: &crate::repository_widget::RepositoryRuntime) {
        self.paths.insert(runtime.descriptor.worktree.clone());
        if let Some(root) = runtime.retained_editor_root() {
            self.paths.insert(root.path().to_owned());
        }
    }

    pub fn finish(self) -> Result<Vec<PathBuf>, String> {
        if self.paths.len() > MAX_CHECKOUT_ROOTS {
            return Err(TOO_MANY_CHECKOUT_ROOTS_MESSAGE.into());
        }
        Ok(self.paths.into_iter().collect())
    }
}

pub fn retain_shared(shared: &Shared, scope: Option<PathBuf>, authority: RecoveryAuthority) {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(scope, authority);
}

pub fn is_pending_shared(shared: &Shared) -> bool {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_pending()
}

/// Checks whether file operations or recovery still block closing the window,
/// and if so marks that a close was attempted so the recovery strip explains
/// why the window is waiting instead of flashing on routine saves.
pub fn note_close_blocked_shared(shared: &Shared) -> bool {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_close_blocked()
}

pub fn retain_repository_action(
    shared: &Shared,
    action: &crate::repository_widget::RepositoryAction,
) {
    if let Some(authority) = action.recovery_authority() {
        retain_shared(
            shared,
            action.recovery_scope().map(Path::to_owned),
            authority.clone(),
        );
    }
}

/// Readies a repository pane's save recovery. A device pane's save is held to
/// the file by the device and leaves no recovery copy on this computer, so its
/// device paths are neither counted nor taken into custody here.
pub fn prepare_repository_save(
    shared: &Shared,
    runtime: &mut crate::repository_widget::RepositoryRuntime,
    census: impl FnOnce() -> Result<Vec<PathBuf>, String>,
) -> Result<bool, String> {
    if runtime.files_on_device() {
        return Ok(true);
    }
    let paths = census()?;
    Ok(runtime.configure_save_recovery(shared.clone(), paths))
}

/// Takes a place among the file changes in `scope`, which run one at a time:
/// [`OperationTicket::turn`] waits for the earlier ones. Refused while an
/// earlier change there needs the person.
pub fn begin_operation(
    state: &Shared,
    scope: PathBuf,
    root: Arc<crate::fs_safety::Root>,
) -> Result<OperationTicket, String> {
    let mut store = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    store.admit(&scope)?;
    let id = store.next_operation;
    store.next_operation += 1;
    store.operations.insert(
        id,
        PendingOperation {
            scope,
            started: false,
            interrupted: false,
            _root: root,
        },
    );
    Ok(OperationTicket {
        state: state.clone(),
        id: Some(id),
    })
}
impl OperationTicket {
    /// Waits until no earlier operation runs in this scope. Fails when one of
    /// them left something for the person to resolve first.
    pub(crate) async fn turn(&self) -> Result<(), String> {
        let ended = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ended
            .clone();
        loop {
            // Listening before looking, so an end in between isn't missed.
            let next = ended.notified();
            if self.is_next()? {
                return Ok(());
            }
            next.await;
        }
    }
    fn is_next(&self) -> Result<bool, String> {
        let Some(id) = self.id else {
            return Ok(true);
        };
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = state.operations.get(&id) else {
            return Ok(true);
        };
        state.admit(&operation.scope)?;
        let earlier = || state.operations.range(..id).map(|(_, earlier)| earlier);
        Ok(earlier().count() < MAX_RUNNING
            && earlier().all(|earlier| earlier.scope != operation.scope))
    }
    pub(crate) fn start(&self) {
        if let Some(id) = self.id {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(operation) = state.operations.get_mut(&id) {
                operation.started = true;
            }
        }
    }
    pub(crate) fn finish(mut self, authority: Option<RecoveryAuthority>) {
        let Some(id) = self.id.take() else {
            return;
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(operation) = state.operations.remove(&id)
            && let Some(authority) = authority
        {
            state.retain(Some(operation.scope), authority);
        }
        state.ended.notify_waiters();
        if !state.is_pending() {
            state.close_blocked = false;
        }
    }
}
impl Drop for OperationTicket {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(operation) = state.operations.get_mut(&id) {
            if operation.started {
                operation.interrupted = true;
            } else {
                state.operations.remove(&id);
            }
        }
        state.ended.notify_waiters();
        if !state.is_pending() {
            state.close_blocked = false;
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Retry(RecoveryAuthority),
    Finished {
        receipt: RetryReceipt,
        result: Result<(), String>,
    },
}

#[derive(Debug, Clone)]
pub struct RetryReceipt {
    authority: RecoveryAuthority,
    done: Arc<AtomicBool>,
}
struct RetryGuard(Arc<AtomicBool>);
impl Drop for RetryGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl State {
    fn retry_running(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|receipt| !receipt.done.load(Ordering::Acquire))
    }
    /// Call before logical routing, including stale or missing pane returns.
    pub fn retain(&mut self, scope: Option<PathBuf>, authority: RecoveryAuthority) {
        if authority.is_resolved() {
            return;
        }
        if !self.authority_pending() {
            self.authority = None;
            self.scopes.clear();
            self.unknown_scope = false;
        }
        self.authority = Some(match self.authority.take() {
            Some(existing) => existing.combine(authority),
            None => authority,
        });
        match scope {
            Some(scope) if self.scopes.len() < 32 || self.scopes.contains(&scope) => {
                self.scopes.insert(scope);
            }
            _ => self.unknown_scope = true,
        }
        self.message = UNFINISHED;
        self.detail = self.authority.as_ref().unwrap().description().to_owned();
    }
    fn authority_pending(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(|authority| !authority.is_resolved())
    }
    pub fn is_pending(&self) -> bool {
        self.authority_pending() || !self.operations.is_empty()
    }
    /// Marks that closing was blocked while operations or recovery are still
    /// pending, returning whether closing is blocked.
    pub fn note_close_blocked(&mut self) -> bool {
        if self.is_pending() {
            self.close_blocked = true;
            true
        } else {
            self.close_blocked = false;
            false
        }
    }
    /// Whether an earlier change in `scope` needs the person before another
    /// can be made. One still running doesn't: the next waits for it.
    pub fn blocks(&self, scope: &Path) -> bool {
        (self.authority_pending() && (self.unknown_scope || self.scopes.contains(scope)))
            || self
                .operations
                .values()
                .any(|operation| operation.interrupted && operation.scope == scope)
    }
    fn admit(&self, scope: &Path) -> Result<(), String> {
        // Interrupted operations never end, so behind a full set of them
        // nothing would get its turn.
        let interrupted = self
            .operations
            .values()
            .filter(|operation| operation.interrupted)
            .count();
        if interrupted >= MAX_RUNNING || self.blocks(scope) {
            return Err(
                "Resolve or finish earlier file operations before changing files in this worktree."
                    .into(),
            );
        }
        Ok(())
    }
    pub fn update(&mut self, action: Action) -> Task<Action> {
        match action {
            Action::Retry(authority) => {
                if self.authority.as_ref() != Some(&authority)
                    || self.retry_running()
                    || authority.is_resolved()
                {
                    return Task::none();
                }
                let receipt = RetryReceipt {
                    authority,
                    done: Arc::new(AtomicBool::new(false)),
                };
                let guard = RetryGuard(receipt.done.clone());
                self.pending = Some(receipt.clone());
                cosmic::task::future(async move {
                    let worker = receipt.authority.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let _guard = guard;
                        worker.retry()
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                    Action::Finished { receipt, result }
                })
            }
            Action::Finished { receipt, result } => {
                if !self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| Arc::ptr_eq(&pending.done, &receipt.done))
                {
                    return Task::none();
                }
                self.pending = None;
                if !self.authority_pending() {
                    self.authority = None;
                    self.scopes.clear();
                    self.unknown_scope = false;
                    self.detail.clear();
                    if self.operations.is_empty() {
                        self.close_blocked = false;
                    }
                } else {
                    (self.message, self.detail) = match result {
                        Ok(()) => (
                            "Another file change didn't finish.",
                            self.authority
                                .as_ref()
                                .map(|authority| authority.description().to_owned())
                                .unwrap_or_default(),
                        ),
                        Err(error) => (
                            "That file change still can't be finished. The original files were kept.",
                            error.chars().take(4096).collect(),
                        ),
                    };
                }
                Task::none()
            }
        }
    }
    /// What the window says while file changes keep it open: recovery that
    /// waits on the person, an interrupted change whose result is unknown, or
    /// one still being made after a close was attempted. Routine saves that
    /// finish normally say nothing, so they never reflow the window.
    pub fn notice(&self) -> Option<Notice> {
        if self.authority_pending() {
            return Some(Notice::Recovery {
                message: self.message,
                detail: self.detail.clone(),
                authority: self.authority.clone()?,
                retrying: self.retry_running(),
            });
        }
        if let Some(operation) = self
            .operations
            .values()
            .find(|operation| operation.interrupted)
        {
            return Some(Notice::Unknown {
                checkout: operation.scope.clone(),
            });
        }
        (!self.operations.is_empty() && self.close_blocked).then_some(Notice::Finishing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery_authority::RecoverySlot;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    fn leaf(ready: Arc<AtomicBool>) -> RecoveryAuthority {
        RecoverySlot::reserve()
            .unwrap()
            .retain("original fixture".into(), move || {
                if ready.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err("original artifact remains".into())
                }
            })
    }
    async fn finish(state: &mut State, task: Task<Action>) {
        use cosmic::iced::futures::StreamExt;
        if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
            while let Some(cosmic::iced::runtime::Action::Output(action)) = stream.next().await {
                drop(state.update(action));
            }
        }
    }
    #[test]
    fn window_custody_precedes_effects_and_typed_result_delivery() {
        let state = Arc::new(Mutex::new(State::default()));
        let directory = tempfile::tempdir().unwrap();
        let root = Arc::new(crate::fs_safety::Root::open(directory.path()).unwrap());
        let ticket = begin_operation(&state, "/a".into(), root.clone()).unwrap();
        assert!(state.lock().unwrap().is_pending());
        drop(ticket);
        assert!(!state.lock().unwrap().is_pending());
        let ticket = begin_operation(&state, "/a".into(), root.clone()).unwrap();
        ticket.start();
        let ready = Arc::new(AtomicBool::new(false));
        let authority = leaf(ready);
        ticket.finish(Some(authority.clone()));
        // No message was delivered. The exact original is already in custody.
        assert_eq!(state.lock().unwrap().authority.as_ref(), Some(&authority));
        assert!(state.lock().unwrap().blocks(Path::new("/a")));
        let interrupted = begin_operation(&state, "/b".into(), root.clone()).unwrap();
        interrupted.start();
        drop(interrupted);
        assert!(state.lock().unwrap().blocks(Path::new("/b")));
    }
    #[tokio::test]
    async fn recovery_retains_old_receipt_when_new_completion_arrives_during_retry() {
        let a_ready = Arc::new(AtomicBool::new(false));
        let a = leaf(a_ready.clone());
        let b_ready = Arc::new(AtomicBool::new(false));
        let b = leaf(b_ready.clone());
        let mut state = State::default();
        state.retain(Some("/a".into()), a.clone());
        let task = state.update(Action::Retry(a.clone()));
        state.retain(Some("/b".into()), b.clone());
        a_ready.store(true, Ordering::Release);
        finish(&mut state, task).await;
        assert!(a.is_resolved());
        assert!(!b.is_resolved());
        assert!(state.blocks(Path::new("/b")));
        b_ready.store(true, Ordering::Release);
        let task = state.update(Action::Retry(state.authority.clone().unwrap()));
        finish(&mut state, task).await;
        assert!(!state.is_pending());
    }
    #[tokio::test]
    async fn dropping_unpolled_retry_keeps_custody_and_allows_an_explicit_new_attempt() {
        let ready = Arc::new(AtomicBool::new(true));
        let authority = leaf(ready);
        let mut state = State::default();
        state.retain(None, authority.clone());
        let task = state.update(Action::Retry(authority.clone()));
        assert!(state.retry_running());
        drop(task);
        assert!(!state.retry_running());
        assert!(state.is_pending());
        let task = state.update(Action::Retry(authority));
        finish(&mut state, task).await;
        assert!(!state.is_pending());
    }
    #[tokio::test]
    async fn failed_retry_keeps_original_and_unknown_scope_blocks_all_until_resolution() {
        let ready = Arc::new(AtomicBool::new(false));
        let authority = leaf(ready.clone());
        let mut state = State::default();
        state.retain(None, authority.clone());
        let task = state.update(Action::Retry(authority.clone()));
        finish(&mut state, task).await;
        assert!(state.blocks(Path::new("/unrelated")));
        assert!(!authority.is_resolved());
        let Some(Notice::Recovery {
            message,
            detail,
            retrying: false,
            ..
        }) = state.notice()
        else {
            panic!("a failed try still offers another: {:?}", state.notice());
        };
        assert!(message.contains("original files were kept"), "{message}");
        assert_eq!(detail, "original artifact remains");
        ready.store(true, Ordering::Release);
        let task = state.update(Action::Retry(authority.clone()));
        finish(&mut state, task).await;
        assert!(!state.is_pending());
    }
    #[test]
    fn checkout_census_deduplicates_and_enforces_root_limit() {
        let mut census = CheckoutCensus::default();
        census.add_path(PathBuf::from("/repo/a"));
        census.add_path(PathBuf::from("/repo/a"));
        assert_eq!(census.finish().unwrap(), vec![PathBuf::from("/repo/a")]);

        let mut capped = CheckoutCensus::default();
        for index in 0..MAX_CHECKOUT_ROOTS {
            capped.add_path(PathBuf::from(format!("/repo/{index}")));
        }
        assert_eq!(capped.finish().unwrap().len(), MAX_CHECKOUT_ROOTS);

        let mut overflow = CheckoutCensus::default();
        for index in 0..=MAX_CHECKOUT_ROOTS {
            overflow.add_path(PathBuf::from(format!("/repo/{index}")));
        }
        assert_eq!(
            overflow.finish().unwrap_err(),
            TOO_MANY_CHECKOUT_ROOTS_MESSAGE
        );
    }
    #[test]
    fn shared_custody_helpers_retain_and_report_pending() {
        let shared = Shared::default();
        assert!(!is_pending_shared(&shared));
        let ready = Arc::new(AtomicBool::new(false));
        retain_shared(&shared, Some(PathBuf::from("/repo/a")), leaf(ready));
        assert!(is_pending_shared(&shared));
    }

    #[test]
    fn routine_in_flight_saves_do_not_flash_strip_until_close_or_interruption() {
        let shared = Shared::default();
        let directory = tempfile::tempdir().unwrap();
        let root = Arc::new(crate::fs_safety::Root::open(directory.path()).unwrap());

        // Routine save in flight: blocks close, but renders no layout-shifting strip.
        let ticket = begin_operation(&shared, "/repo/a".into(), root.clone()).unwrap();
        ticket.start();
        assert!(is_pending_shared(&shared));
        assert!(
            shared.lock().unwrap().notice().is_none(),
            "routine in-flight save must not flash the recovery strip"
        );

        // Attempting to close while a save is running reveals the strip.
        assert!(note_close_blocked_shared(&shared));
        assert_eq!(shared.lock().unwrap().notice(), Some(Notice::Finishing));

        // Finishing cleanly hides the strip and clears close_blocked so a later
        // routine save stays quiet again.
        ticket.finish(None);
        assert!(shared.lock().unwrap().notice().is_none());
        let next = begin_operation(&shared, "/repo/a".into(), root.clone()).unwrap();
        next.start();
        assert!(shared.lock().unwrap().notice().is_none());

        // Dropping a started operation without finishing shows the interrupted strip
        // immediately, without requiring a close attempt.
        drop(next);
        assert_eq!(
            shared.lock().unwrap().notice(),
            Some(Notice::Unknown {
                checkout: "/repo/a".into()
            })
        );
    }
}
