//! The newest a window has seen of each pull request, whichever reader saw it.
//!
//! A window polls the pull requests of its projects, and its daemon reads the
//! Work board's and each inspected conversation's on schedules of its own. One
//! reader can be behind, or failing, while another has read a pull request
//! since. Every surface therefore shows its rows as the newest read of each,
//! so no two of them disagree, and no reader asks GitHub for anything more.
//!
//! The newest read is the one GitHub dates latest (`updatedAt`), so one that
//! arrives late never hides a newer one; checks move without it, so of the
//! same update the later read is. A read stands in only for others made with
//! the same credentials, of the same pull request at the same host.

use crate::{
    github_identity::PullRequestKey,
    pull_request_signals::PullRequestKeyOrd,
    sidebar::{CheckStatus, SidebarPullRequest},
    ui_controls::WorktreePullRequestState,
    work::{
        Board, Check, CheckOutcome, CheckState, Checks, ConversationPullRequest,
        ConversationPullRequests, Item, PullRequest, PullRequestState, Read, Review,
    },
};
use std::{cmp::Ordering, collections::HashMap, sync::Arc};

/// Pull requests kept; beyond these the longest unread go first.
const KEPT: usize = 4096;

#[derive(Debug, Clone, Default)]
pub struct Observations(HashMap<(u64, PullRequestKeyOrd), Arc<Seen>>);

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    updated: Option<jiff::Timestamp>,
    read: Read,
    newest: PullRequest,
    /// The checks last read of `newest`'s head.
    checks: Option<SeenChecks>,
}

#[derive(Debug, Clone, PartialEq)]
struct SeenChecks {
    at_unix_ms: u64,
    /// Only the checks' verdict was read, which counts as one check.
    verdict_only: bool,
    counts: Checks,
    /// Each of them, when they were read one by one.
    list: Vec<Check>,
    review: Option<Review>,
}

impl SeenChecks {
    /// Whether this is a verdict that says no more than `counts`. GitHub's
    /// verdict has no word for a cancelled or a skipped check, and either one
    /// for checks of which some failed and some still run.
    fn only_repeats(&self, counts: Checks) -> bool {
        self.verdict_only
            && match self.counts.outcome() {
                Some(CheckOutcome::Failing | CheckOutcome::Cancelled) => {
                    counts.failed + counts.cancelled > 0
                }
                Some(CheckOutcome::Pending) => counts.pending > 0,
                Some(CheckOutcome::Passing | CheckOutcome::Skipped) => matches!(
                    counts.outcome(),
                    Some(CheckOutcome::Passing | CheckOutcome::Skipped)
                ),
                None => counts.outcome().is_none(),
            }
    }
}

/// How much of a pull request's checks a read has.
#[derive(Debug, Clone, Copy)]
enum ChecksRead<'a> {
    /// Their verdict, as one check.
    Verdict,
    Counts,
    Each(&'a [Check]),
}

impl Observations {
    /// Takes the pull requests a window listed for a project. Reports, as
    /// every taker does, whether any pull request now shows otherwise.
    pub fn take_listing(
        &mut self,
        read: Option<Read>,
        pull_requests: &[(
            crate::github::PullRequest,
            Vec<crate::github::PullRequestCheck>,
        )],
    ) -> bool {
        read.is_some()
            && pull_requests.iter().fold(false, |changed, (listed, _)| {
                let listed = PullRequest {
                    read,
                    ..listed.to_work(false)
                };
                self.take(&listed, ChecksRead::Verdict) | changed
            })
    }

    /// Takes pull requests a window read for its worktrees' branches, as each
    /// was read.
    pub fn take_branches<'a>(
        &mut self,
        read: impl IntoIterator<Item = (&'a crate::github::PullRequest, Option<Read>)>,
    ) -> bool {
        read.into_iter().fold(false, |changed, (found, read)| {
            let row = PullRequest {
                read,
                ..found.to_work(false)
            };
            let checks = found.work_checks();
            self.take(&row, ChecksRead::Each(&checks)) | changed
        })
    }

    pub fn take_board(&mut self, board: &Board) -> bool {
        let rows = board.items.iter().filter_map(|item| {
            let pull_request = item.pull_request.as_ref()?;
            Some((pull_request, ChecksRead::Counts))
        });
        rows.fold(false, |changed, (row, checks)| {
            self.take(row, checks) | changed
        })
    }

