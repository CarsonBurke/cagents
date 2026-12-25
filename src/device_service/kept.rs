//! Connections to a device kept for its next reads.
//!
//! A question on a connection of its own costs four round trips to the
//! device: opening it, the handshake, saying who asks, and the question. A
//! read by the person leaves out the third (see [`Carries`]), and one on a
//! connection kept from the read before costs only the last. A connection
//! carries one read at a time, so reads made at once each have their own, and
//! an answer can only be to the question its connection was lent for.
//!
//! Only a [`Read`] goes on a kept connection. One can die unnoticed while it
//! is kept, and then the read is made again on a new connection, which must
//! never happen to a change.

use super::{GitOperation, Operation, Reply, editor};
use crate::agent_execution::Authority;
use crate::control::{ControlClient, ControlError, DEVICE_OPERATION_DEADLINE};
use crate::process::{CancellationToken, clock::since_boot};
use crate::repository::RepositoryRequest;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// How long a connection waits for its next read. A person going through
/// files asks again well within it.
const IDLE: Duration = Duration::from_secs(60);

/// How many wait at once: what a pane asks for together as it refreshes.
const MOST: usize = 3;

/// A sleep this long may have ended the connection without a word.
const SLEPT: Duration = Duration::from_secs(1);

/// An operation that changes nothing on the device and may be carried out
/// twice, so it may use a kept connection. Made only by [`Self::of`].
#[derive(Clone, Copy)]
pub(super) struct Read<'a>(&'a Operation);

impl<'a> Read<'a> {
    /// `None` for whatever isn't known to be a read. Each operation is named,
    /// so that a new one is decided on rather than taken for a read.
    pub(super) fn of(operation: &'a Operation) -> Option<Self> {
        let reads = match operation {
            Operation::Home
            | Operation::ProjectNavigation { .. }
            | Operation::Discover { .. }
            | Operation::List { .. }
            | Operation::ListPage { .. }
            | Operation::Read { .. }
            | Operation::ReadImage { .. }
            | Operation::ReadImageAsset { .. }
            | Operation::ImageAssetSizes(_)
            | Operation::ImageStamps { .. } => true,
            Operation::Git { operation, .. } => match operation {
                GitOperation::Status
                | GitOperation::Worktrees
                | GitOperation::Diff { .. }
                | GitOperation::CheckWorktreeRemoval { .. } => true,
                GitOperation::CreateWorktree { .. }
                | GitOperation::CreateWorktreeFromBranch { .. }
                | GitOperation::RecreateWorktree { .. }
                | GitOperation::RemoveWorktree { .. }
                | GitOperation::CloseAndRemoveWorktree { .. }
                | GitOperation::Stage { .. }
                | GitOperation::Unstage { .. }
                | GitOperation::Commit { .. } => false,
            },
            // Judged as the device will read it.
            Operation::Repository(request) => {
                serde_json::from_str(request).is_ok_and(|request| reads_repository(&request))
            }
            // These run the account's shell or its agent.
            Operation::AccountsRead
            | Operation::AccountsRefresh
            | Operation::AccountProbe { .. }
            | Operation::AccountProbeAfterLogin { .. }
            | Operation::ConversationHistory(_)
            | Operation::Skills { .. }
            // The device keeps the file for the connection that asked first.
            | Operation::ReadFilePart(_)
            // This can close a lost agent's conversation.
            | Operation::CloseTerminalProof(_)
            | Operation::RemoveMergedWorktree { .. }
            | Operation::AccountLifecycle { .. }
            | Operation::AccountsCache { .. }
            | Operation::AccountsUpdate { .. }
            | Operation::AccountLogin { .. }
            | Operation::AccountDefault { .. }
            | Operation::AccountReset { .. }
            | Operation::Write { .. }
            | Operation::CloseSessions(_)
            | Operation::StageImagePart(_)
            | Operation::StageFilePart(_)
            | Operation::CloseTerminalRetained(_)
            | Operation::RepositorySave(_) => false,
        };
        reads.then_some(Self(operation))
    }
}

