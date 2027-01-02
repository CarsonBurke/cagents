//! How much each branch would land. Git compares two whole trees for it, so
//! one thread measures the cards of the boards someone reads, one at a time,
//! and a card goes without a size until its turn. What the same commits
//! change never varies, so each branch is measured once until it moves.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use super::{Handle, Shared, board::ProjectView, census::Census, own::Span};
use crate::{
    repository::{ProcessExecutor, ProcessFailureKind, RepositoryError, RepositoryService},
    work::{Board, Size},
};

/// Watchers are sent what was measured in the meantime this often.
const REPORT: Duration = Duration::from_millis(500);

/// How long until what Git didn't get to measure is tried again.
const RETRY: Duration = Duration::from_secs(10 * 60);

/// Sizes by the commits they cover.
pub(super) type Sizes = HashMap<Arc<Span>, Measured>;

/// What came of measuring a branch.
#[derive(Debug, Clone, Copy)]
pub(super) enum Measured {
    Size(Size),
    /// Git can't compare its commits, such as those of another history.
    Impossible,
    /// Git was given up on then, for taking too long or failing to start.
    Unfinished(Instant),
}

impl Measured {
    pub(super) fn size(self) -> Option<Size> {
        match self {
            Self::Size(size) => Some(size),
            Self::Impossible | Self::Unfinished(_) => None,
        }
    }

    /// Whether to leave it at this for now.
    fn stands(self) -> bool {
        match self {
            Self::Size(_) | Self::Impossible => true,
            Self::Unfinished(at) => at.elapsed() < RETRY,
        }
    }
}

/// How long until the first of `sizes` that Git was given up on may be tried
/// again. One whose time has come waits for its turn already, or for a board
/// that shows it.
pub(super) fn retried_in(sizes: &Sizes) -> Option<Duration> {
    sizes
        .values()
        .filter_map(|measured| match measured {
            Measured::Unfinished(at) => RETRY.checked_sub(at.elapsed()),
            Measured::Size(_) | Measured::Impossible => None,
        })
        .filter(|left| !left.is_zero())
        .min()
}

/// The commits of a card without a size.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unmeasured {
    pub repository: PathBuf,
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
    let views_by_repo: HashMap<&Path, &ProjectView<'_>> = projects
        .iter()
        .map(|project| (project.repository, project))
        .collect();
    let board_projects_by_repo: HashMap<&Path, &crate::work::Project> = board
        .projects
        .iter()
        .map(|project| (project.repository.as_path(), project))
        .collect();
    let mut unmeasured = board
        .items
        .iter()
        .filter(|item| item.size().is_none())
        .filter_map(|item| {
            let own = &views_by_repo.get(item.project.as_path())?.local?.own;
            let span = &own.of(&item.head.as_ref()?.oid)?.span;
            let project = board_projects_by_repo.get(item.project.as_path())?;
            let stands = sizes.get(span).is_some_and(|measured| measured.stands());
            (!stands && item.is_candidate(project)).then(|| {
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
                self.measure_commits(&census, commits);
                next = (started.elapsed() < REPORT)
                    .then(|| self.0.unmeasured.pop())
                    .flatten();
            }
            self.shared().forget_sizes();
            self.0.publisher.notify();
        }
    }

    fn measure_commits<E: ProcessExecutor>(&self, census: &Census<'_, E>, commits: Unmeasured) {
        // The board that asked may predate the last few measured.
        let known = self.shared().sizes.get(&commits.span).copied();
        if known.is_some_and(Measured::stands) {
            return;
        }
        let measured = super::super::service::attempt("Work board sizes", || {
            match census.size_beyond(
                &commits.repository,
                &commits.base,
                &commits.span.head,
                &self.0.cancellation,
            ) {
                Ok(size) => Ok(Measured::Size(size)),
                Err(RepositoryError::Process(failure))
                    if failure.kind == ProcessFailureKind::Exit && failure.signal.is_none() =>
                {
                    tracing::debug!(%failure, head = %commits.span.head, "a branch can't be measured");
                    Ok(Measured::Impossible)
                }
                Err(error) => Err(error.to_string()),
            }
        })
        .unwrap_or_else(|error| {
            tracing::debug!(%error, head = %commits.span.head, "a branch was not measured");
            Measured::Unfinished(Instant::now())
        });
        Arc::make_mut(&mut self.shared().sizes).insert(commits.span, measured);
    }
}