    pub fn take_conversation(&mut self, list: &ConversationPullRequests) -> bool {
        list.pull_requests.iter().fold(false, |changed, row| {
            row.pull_request
                .as_ref()
                .is_some_and(|pull_request| self.take(pull_request, ChecksRead::Each(&row.checks)))
                | changed
        })
    }

    fn take(&mut self, seen: &PullRequest, checks: ChecksRead<'_>) -> bool {
        let (Some(read), Some(key)) = (seen.read, key(&seen.url)) else {
            return false;
        };
        let updated = seen.updated_at.parse().ok();
        let key = (read.reader, key);
        let before = self.0.get(&key);
        let mut now = match before {
            Some(known) if (known.updated, known.read.at_unix_ms) >= (updated, read.at_unix_ms) => {
                Seen::clone(known)
            }
            known => Seen {
                updated,
                read,
                newest: seen.clone(),
                checks: known
                    .filter(|known| known.newest.head_oid == seen.head_oid)
                    .and_then(|known| known.checks.clone()),
            },
        };
        if let Some(counts) = seen.checks
            && now.newest.head_oid == seen.head_oid
            && now.checks.as_ref().is_none_or(|known| {
                match known.at_unix_ms.cmp(&read.at_unix_ms) {
                    Ordering::Less => true,
                    // The same read, shown elsewhere with more of it.
                    Ordering::Equal => known.list.is_empty(),
                    Ordering::Greater => false,
                }
            })
        {
            let mut fresh = SeenChecks {
                at_unix_ms: read.at_unix_ms,
                verdict_only: matches!(checks, ChecksRead::Verdict),
                counts,
                list: match checks {
                    ChecksRead::Each(list) => list.to_vec(),
                    ChecksRead::Verdict | ChecksRead::Counts => Vec::new(),
                },
                review: seen.review,
            };
            // What was read in more detail still holds.
            if let Some(known) = now.checks.take() {
                if fresh.only_repeats(known.counts) {
                    fresh.verdict_only = known.verdict_only;
                    fresh.counts = known.counts;
                }
                if fresh.list.is_empty() && fresh.counts == known.counts {
                    fresh.list = known.list;
                }
            }
            now.checks = Some(fresh);
        }
        let changed = before.is_none_or(|before| before.shows_otherwise(&now));
        if before.is_none_or(|before| **before != now) {
            self.0.insert(key, Arc::new(now));
            self.prune();
        }
        changed
    }

    fn prune(&mut self) {
        if self.0.len() <= KEPT {
            return;
        }
        let mut reads = self
            .0
            .values()
            .map(|seen| seen.read.at_unix_ms)
            .collect::<Vec<_>>();
        reads.sort_unstable();
        let oldest = reads[KEPT / 4];
        self.0.retain(|_, seen| seen.read.at_unix_ms > oldest);
    }