fn reads_repository(request: &RepositoryRequest) -> bool {
    match request {
        RepositoryRequest::Snapshot { .. }
        | RepositoryRequest::History(_)
        | RepositoryRequest::MentionFiles { .. }
        | RepositoryRequest::CommitFiles { .. }
        | RepositoryRequest::BranchComparison { .. }
        | RepositoryRequest::Diff(_)
        | RepositoryRequest::GitHub { .. }
        | RepositoryRequest::FileInventory { .. }
        | RepositoryRequest::ReadFile(_)
        | RepositoryRequest::WorkRange { .. }
        | RepositoryRequest::CommitMessage { .. }
        | RepositoryRequest::PushRemote { .. }
        | RepositoryRequest::PushPreview { .. }
        | RepositoryRequest::Stashes { .. }
        | RepositoryRequest::Statuses { .. } => true,
        // Some change the pull request.
        RepositoryRequest::Review { .. }
        // It waits its turn among the changes.
        | RepositoryRequest::SavedDiscards { .. }
        | RepositoryRequest::Stage(_)
        | RepositoryRequest::StageWithConflictMarkers(_)
        | RepositoryRequest::Unstage(_)
        | RepositoryRequest::ApplyIndexPatch(_)
        | RepositoryRequest::Discard(_)
        | RepositoryRequest::DiscardUndoably(_)
        | RepositoryRequest::RestoreDiscarded { .. }
        | RepositoryRequest::Commit { .. }
        | RepositoryRequest::Push(_)
        | RepositoryRequest::PushCommit { .. }
        | RepositoryRequest::Abort { .. }
        | RepositoryRequest::Continue { .. }
        | RepositoryRequest::Skip { .. }
        | RepositoryRequest::CreatePullRequest { .. }
        | RepositoryRequest::WriteFile(_)
        | RepositoryRequest::Fetch { .. }
        | RepositoryRequest::Pull { .. }
        | RepositoryRequest::Stash { .. }
        | RepositoryRequest::RestoreStash { .. }
        | RepositoryRequest::DropStash { .. } => false,
    }
}

/// What a connection is made for, which decides whether it first says who
/// asks. Only [`Reader`] makes one for [`Self::Reads`], and it sends nothing
/// but reads on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Carries {
    Reads,
    /// A daemon about to stop holds the first request it gets. Holding the
    /// question of who asks, rather than a change, lets a window that gives
    /// up say truly that nothing was sent.
    Anything,
}

impl Carries {
    /// Whether the connection authenticates before its first question.
    ///
    /// `authority` without a token says only that no session asks. The daemon
    /// records nothing from that: it judges the process at the other end, and
    /// judges it again for each request, so a read is admitted or refused the
    /// same without it. A token, even an empty one, is always presented, so
    /// that a session is never taken for the person by leaving it out.
    pub(super) fn says_who_asks(self, authority: &Authority) -> bool {
        authority.token().is_some() || self == Self::Anything
    }
}

/// When the device last answered on a connection, on the clock that counts
/// through sleep and on the one that stops for it.
#[derive(Clone, Copy)]
struct Answered {
    since_boot: Duration,
    since: Instant,
}

impl Answered {
    /// `None` where the first clock can't be read.
    fn now() -> Option<Self> {
        Some(Self {
            since_boot: since_boot().ok()?,
            since: Instant::now(),
        })
    }

    /// How much longer the connection may be kept; `None` once it may not be
    /// used.
    fn left(self, idle: Duration) -> Option<Duration> {
        let age = since_boot().ok()?.checked_sub(self.since_boot)?;
        let slept = age.saturating_sub(self.since.elapsed());
        idle.checked_sub(age)
            .filter(|left| !left.is_zero() && slept < SLEPT)
    }
}

struct Idle {
    client: ControlClient,
    answered: Answered,
}

impl Idle {
    /// Whether it may still be used. A daemon that stopped or was replaced
    /// has closed it.
    fn stands(&self, idle: Duration) -> bool {
        self.answered.left(idle).is_some() && self.client.is_quiet()
    }
}

