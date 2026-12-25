//! The next file of a review, read from a device before the person goes to it.
//!
//! Each file of a review costs a round trip to the device. Once a comparison
//! has been on screen for a moment, the one the next step opens is read, one
//! at a time. It only ever saves a wait: a step made before it is here asks
//! for the file as if nothing had been read ahead, and ends that read.
//!
//! Only comparisons of named commits are read ahead. What they show can't
//! change, so one that matches what is asked for is right however long ago it
//! was read. The working tree and the index change at any time, so their
//! comparisons are always read when they are opened.

use super::*;

#[cfg(test)]
mod tests;

/// How long a comparison is on screen before the next one is read, so that
/// going quickly through files reads only those.
const SETTLED: Duration = Duration::from_millis(500);

/// The most text, both sides together, to hold for a file that may never be
/// opened. More is let go once it arrives.
const MOST_HELD: usize = 4 * 1024 * 1024;

/// The comparison the next step opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextComparison {
    pub path: PathBuf,
    pub old_path: Option<PathBuf>,
    pub basis: DiffBasis,
}

/// The one comparison being read ahead, or held, beside the file on screen.
pub(super) struct ReadAhead {
    /// The [`AsyncIdentity::generation`] of the file on screen: one read for
    /// each file, whatever comes of it.
    beside: u64,
    next: NextComparison,
    held: Option<DiffContent>,
    cancellation: CancellationToken,
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        self.cancellation.cancel();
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
        self.read_ahead = Some(ReadAhead {
            beside: identity.generation,
            next: next.clone(),
            held: None,
            cancellation: cancellation.clone(),
        });
        let host = self.host.clone();
        let worktree = self.descriptor.worktree.clone();
        cosmic::task::future(async move {
            let content = tokio::task::spawn_blocking(move || {
                host.diff_ahead(
                    &worktree,
                    &next.path,
                    &next.basis,
                    next.old_path.as_deref(),
                    &cancellation,
                )
            })
            .await
            .ok()
            .flatten()
            .filter(may_be_held)
            .map(Box::new);
            RepositoryAction::ReadAheadLoaded { identity, content }
        })
    }

    pub(super) fn hold_read_ahead(
        &mut self,
        identity: &AsyncIdentity,
        content: Option<Box<DiffContent>>,
    ) {
        if self.accepts_selected(identity)
            && let Some(ahead) = &mut self.read_ahead
            && ahead.beside == identity.generation
        {
            ahead.held = content.map(|content| *content);
        }
    }

    /// What was read ahead for the comparison now asked for. Asked for
    /// another file, the pane lets go of whatever else it holds, and ends a
    /// read that isn't done, which leaves the link to the person's own.
    pub(super) fn take_read_ahead(
        &mut self,
        generation: u64,
        path: &Path,
        old_path: Option<&Path>,
        basis: &DiffBasis,
    ) -> Option<DiffContent> {
        let mut ahead = self
            .read_ahead
            .take_if(|ahead| ahead.beside != generation)?;
        let next = &ahead.next;
        let asked =
            next.path == path && next.old_path.as_deref() == old_path && next.basis == *basis;
        ahead.held.take().filter(|_| asked)
    }
}

/// Whether `content` is small enough, and was read whole: a side that couldn't
/// be read may be readable by the time the file is opened.
fn may_be_held(content: &DiffContent) -> bool {
    let DiffContent::Comparison { old, new, .. } = content else {
        return false;
    };
    let text = |side: &DiffSide| side.text().map_or(0, str::len);
    [old, new]
        .iter()
        .all(|side| !matches!(side, DiffSide::Unreadable { .. }))
        && text(old) + text(new) <= MOST_HELD
}