    fn seen(&self, reader: u64, url: &str) -> Option<&Seen> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&(reader, key(url)?)).map(Arc::as_ref)
    }

    /// `row` as the newest read of its pull request has it, when that is
    /// otherwise.
    fn pull_request(&self, row: &PullRequest) -> Option<(PullRequest, &Seen)> {
        let seen = self.seen(row.read?.reader, &row.url)?;
        let same_head = row.head_oid == seen.newest.head_oid;
        let checks = match &seen.checks {
            Some(checks) => row
                .checks
                .filter(|counts| same_head && checks.only_repeats(*counts))
                .or(Some(checks.counts)),
            None => row.checks.filter(|_| same_head),
        };
        let review = match &seen.checks {
            // A finished pull request is read without its review. An open one
            // without checks has none.
            Some(checks)
                if seen.newest.checks.is_none() && seen.newest.state != PullRequestState::Open =>
            {
                checks.review
            }
            _ => seen.newest.review,
        };
        let shown = PullRequest {
            contains_local_head: row.contains_local_head && same_head,
            checks,
            review,
            ..seen.newest.clone()
        };
        (shown != *row).then_some((shown, seen))
    }

    /// `board` with each card's pull request as last read by anyone.
    pub fn show_board(&self, board: &Arc<Board>, now_unix_ms: u64) -> Arc<Board> {
        let newer = board
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let row = item.pull_request.as_ref()?;
                let (shown, _) = self.pull_request(row)?;
                let only_read_again = PullRequest {
                    read: row.read,
                    ..shown.clone()
                } == *row;
                (!only_read_again).then_some((index, shown))
            })
            .collect::<Vec<_>>();
        let mut board = board.clone();
        if newer.is_empty() {
            return board;
        }
        let shown = Arc::make_mut(&mut board);
        for (index, pull_request) in newer {
            let item = &mut shown.items[index];
            item.pull_request = Some(PullRequest {
                // With no branch here, a merge leaves nothing behind.
                contains_local_head: pull_request.contains_local_head || item.head.is_none(),
                ..pull_request
            });
            place(item, now_unix_ms, shown.stale_after_days);
        }
        board
    }

    /// `list` with each pull request as last read by anyone.
    pub fn show_conversation(
        &self,
        list: &Arc<ConversationPullRequests>,
    ) -> Arc<ConversationPullRequests> {
        let newer = list
            .pull_requests
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((index, self.conversation_row(row)?)))
            .collect::<Vec<_>>();
        let mut list = list.clone();
        if !newer.is_empty() {
            let shown = Arc::make_mut(&mut list);
            for (index, row) in newer {
                shown.pull_requests[index] = row;
            }
        }
        list
    }

    fn conversation_row(&self, row: &ConversationPullRequest) -> Option<ConversationPullRequest> {
        let own = row.pull_request.as_ref()?;
        let (shown, seen) = self.pull_request(own)?;
        let checks = match &seen.checks {
            Some(checks) if !checks.list.is_empty() && shown.checks == Some(checks.counts) => {
                checks.list.clone()
            }
            _ if shown.head_oid == own.head_oid && outcome(&shown) == outcome(own) => {
                row.checks.clone()
            }
            Some(_) => outcome(&shown)
                .map(|outcome| Check {
                    name: "All checks".into(),
                    workflow: String::new(),
                    state: match outcome {
                        CheckOutcome::Passing => CheckState::Passed,
                        CheckOutcome::Pending => CheckState::Pending,
                        CheckOutcome::Failing => CheckState::Failed,
                        CheckOutcome::Cancelled => CheckState::Cancelled,
                        CheckOutcome::Skipped => CheckState::Skipped,
                    },
                    url: format!("{}/checks", shown.url),
                })
                .into_iter()
                .collect(),
            None => Vec::new(),
        };
        Some(ConversationPullRequest {
            observed_at_unix_ms: row.observed_at_unix_ms.max(Some(seen.read.at_unix_ms)),
            // Its lines are those of the head they were counted on.
            diff: row.diff.filter(|_| shown.head_oid == own.head_oid),
            checks,
            pull_request: Some(shown),
            ..row.clone()
        })
    }

    /// Updates a row to the newest read of its pull request, and reports
    /// whether that changed it.
    pub(crate) fn show_sidebar(&self, row: &mut SidebarPullRequest) -> bool {
        let Some(seen) = row
            .reader
            .and_then(|reader| self.seen(reader, row.url.as_str()))
        else {
            return false;
        };
        let newest = &seen.newest;
        let same_head = row.head_oid.as_ref() == Some(&newest.head_oid);
        let verdict = seen.checks.as_ref().and_then(|seen| seen.counts.outcome());
        let checks = match verdict {
            Some(CheckOutcome::Passing | CheckOutcome::Skipped) => CheckStatus::Passing,
            Some(CheckOutcome::Pending) => CheckStatus::Pending,
            Some(CheckOutcome::Failing | CheckOutcome::Cancelled) => CheckStatus::Failing,
            None if same_head => row.checks,
            None => CheckStatus::Unknown,
        };
        let state = Some(match newest.state {
            PullRequestState::Open if newest.draft => WorktreePullRequestState::Draft,
            PullRequestState::Open => WorktreePullRequestState::Open,
            PullRequestState::Closed => WorktreePullRequestState::Closed,
            PullRequestState::Merged => WorktreePullRequestState::Merged,
        });
        if same_head
            && (row.checks, row.state, row.draft) == (checks, state, newest.draft)
            && row.title == newest.title
        {
            return false;
        }
        (row.checks, row.state, row.draft) = (checks, state, newest.draft);
        row.title.clone_from(&newest.title);
        row.head_oid = Some(newest.head_oid.clone());
        true
    }
}

