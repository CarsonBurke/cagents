//! How much each branch would land. Git compares two whole trees for it, so
//! one thread measures the cards of the boards someone reads, one at a time,
//! and a card goes without a size until its turn. What the same commits
//! change never varies, so each branch is measured once until it moves.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{Handle, Shared, board::ProjectView, census::Census, own::Span};
use crate::{
    repository::{ProcessExecutor, RepositoryService},
    work::{Board, Size},
};

/// Watchers are sent what was measured in the meantime this often.
const REPORT: Duration = Duration::from_millis(500);

/// Sizes by the commits they cover. `None` is one Git could not measure.
pub(super) type Sizes = HashMap<Arc<Span>, Option<Size>>;

/// The commits of a card without a size.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unmeasured {
    repository: PathBuf,
    base: String,
    span: Arc<Span>,
}

/// What `board`, assembled from `projects`, lacks a size for and could have
/// one: the work touched last first, as a list of it shows.
pub(super) fn unmeasured(
    board: &Board,
    projects: &[ProjectView<'_>],
    sizes: &Sizes,
) -> Vec<Unmeasured> {
    let mut unmeasured = board
        .items
        .iter()
        .filter(|item| item.size().is_none())
        .filter_map(|item| {
            let own = &projects
                .iter()
                .find(|project| project.repository == item.project)?
                .local?
                .own;
            let span = &own.of(&item.head.as_ref()?.oid)?.span;
            let project = board
                .projects
                .iter()
                .find(|project| project.repository == item.project)?;
            (!sizes.contains_key(span) && item.is_candidate(project)).then(|| {
                (
                    item.touched_at_unix_ms(),
                    Unmeasured {
                        repository: item.project.clone(),
                        base: own.base().to_owned(),
                        span: span.clone(),
                    },
                )
            })
        })
        .collect::<Vec<_>>();
    unmeasured.sort_by_key(|(touched, _)| std::cmp::Reverse(*touched));
    unmeasured.into_iter().map(|(_, commits)| commits).collect()
}

impl Handle {
    pub(super) fn size_loop(&self) {
        let git = RepositoryService::system("git");
        let census = Census::new(&git);
        while let Some(first) = self.0.unmeasured.next() {
            let started = Instant::now();
            let mut next = Some(first);
            while let Some(commits) = next {
                self.measure(&census, commits);
                next = (started.elapsed() < REPORT)
                    .then(|| self.0.unmeasured.pop())
                    .flatten();
            }
            self.shared().forget_sizes();
            self.0.publisher.notify();
        }
    }

    fn measure<E: ProcessExecutor>(&self, census: &Census<'_, E>, commits: Unmeasured) {
        // The board that asked may predate the last few measured.
        if self.shared().sizes.contains_key(&commits.span) {
            return;
        }
        let size = super::super::service::attempt("Work board sizes", || {
            census
                .size_beyond(
                    &commits.repository,
                    &commits.base,
                    &commits.span.head,
                    &self.0.cancellation,
                )
                .map_err(|error| error.to_string())
        })
        .inspect_err(|error| {
            tracing::debug!(%error, head = %commits.span.head, "a branch could not be measured");
        })
        .ok();
        Arc::make_mut(&mut self.shared().sizes).insert(commits.span, size);
    }
}

impl Shared {
    /// Drops the sizes of commits no branch ends at any more.
    fn forget_sizes(&mut self) {
        let spans = self
            .projects
            .values()
            .filter_map(|tracked| tracked.local.as_ref())
            .flat_map(|local| local.own.spans())
            .collect::<HashSet<_>>();
        Arc::make_mut(&mut self.sizes).retain(|span, _| spans.contains(span));
    }
}