#[derive(Default)]
struct State {
    idle: Vec<Idle>,
    /// Counts the links to the device: a connection made over an earlier one
    /// isn't kept.
    link: u64,
    closed: bool,
    /// A thread is waiting to close the idle ones.
    closing: bool,
}

/// The connections kept over one bridge to a device. They end with it.
pub(crate) struct Kept {
    state: Mutex<State>,
    emptied: Condvar,
    idle: Duration,
}

impl Default for Kept {
    fn default() -> Self {
        Self::for_idle(IDLE)
    }
}

impl Kept {
    pub(super) fn for_idle(idle: Duration) -> Self {
        Self {
            state: Mutex::default(),
            emptied: Condvar::new(),
            idle,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The bridge is gone: closes what is kept, and keeps nothing more.
    pub(crate) fn close(&self) {
        self.empty(|state| state.closed = true);
    }

    /// The link takes no more connections, as when it stopped answering:
    /// closes what was kept over it, which would leave a read waiting. A
    /// connection made before this isn't kept after it.
    pub(crate) fn renew(&self) {
        self.empty(|state| state.link += 1);
    }

    /// How many connections wait for a read.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.state().idle.len()
    }

    /// Keeps `client`, as if a read on it had just been answered.
    #[cfg(test)]
    pub(crate) fn hold(self: &Arc<Self>, client: ControlClient) {
        let link = self.state().link;
        Place {
            kept: self.clone(),
            link,
            answered: Answered::now(),
        }
        .keep(client);
    }

    /// Closes what is kept. `ends` sets what may be kept from now on under the
    /// same lock, so no read is lent, or returns, one of the old in between.
    fn empty(&self, ends: impl FnOnce(&mut State)) {
        let dropped = {
            let mut state = self.state();
            ends(&mut state);
            std::mem::take(&mut state.idle)
        };
        self.emptied.notify_all();
        drop(dropped);
    }

    /// The connection used last that still stands, and a place to return it,
    /// or the one made in its stead, to.
    pub(super) fn lend(self: Arc<Self>) -> (Place, Option<ControlClient>) {
        let mut unfit = Vec::new();
        let (link, lent) = {
            let mut state = self.state();
            let mut lent = None;
            while let Some(kept) = state.idle.pop() {
                if kept.stands(self.idle) {
                    lent = Some(kept);
                    break;
                }
                unfit.push(kept);
            }
            (state.link, lent)
        };
        drop(unfit);
        let (client, answered) = lent.map(|lent| (lent.client, lent.answered)).unzip();
        let place = Place {
            kept: self,
            link,
            answered,
        };
        (place, client)
    }

    /// A place for a read nobody waits for yet, with a connection if one can
    /// be spared: the one used last stays for the person's next read. `None`
    /// when none is kept, as when the link is down or all are in use.
    fn spare(self: &Arc<Self>) -> Option<(Place, Option<ControlClient>)> {
        let (link, stands, lent, unfit) = {
            let mut state = self.state();
            let (mut fit, unfit): (Vec<_>, Vec<_>) = std::mem::take(&mut state.idle)
                .into_iter()
                .partition(|kept| kept.stands(self.idle));
            let stands = !fit.is_empty();
            let lent = (fit.len() > 1).then(|| fit.remove(0));
            state.idle = fit;
            (state.link, stands, lent, unfit)
        };
        drop(unfit);
        let place = Place {
            kept: self.clone(),
            link,
            answered: None,
        };
        stands.then(|| (place, lent.map(|lent| lent.client)))
    }

    /// Closes each connection as its time runs out, and ends with the last.
    fn close_idle(&self) {
        let mut state = self.state();
        loop {
            let (kept, spent): (Vec<_>, Vec<_>) = std::mem::take(&mut state.idle)
                .into_iter()
                .partition(|kept| kept.answered.left(self.idle).is_some());
            state.idle = kept;
            if !spent.is_empty() {
                drop(state);
                drop(spent);
                state = self.state();
                continue;
            }
            let Some(wait) = state
                .idle
                .iter()
                .filter_map(|kept| kept.answered.left(self.idle))
                .min()
            else {
                if state.idle.is_empty() {
                    state.closing = false;
                    return;
                }
                continue;
            };
            state = self
                .emptied
                .wait_timeout(state, wait)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

/// Where a connection goes once its read is answered.
pub(super) struct Place {
    kept: Arc<Kept>,
    link: u64,
    /// When the connection that goes here last answered: the time it may be
    /// kept, and any sleep, count from then and not from its return.
    answered: Option<Answered>,
}

impl Place {
    /// This place, for a connection that answered just now.
    fn answered_now(self) -> Self {
        Self {
            answered: Answered::now(),
            ..self
        }
    }

    fn keep(self, client: ControlClient) {
        let Some(answered) = self
            .answered
            .filter(|answered| answered.left(self.kept.idle).is_some())
        else {
            return;
        };
        let mut state = self.kept.state();
        if state.closed || state.link != self.link || state.idle.len() >= MOST {
            return;
        }
        if !state.closing {
            let kept = self.kept.clone();
            // Without the thread nothing would close it.
            if std::thread::Builder::new()
                .name("cagents-kept-reads".into())
                .spawn(move || kept.close_idle())
                .is_err()
            {
                return;
            }
            state.closing = true;
        }
        state.idle.push(Idle { client, answered });
    }
}

/// A connection for reads, kept for the next once dropped if it has a place.
pub(super) struct Reader {
    /// `None` only as it is dropped.
    client: Option<ControlClient>,
    /// Gone once a request on it wasn't answered: an answer could still come,
    /// and be there when the next read waits for its own.
    place: Option<Place>,
    /// It was kept, and nothing has been answered on it since.
    unproven: bool,
    /// It was opened for reads, on a connection that may not have said who
    /// asks: anything else has a new one that did.
    reads_only: bool,
}

impl Reader {
    /// On an authenticated connection that isn't kept.
    pub(super) fn new(client: ControlClient) -> Self {
        Self {
            client: Some(client),
            place: None,
            unproven: false,
            reads_only: false,
        }
    }

    /// A kept connection, or the one `connect` makes. Without `kept`, always
    /// the latter, for anything, which isn't kept either.
    pub(super) fn open<E>(
        kept: Option<Arc<Kept>>,
        connect: impl FnOnce(Carries) -> Result<ControlClient, E>,
    ) -> Result<Self, E> {
        let Some(kept) = kept else {
            return connect(Carries::Anything).map(Self::new);
        };
        let (place, lent) = kept.lend();
        let unproven = lent.is_some();
        let (client, place) = match lent {
            Some(mut client) => {
                client.expect_loss(true);
                (client, place)
            }
            None => (connect(Carries::Reads)?, place.answered_now()),
        };
        Ok(Self {
            client: Some(client),
            place: Some(place),
            unproven,
            reads_only: true,
        })
    }

    pub(super) fn protocol(&self) -> u16 {
        self.client().protocol()
    }

    fn client(&self) -> &ControlClient {
        self.client.as_ref().expect("held until dropped")
    }

    fn client_mut(&mut self) -> &mut ControlClient {
        self.client.as_mut().expect("held until dropped")
    }

    /// The answer to `operation`, by `deadline` if there is one. A kept
    /// connection found dead is replaced once by the one `connect` makes,
    /// for a [`Read`] while there is time left. Where connections are kept,
    /// anything else is sent only on one that `connect` makes for it, even
    /// after a read was answered here.
    pub(super) fn request<E>(
        &mut self,
        operation: Operation,
        deadline: Option<Instant>,
        connect: impl FnOnce(Carries) -> Result<ControlClient, E>,
        describe: impl FnOnce(ControlError) -> E,
    ) -> Result<Reply, E> {
        let limit = deadline.unwrap_or_else(|| Instant::now() + DEVICE_OPERATION_DEADLINE);
        let Some(Read(read)) = Read::of(&operation) else {
            self.place = None;
            if self.reads_only {
                self.client = Some(connect(Carries::Anything)?);
                self.unproven = false;
            }
            return match deadline {
                Some(deadline) => self.client_mut().device_read_until(operation, deadline),
                None => self.client_mut().device_operation(operation),
            }
            .map_err(describe);
        };
        let send = |client: &mut ControlClient| match deadline {
            Some(deadline) => client.device_read_until(read.clone(), deadline),
            None => client.device_operation_until(read.clone(), limit),
        };
        self.read(limit, send, connect, describe)
    }

    /// A file as the device's editor reads it, on the terms of a [`Read`].
    pub(super) fn read_file<E>(
        &mut self,
        root: &Path,
        path: &Path,
        connect: impl FnOnce(Carries) -> Result<ControlClient, E>,
        describe: impl FnOnce(ControlError) -> E,
    ) -> Result<editor::Loaded, E> {
        let limit = Instant::now() + DEVICE_OPERATION_DEADLINE;
        let send = |client: &mut ControlClient| super::editor_read_on(client, root, path, limit);
        self.read(limit, send, connect, describe)
    }

    /// `send`, which changes nothing on the device, once more on a new
    /// connection if a kept one turns out dead before `limit`.
    fn read<T, E>(
        &mut self,
        limit: Instant,
        send: impl Fn(&mut ControlClient) -> Result<T, ControlError>,
        connect: impl FnOnce(Carries) -> Result<ControlClient, E>,
        describe: impl FnOnce(ControlError) -> E,
    ) -> Result<T, E> {
        let place = self.place.take();
        let mut result = send(self.client_mut());
        if std::mem::take(&mut self.unproven)
            && result.as_ref().is_err_and(died)
            && Instant::now() < limit
        {
            self.client = Some(connect(Carries::Reads)?);
            result = send(self.client_mut());
        }
        if answered(&result) {
            self.client_mut().expect_loss(false);
            self.place = place.map(Place::answered_now);
        }
        result.map_err(describe)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(place) = self.place.take()
            && let Some(client) = self.client.take()
        {
            place.keep(client);
        }
    }
}

/// The answer to a read made before the person asks for it, or `None` for
/// whatever reason there isn't one: it isn't asked again, and one that is lost
/// says nothing about the device's health. The person's own reads come first:
/// this never uses the last kept connection, and `cancel` ends it by closing
/// its own. It may take as long as theirs, since they may come to wait for it.
/// `asked` is set as the question is sent: until then, giving up and asking on
/// the connection left free is the sooner answer.
pub(super) fn ahead<E>(
    kept: &Arc<Kept>,
    Read(read): Read<'_>,
    cancel: &CancellationToken,
    asked: &AtomicBool,
    connect: impl FnOnce(Carries) -> Result<ControlClient, E>,
) -> Option<Reply> {
    // Given up while it waited for a thread.
    if cancel.is_cancelled() {
        return None;
    }
    let (place, lent) = kept.spare()?;
    let mut client = match lent {
        Some(client) => client,
        None => {
            let client = connect(Carries::Reads).ok()?;
            if cancel.is_cancelled() {
                place.answered_now().keep(client);
                return None;
            }
            client
        }
    };
    client.expect_loss(true);
    let result = {
        let _hang_up = client.hang_up_on(cancel).ok()?;
        // Taken before `asked` is seen, so this ends before a read by whoever
        // then waits for it would.
        let deadline = Instant::now() + DEVICE_OPERATION_DEADLINE;
        asked.store(true, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return None;
        }
        client.device_read_until(read.clone(), deadline)
    };
    if answered(&result) && !cancel.is_cancelled() {
        client.wanted_again();
        client.expect_loss(false);
        place.answered_now().keep(client);
    }
    result.ok()
}

/// Whether the connection had ended, or its daemon was stopping, before the
/// read was answered. One that ran out of time isn't asked again.
fn died(error: &ControlError) -> bool {
    matches!(error, ControlError::NotSent(_))
        || error.is_connection_closed()
        || error.is_daemon_changing()
}

/// Whether the device answered, if only with the operation's own refusal.
fn answered<T>(result: &Result<T, ControlError>) -> bool {
    matches!(
        result,
        Ok(_)
            | Err(ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                ..
            })
    )
}
