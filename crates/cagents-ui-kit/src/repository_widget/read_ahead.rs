//! The next file of a review, read from a device before the person goes to it.
//!
//! Each file of a review costs a round trip to the device. Once a comparison
//! has been on screen for a moment, the one the next step opens is read, one
//! at a time. A step to that file made once the device has been asked takes
//! the read over, since asking again would put a second answer behind what the
//! device has already sent of the first, and asks for itself only if the read
//! gives nothing. Before that, or to any other file, a step ends the read.
//!
//! Only comparisons of named commits are read ahead. What they show can't
//! change, so one that matches what is asked for is right however long ago it
//! was read. The working tree and the index change at any time, so their
//! comparisons are always read when they are opened.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;

#[cfg(test)]
mod tests;

/// How long a comparison is on screen before the next one is read, so that
/// going quickly through files reads only those.
const SETTLED: Duration = Duration::from_millis(500);

/// The comparison the next step opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextComparison {
    pub path: PathBuf,
    pub old_path: Option<PathBuf>,
    pub basis: DiffBasis,
}

/// What a read ahead gives: nothing, or no answer at all, when it failed.
pub(super) type Answer = oneshot::Receiver<Option<DiffContent>>;

/// A read ahead that is under way, or whose answer is here.
pub(super) struct Reading {
    pub(super) answer: Answer,
    pub(super) cancellation: CancellationToken,
    /// Set once the device is being asked.
    asked: Arc<AtomicBool>,
}

/// The one comparison read ahead beside the file on screen.
pub(super) struct ReadAhead {
    /// The [`AsyncIdentity::generation`] of the file on screen: one read for
    /// each file, whatever comes of it.
    beside: u64,
    next: NextComparison,
    /// `None` once the step it was for has taken it over.
    reading: Option<Reading>,
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        if let Some(reading) = &self.reading {
            reading.cancellation.cancel();
        }
    }
}

impl RepositoryRuntime {
    /// Asks, once the comparison on screen has been there for a moment, for
    /// what to read next; see [`RepositoryAction::ReadAheadDue`].
    pub(super) fn read_ahead_once_settled(
        &self,
        identity: AsyncIdentity,
    ) -> Task<RepositoryAction> {
        if !self.reads_ahead_of(&identity) {
            return Task::none();
        }
        cosmic::task::future(async move {
            tokio::time::sleep(SETTLED).await;
            RepositoryAction::ReadAheadDue { identity }
        })
    }

    /// Whether `identity` names the file on screen, shown from a device as
    /// named commits have it, and nothing was read ahead beside it yet.
    fn reads_ahead_of(&self, identity: &AsyncIdentity) -> bool {
        !self.host.is_local()
            && self.accepts_selected(identity)
            && self.source_surface == SourceSurface::Diff
            && self.diff_basis.is_immutable()
            && matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(content, _)) if !matches!(content, RenderedDiff::Error(_))
            )
            && self
                .read_ahead
                .as_ref()
                .is_none_or(|ahead| ahead.beside != identity.generation)
    }

    /// Reads `next`, the comparison the next step opens, while the person is
    /// still on the file `identity` names.
    pub fn read_ahead(
        &mut self,
        identity: AsyncIdentity,
        next: NextComparison,
    ) -> Task<RepositoryAction> {
        if !next.basis.is_immutable() || !self.reads_ahead_of(&identity) {
            return Task::none();
        }
        let cancellation = CancellationToken::new();
        let asked = Arc::<AtomicBool>::default();
        let (sender, answer) = oneshot::channel();
        self.read_ahead = Some(ReadAhead {
            beside: identity.generation,
            next: next.clone(),
            reading: Some(Reading {
                answer,
                cancellation: cancellation.clone(),
                asked: asked.clone(),
            }),
        });
        let host = self.host.clone();
        let worktree = self.descriptor.worktree.clone();
        Task::future(async move {
            let read = tokio::task::spawn_blocking(move || {
                let content = host
                    .diff_ahead(
                        &worktree,
                        &next.path,
                        &next.basis,
                        next.old_path.as_deref(),
                        &cancellation,
                        &asked,
                    )
                    .filter(was_read_whole);
                // Nobody waits for it once the person has gone elsewhere.
                let _ = sender.send(content);
            });
            let _ = read.await;
        })
        .discard()
    }

    /// Keeps the question of what to read after the file `identity` names,
    /// which came while the person was in a dialog or another pane, until
    /// they are back.
    pub fn read_ahead_later(&mut self, identity: AsyncIdentity) {
        self.read_ahead_waits = Some(identity);
    }

    /// What [`Self::read_ahead_later`] kept, once.
    pub fn take_waiting_read_ahead(&mut self) -> Option<AsyncIdentity> {
        self.read_ahead_waits.take()
    }

    /// The read ahead of the comparison now asked for, done or under way. Asked
    /// for another file, the pane lets go of whatever else it holds, and ends a
    /// read that isn't done, which leaves the link to the person's own. One
    /// that hasn't asked the device yet, as while it still connects, would
    /// answer later than the person's own, which has a connection left for it.
    pub(super) fn take_read_ahead(
        &mut self,
        generation: u64,
        path: &Path,
        old_path: Option<&Path>,
        basis: &DiffBasis,
    ) -> Option<Reading> {
        let mut ahead = self
            .read_ahead
            .take_if(|ahead| ahead.beside != generation)?;
        let next = &ahead.next;
        let wanted =
            next.path == path && next.old_path.as_deref() == old_path && next.basis == *basis;
        ahead
            .reading
            .take_if(|reading| wanted && reading.asked.load(Ordering::SeqCst))
    }
}

/// Whether both sides of `content` were read: one that couldn't be may be
/// readable by the time the file is opened.
fn was_read_whole(content: &DiffContent) -> bool {
    let DiffContent::Comparison { old, new, .. } = content else {
        return false;
    };
    [old, new]
        .iter()
        .all(|side| !matches!(side, DiffSide::Unreadable { .. }))
}