impl Seen {
    /// Whether a surface would show this otherwise than `other`, read times
    /// apart.
    fn shows_otherwise(&self, other: &Self) -> bool {
        let undated = |seen: &Self| PullRequest {
            read: None,
            ..seen.newest.clone()
        };
        let checks = |seen: &Self| {
            seen.checks.clone().map(|checks| SeenChecks {
                at_unix_ms: 0,
                ..checks
            })
        };
        undated(self) != undated(other) || checks(self) != checks(other)
    }
}

fn outcome(pull_request: &PullRequest) -> Option<CheckOutcome> {
    pull_request.checks.and_then(Checks::outcome)
}

fn place(item: &mut Item, now_unix_ms: u64, stale_after_days: u16) {
    let pin = item.pinned.then_some(item.column);
    crate::work::place(item, pin, now_unix_ms, stale_after_days);
}

fn key(url: &str) -> Option<PullRequestKeyOrd> {
    PullRequestKey::from_url(url).ok().map(|key| (&key).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://github.com/acme/widgets/pull/20";

    fn row(url: &str, state: PullRequestState, updated: u32, at: u64) -> PullRequest {
        PullRequest {
            number: 20,
            title: "Retry".into(),
            url: url.into(),
            state,
            draft: false,
            head_oid: "a1".into(),
            contains_local_head: false,
            checks: None,
            review: None,
            updated_at: format!("2026-12-01T00:00:{updated:02}Z"),
            read: Some(Read::new("me", at)),
        }
    }

    fn checked(passed: u32, failed: u32, at: u64) -> PullRequest {
        PullRequest {
            checks: Some(Checks {
                passed,
                failed,
                ..Default::default()
            }),
            ..row(URL, PullRequestState::Open, 1, at)
        }
    }

    fn check(name: &str, state: CheckState) -> Check {
        Check {
            name: name.into(),
            workflow: "ci".into(),
            state,
            url: String::new(),
        }
    }

    fn conversation_row(pull_request: PullRequest, checks: Vec<Check>) -> ConversationPullRequest {
        ConversationPullRequest {
            repository: PullRequestKey::from_url(&pull_request.url)
                .unwrap()
                .repository,
            number: 20,
            relation: crate::work::Relation::Created,
            by_subagent: false,
            current_branch: false,
            observed_at_unix_ms: pull_request.read.map(|read| read.at_unix_ms),
            pull_request: Some(pull_request),
            diff: None,
            checks,
        }
    }

    fn shown(seen: &Observations, row: &PullRequest) -> PullRequest {
        seen.pull_request(row)
            .map_or_else(|| row.clone(), |(shown, _)| shown)
    }

    #[test]
    fn a_read_stands_in_only_for_the_same_pull_request_at_the_same_host() {
        let mut seen = Observations::default();
        seen.take(
            &row(URL, PullRequestState::Merged, 5, 5),
            ChecksRead::Counts,
        );
        for (url, state) in [
            (
                "https://github.com/ACME/Widgets/pull/20",
                PullRequestState::Merged,
            ),
            (
                "https://github.example/acme/widgets/pull/20",
                PullRequestState::Open,
            ),
            (
                "https://github.com:8443/acme/widgets/pull/20",
                PullRequestState::Open,
            ),
            (
                "https://github.com/acme/gadgets/pull/20",
                PullRequestState::Open,
            ),
            (
                "https://github.com/acme/widgets/pull/21",
                PullRequestState::Open,
            ),
        ] {
            let open = row(url, PullRequestState::Open, 1, 1);
            assert_eq!(shown(&seen, &open).state, state, "{url}");
        }
    }

    #[test]
    fn of_one_update_the_later_read_s_checks_show() {
        let mut seen = Observations::default();
        let detail = [check("build", CheckState::Passed)];
        let own = conversation_row(checked(1, 0, 1), detail.to_vec());
        seen.take(
            own.pull_request.as_ref().unwrap(),
            ChecksRead::Each(&detail),
        );
        assert!(seen.conversation_row(&own).is_none());
        // A verdict that agrees replaces nothing more detailed.
        assert!(!seen.take(&checked(1, 0, 2), ChecksRead::Verdict));
        assert_eq!(seen.conversation_row(&own).unwrap().checks, detail);
        // One that disagrees is all that is known.
        assert!(seen.take(&checked(0, 1, 3), ChecksRead::Verdict));
        let failing = seen.conversation_row(&own).unwrap();
        assert_eq!(failing.observed_at_unix_ms, Some(3));
        assert_eq!(failing.checks.len(), 1);
        assert_eq!(failing.checks[0].state, CheckState::Failed);
        // An older read does not bring the pass back.
        assert!(!seen.take(&checked(1, 0, 2), ChecksRead::Each(&detail)));
        // The later read of each says which failed, in one list's time.
        let each = [
            check("lint", CheckState::Failed),
            check("build", CheckState::Passed),
        ];
        assert!(seen.take(&checked(1, 1, 4), ChecksRead::Counts));
        assert!(seen.take(&checked(1, 1, 4), ChecksRead::Each(&each)));
        assert_eq!(seen.conversation_row(&own).unwrap().checks, each);
    }

    #[test]
    fn a_verdict_replaces_only_the_counts_it_contradicts() {
        let counts = |[passed, failed, pending, cancelled, skipped]: [u32; 5]| Checks {
            passed,
            failed,
            pending,
            cancelled,
            skipped,
        };
        let [passing, failing, pending] =
            [[1, 0, 0, 0, 0], [0, 1, 0, 0, 0], [0, 0, 1, 0, 0]].map(counts);
        for (known, agree, contradict) in [
            // GitHub calls a cancelled check a failure, and a skipped one a
            // success.
            ([3, 0, 0, 1, 0], &[failing][..], &[passing, pending][..]),
            ([0, 0, 0, 0, 2], &[passing], &[failing, pending]),
            ([3, 0, 0, 0, 1], &[passing], &[failing, pending]),
            // One failed while another runs.
            ([3, 1, 1, 0, 0], &[failing, pending], &[passing]),
            ([3, 0, 1, 1, 0], &[failing, pending], &[passing]),
            ([3, 0, 1, 0, 0], &[pending], &[failing, passing]),
        ] {
            let known = counts(known);
            let read = |checks, at| PullRequest {
                checks: Some(checks),
                ..checked(0, 0, at)
            };
            for (verdicts, kept) in [(agree, true), (contradict, false)] {
                for &verdict in verdicts {
                    // Whichever of the two was seen first.
                    let mut seen = Observations::default();
                    seen.take(&read(known, 1), ChecksRead::Counts);
                    seen.take(&read(verdict, 2), ChecksRead::Verdict);
                    let mut behind = Observations::default();
                    behind.take(&read(verdict, 2), ChecksRead::Verdict);
                    let expected = Some(if kept { known } else { verdict });
                    for seen in [seen, behind] {
                        assert_eq!(shown(&seen, &read(known, 1)).checks, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn a_review_answered_on_a_pull_request_without_checks_shows() {
        let mut seen = Observations::default();
        let reviewed = |read: PullRequest, review| PullRequest { review, ..read };
        let changes = Some(Review::ChangesRequested);
        let own = reviewed(checked(0, 0, 1), changes);
        seen.take(&own, ChecksRead::Counts);
        let approved = reviewed(
            row(URL, PullRequestState::Open, 2, 2),
            Some(Review::Approved),
        );
        seen.take(&approved, ChecksRead::Verdict);
        assert_eq!(shown(&seen, &own).review, Some(Review::Approved));
        let mut seen = Observations::default();
        seen.take(&own, ChecksRead::Counts);
        // A finished one is listed without its review.
        seen.take(
            &row(URL, PullRequestState::Merged, 2, 2),
            ChecksRead::Verdict,
        );
        assert_eq!(shown(&seen, &own).review, changes);
    }

    #[test]
    fn lines_belong_to_the_head_they_were_counted_on() {
        let mut seen = Observations::default();
        let mut own = conversation_row(checked(1, 0, 1), Vec::new());
        own.diff = Some(crate::work::DiffStat {
            additions: 3,
            deletions: 1,
        });
        seen.take(
            &row(URL, PullRequestState::Merged, 2, 2),
            ChecksRead::Verdict,
        );
        assert_eq!(seen.conversation_row(&own).unwrap().diff, own.diff);
        let pushed = PullRequest {
            head_oid: "b2".into(),
            ..row(URL, PullRequestState::Open, 3, 3)
        };
        seen.take(&pushed, ChecksRead::Verdict);
        assert_eq!(seen.conversation_row(&own).unwrap().diff, None);
    }

    #[test]
    fn checks_belong_to_the_head_they_ran_on() {
        let mut seen = Observations::default();
        let old = checked(1, 0, 1);
        seen.take(&old, ChecksRead::Counts);
        let pushed = PullRequest {
            head_oid: "b2".into(),
            ..row(URL, PullRequestState::Open, 2, 2)
        };
        seen.take(&pushed, ChecksRead::Counts);
        assert_eq!(shown(&seen, &old).checks, None);
        // A late read of the old head.
        seen.take(&checked(0, 1, 3), ChecksRead::Counts);
        assert_eq!(shown(&seen, &pushed), pushed);
        // A finished pull request, listed without them, keeps its head's.
        let built = PullRequest {
            checks: old.checks,
            read: Some(Read::new("me", 4)),
            ..pushed.clone()
        };
        seen.take(&built, ChecksRead::Counts);
        let merged = PullRequest {
            head_oid: "b2".into(),
            ..row(URL, PullRequestState::Merged, 5, 5)
        };
        seen.take(&merged, ChecksRead::Verdict);
        assert_eq!(shown(&seen, &built).checks, built.checks);
        assert_eq!(shown(&seen, &built).state, PullRequestState::Merged);
    }

    #[test]
    fn a_board_read_again_to_the_same_effect_is_left_as_it_is() {
        let mut seen = Observations::default();
        let own = checked(1, 0, 1);
        seen.take(&checked(1, 0, 2), ChecksRead::Verdict);
        let board = Arc::new(Board {
            generated_at_unix_ms: 1,
            stale_after_days: 7,
            projects: Vec::new(),
            items: vec![Item {
                project: "/w".into(),
                project_name: "w".into(),
                key: crate::work::ItemKey::Branch("retry".into()),
                branch: Some("retry".into()),
                worktree: None,
                head: None,
                comparison: None,
                dirty: None,
                pull_request: Some(own),
                linear: None,
                sessions: Vec::new(),
                last_activity: None,
                error: None,
                column: crate::work::Column::InReview,
                derived: crate::work::Column::InReview,
                pinned: false,
            }],
            linear_unavailable: None,
        });
        assert!(Arc::ptr_eq(&seen.show_board(&board, 1), &board));
        // A merge of a branch with nothing here leaves nothing to land, and
        // a pin stands.
        seen.take(
            &row(URL, PullRequestState::Merged, 5, 5),
            ChecksRead::Counts,
        );
        let mut pinned = board.clone();
        let item = &mut Arc::make_mut(&mut pinned).items[0];
        (item.pinned, item.column) = (true, crate::work::Column::InProgress);
        let landed = &seen.show_board(&board, 1).items[0];
        assert_eq!(landed.column, crate::work::Column::Landed);
        let kept = &seen.show_board(&pinned, 1).items[0];
        assert_eq!(kept.column, crate::work::Column::InProgress);
        assert_eq!(kept.derived, crate::work::Column::Landed);
    }

    #[test]
    fn the_longest_unread_are_let_go() {
        let mut seen = Observations::default();
        let count = KEPT as u64 + 1;
        for number in 1..=count {
            let url = format!("https://github.com/acme/widgets/pull/{number}");
            seen.take(
                &row(&url, PullRequestState::Open, 1, number),
                ChecksRead::Counts,
            );
        }
        assert!(seen.0.len() <= KEPT);
        let newest = format!("https://github.com/acme/widgets/pull/{count}");
        let reader = Read::new("me", 0).reader;
        assert!(seen.seen(reader, &newest).is_some());
        assert!(
            seen.seen(reader, "https://github.com/acme/widgets/pull/1")
                .is_none()
        );
    }
}