impl Shared {
    /// Drops the sizes of commits no branch ends at any more.
    fn forget_sizes(&mut self) {
        if self.sizes.is_empty() {
            return;
        }
        let spans = self
            .projects
            .values()
            .filter_map(|tracked| tracked.local.as_ref())
            .flat_map(|local| local.own.spans())
            .collect::<HashSet<_>>();
        if self.sizes.keys().all(|span| spans.contains(span)) {
            return;
        }
        Arc::make_mut(&mut self.sizes).retain(|span, _| spans.contains(span));
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::host::work::{
        own::{Commit, OwnCommits},
        scan,
    };

    #[test]
    fn work_without_a_size_is_measured_last_touched_first() {
        let card = |branch: &str, touched: u64, state: Option<&str>| {
            let mut card = serde_json::json!({
                "project": "/repo/.git",
                "project_name": "repo",
                "key": {"branch": branch},
                "branch": branch,
                "worktree": null,
                "head": {"oid": branch, "committed_at_unix_ms": null},
                "comparison": {"base": "origin/main", "ahead": 1, "behind": 0},
                "dirty": null,
                "pull_request": null,
                "linear": null,
                "sessions": [],
                "last_activity": {"at_unix_ms": touched, "source": "commit"},
                "error": null,
                "column": "in_progress",
                "derived": "in_progress",
                "pinned": false
            });
            if let Some(state) = state {
                card["pull_request"] = serde_json::json!({
                    "number": 7,
                    "title": "Seven",
                    "url": "https://github.com/me/repo/pull/7",
                    "state": state,
                    "draft": false,
                    "head_oid": branch,
                    "contains_local_head": true,
                    "checks": null,
                    "review": null,
                    "updated_at": "",
                    "size": {"additions": 1, "deletions": 1, "files": 1}
                });
            }
            serde_json::from_value::<crate::work::Item>(card).unwrap()
        };
        let items = vec![
            card("old", 1, None),
            card("measured", 2, None),
            card("unrelated", 3, None),
            card("unfinished", 3, None),
            card("new", 4, None),
            // GitHub counts an open pull request, a merged one is no longer
            // work, and neither is what everything lands on.
            card("open", 5, Some("open")),
            card("merged", 6, Some("merged")),
            card("main", 7, None),
        ];
        let own = OwnCommits::read(
            None,
            "base",
            items
                .iter()
                .map(|item| (item.branch.as_deref().unwrap(), true))
                .collect(),
            |heads| {
                let commit = Commit {
                    parents: vec!["base".into()],
                    subject: "Change".into(),
                    summary: None,
                };
                Ok::<_, String>(
                    heads
                        .iter()
                        .map(|head| ((*head).to_owned(), commit.clone()))
                        .collect(),
                )
            },
        );
        let sizes = Sizes::from([
            (
                own.of("measured").unwrap().span.clone(),
                Measured::Size(Size::default()),
            ),
            (
                own.of("unrelated").unwrap().span.clone(),
                Measured::Impossible,
            ),
            (
                own.of("unfinished").unwrap().span.clone(),
                Measured::Unfinished(Instant::now()),
            ),
        ]);
        let mut board = Board {
            generated_at_unix_ms: 0,
            stale_after_days: 7,
            projects: vec![crate::work::Project {
                repository: "/repo/.git".into(),
                name: "repo".into(),
                root: None,
                base: Some("origin/main".into()),
                scanned_at_unix_ms: None,
                scan_error: None,
                forge: crate::work::Forge::NotGitHub,
            }],
            items,
            linear_unavailable: None,
        };
        // As a card that was measured says for itself.
        board.items[1].size = Some(Size::default());
        let mut local = scan::Local::default();
        local.own = own;
        let views = [ProjectView {
            repository: Path::new("/repo/.git"),
            name: "repo",
            local: Some(&local),
            scan_error: None,
            forge: &crate::work::Forge::NotGitHub,
            snapshot: None,
        }];
        let heads = |asked: &[Unmeasured]| {
            asked
                .iter()
                .map(|commits| commits.span.head.clone())
                .collect::<Vec<_>>()
        };
        let asked = unmeasured(&board, &views, &sizes);
        assert_eq!(heads(&asked), ["new", "old"]);
        assert!(asked.iter().all(|commits| commits.base == "base"));

        // What took too long is tried again after a while, and the board is
        // looked at again then though nothing else changed.
        let left = retried_in(&sizes).unwrap();
        assert!(left <= RETRY && left > RETRY / 2, "{left:?}");
        let mut later = sizes;
        let given_up = Measured::Unfinished(Instant::now().checked_sub(RETRY).unwrap());
        later.insert(local.own.of("unfinished").unwrap().span.clone(), given_up);
        assert_eq!(retried_in(&later), None);
        let asked = unmeasured(&board, &views, &later);
        assert_eq!(heads(&asked), ["new", "unfinished", "old"]);
    }
}
