//! The newest a window has seen of each pull request, whichever reader saw it.
//!
//! A window polls the pull requests of its projects, and its daemon reads the
//! Work board's and each inspected conversation's on schedules of its own. One
//! reader can be behind, or failing, while another has read a pull request
//! since. Every surface therefore shows whether a pull request is open, its
//! head and its title as last read by any of them, so no two disagree, and no
//! reader asks GitHub for anything more.
//!
//! The newest read is the one GitHub dates latest (`updatedAt`), so one that
//! arrives late never hides a newer one. A read stands in only for others made
//! with the same credentials, of the same pull request at the same host.
//!
//! Checks and reviews are read in different detail by each reader, and checks
//! move without `updatedAt`, so each surface keeps the ones it read for as
//! long as they are of the head and of the open or finished pull request it
//! shows.

use crate::{
    github_identity::PullRequestKey,
    pull_request_signals::PullRequestKeyOrd,
    sidebar::{CheckStatus, SidebarPullRequest},
    ui_controls::WorktreePullRequestState,
    work::{
        Board, ConversationPullRequest, ConversationPullRequests, Item, PullRequest,
        PullRequestState, Read,
    },
};
use std::{collections::HashMap, sync::Arc};

/// Pull requests kept; beyond these the longest unread go first.
const KEPT: usize = 4096;

/// The last known state and its confirmation deadline. Older daemons may
/// supply the row's observation date without the credential-scoped read.
pub fn conversation_state(
    row: &ConversationPullRequest,
) -> Option<(WorktreePullRequestState, u64)> {
    let pull_request = row.pull_request.as_ref()?;
    let state = WorktreePullRequestState::from_work(pull_request);
    Some((state, state.confirmed_until(conversation_confirmed_at(row))))
}

pub fn conversation_confirmed_at(row: &ConversationPullRequest) -> Option<u64> {
    let pull_request = row.pull_request.as_ref()?;
    pull_request
        .read
        .map(Read::state_confirmed_at)
        .or(row.observed_at_unix_ms)
}

#[derive(Debug, Clone, Default)]
pub struct Observations(HashMap<(u64, PullRequestKeyOrd), Arc<Seen>>);

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    updated: Option<jiff::Timestamp>,
    read: Read,
    newest: Lifecycle,
}

/// What every surface shows alike of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lifecycle {
    title: String,
    state: PullRequestState,
    draft: bool,
    head_oid: String,
    updated_at: String,
}

impl Lifecycle {
    fn of(row: &PullRequest) -> Self {
        Self {
            title: row.title.clone(),
            state: row.state,
            draft: row.draft,
            head_oid: row.head_oid.clone(),
            updated_at: row.updated_at.clone(),
        }
    }

    fn of_listed(found: &crate::github::PullRequest) -> Self {
        Self {
            title: found.title.clone(),
            state: found.work_state(),
            draft: found.is_draft,
            head_oid: found.head_ref_oid.clone(),
            updated_at: found.updated_at.clone(),
        }
    }

    fn matches(&self, row: &PullRequest) -> bool {
        self.title == row.title
            && self.state == row.state
            && self.draft == row.draft
            && self.head_oid == row.head_oid
            && self.updated_at == row.updated_at
    }

    fn open(&self) -> bool {
        self.state == PullRequestState::Open
    }
}

impl Observations {
    /// Takes the pull requests a window read, as each was read. Reports, as
    /// every taker does, whether any pull request now shows otherwise.
    pub fn take_listed<'a>(
        &mut self,
        read: impl IntoIterator<Item = (&'a crate::github::PullRequest, Option<Read>)>,
    ) -> bool {
        read.into_iter().fold(false, |changed, (found, read)| {
            self.take(read, found.url.as_str(), &found.updated_at, || {
                Lifecycle::of_listed(found)
            }) | changed
        })
    }

    pub fn take_board(&mut self, board: &Board) -> bool {
        let rows = board
            .items
            .iter()
            .filter_map(|item| item.pull_request.as_ref());
        rows.fold(false, |changed, row| self.take_row(row) | changed)
    }

    pub fn take_conversation(&mut self, list: &ConversationPullRequests) -> bool {
        let rows = list
            .pull_requests
            .iter()
            .filter_map(|row| row.pull_request.as_ref());
        rows.fold(false, |changed, row| self.take_row(row) | changed)
    }

    fn take_row(&mut self, row: &PullRequest) -> bool {
        self.take(row.read, &row.url, &row.updated_at, || Lifecycle::of(row))
    }

    fn take(
        &mut self,
        read: Option<Read>,
        url: &str,
        updated_at: &str,
        newest: impl FnOnce() -> Lifecycle,
    ) -> bool {
        let (Some(mut read), Some(key)) = (read, key(url)) else {
            return false;
        };
        let key = (read.reader, key);
        let updated = updated_at.parse().ok();
        let before = self.0.get(&key);
        let older_payload = before.is_some_and(|known| {
            (known.updated, known.read.at_unix_ms) >= (updated, read.at_unix_ms)
        });
        if older_payload
            && before.is_some_and(|known| {
                known.updated != updated
                    || known.read.state_confirmed_at() >= read.state_confirmed_at()
            })
        {
            return false;
        }
        let newest = newest();
        if let Some(known) = before {
            if known.newest == newest {
                let confirmed = known
                    .read
                    .state_confirmed_at()
                    .max(read.state_confirmed_at());
                read = (if older_payload { known.read } else { read })
                    .with_state_confirmation(confirmed);
            } else if older_payload {
                return false;
            }
        }
        let changed = before.is_none_or(|known| {
            known.newest != newest
                || lifecycle_state(&known.newest)
                    .confirmed_until(Some(known.read.state_confirmed_at()))
                    <= read.state_confirmed_at()
        });
        self.0.insert(
            key,
            Arc::new(Seen {
                updated,
                read,
                newest,
            }),
        );
        self.prune();
        changed
    }

    fn prune(&mut self) {
        if self.0.len() <= KEPT {
            return;
        }
        let mut reads = self
            .0
            .values()
            .map(|seen| seen.read.state_confirmed_at())
            .collect::<Vec<_>>();
        reads.sort_unstable();
        let oldest = reads[KEPT / 4];
        self.0
            .retain(|_, seen| seen.read.state_confirmed_at() > oldest);
    }

    fn seen(&self, reader: u64, url: &str) -> Option<&Seen> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&(reader, key(url)?)).map(Arc::as_ref)
    }

    /// `row` as the newest read of its pull request has it, when that is
    /// otherwise.
    fn pull_request(&self, row: &PullRequest) -> Option<PullRequest> {
        let own_read = row.read?;
        let seen = self.seen(own_read.reader, &row.url)?;
        let read = own_read.with_state_confirmation(seen.read.state_confirmed_at());
        let newest = &seen.newest;
        if newest.matches(row) {
            return (own_read != read).then(|| PullRequest {
                read: Some(read),
                ..row.clone()
            });
        }
        let same_head = row.head_oid == newest.head_oid;
        let same_phase = (row.state == PullRequestState::Open) == newest.open();
        let newest = newest.clone();
        Some(PullRequest {
            title: newest.title,
            state: newest.state,
            draft: newest.draft,
            head_oid: newest.head_oid,
            updated_at: newest.updated_at,
            contains_local_head: row.contains_local_head && same_head,
            checks: row.checks.filter(|_| same_head && same_phase),
            review: row.review.filter(|_| same_phase),
            read: Some(read),
            ..row.clone()
        })
    }

    /// `board` with each card's pull request as last read by anyone.
    pub fn show_board(&self, board: &Arc<Board>, now_unix_ms: u64) -> Arc<Board> {
        let newer = board
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let row = item.pull_request.as_ref()?;
                Some((index, self.pull_request(row)?))
            })
            .collect::<Vec<_>>();
        let mut board = board.clone();
        if newer.is_empty() {
            return board;
        }
        let shown = Arc::make_mut(&mut board);
        for (index, pull_request) in newer {
            let item = &mut shown.items[index];
            let lifecycle_changed = item.pull_request.as_ref().is_some_and(|own| {
                own.state != pull_request.state
                    || own.draft != pull_request.draft
                    || own.head_oid != pull_request.head_oid
            });
            item.pull_request = Some(PullRequest {
                // With no branch here, a merge leaves nothing behind.
                contains_local_head: pull_request.contains_local_head
                    || (lifecycle_changed && item.head.is_none()),
                ..pull_request
            });
            if lifecycle_changed {
                place(item, now_unix_ms, shown.stale_after_days);
            }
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
        let shown = self.pull_request(own)?;
        let checks = if shown.checks == own.checks {
            row.checks.clone()
        } else {
            Vec::new()
        };
        Some(ConversationPullRequest {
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
        let Some(own_read) = row.read else {
            return false;
        };
        let Some(seen) = self.seen(own_read.reader, row.url.as_str()) else {
            return false;
        };
        let read = own_read.with_state_confirmation(seen.read.state_confirmed_at());
        let newest = &seen.newest;
        let same_head = row.head_oid.as_ref() == Some(&newest.head_oid);
        let own_open = matches!(
            row.state,
            Some(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
        );
        let checks = if same_head && own_open == newest.open() {
            row.checks
        } else {
            CheckStatus::Unknown
        };
        let state = Some(lifecycle_state(newest));
        if same_head
            && (row.checks, row.state, row.draft) == (checks, state, newest.draft)
            && row.title == newest.title
            && own_read == read
        {
            return false;
        }
        (row.checks, row.state, row.draft) = (checks, state, newest.draft);
        row.title.clone_from(&newest.title);
        row.head_oid = Some(newest.head_oid.clone());
        row.read = Some(read);
        true
    }
}

fn lifecycle_state(lifecycle: &Lifecycle) -> WorktreePullRequestState {
    match lifecycle.state {
        PullRequestState::Open if lifecycle.draft => WorktreePullRequestState::Draft,
        PullRequestState::Open => WorktreePullRequestState::Open,
        PullRequestState::Closed => WorktreePullRequestState::Closed,
        PullRequestState::Merged => WorktreePullRequestState::Merged,
    }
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
    use crate::work::{Check, CheckState, Checks, Review};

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
            diff: Some(crate::work::DiffStat {
                additions: 3,
                deletions: 1,
            }),
            checks,
        }
    }

    fn shown(seen: &Observations, row: &PullRequest) -> PullRequest {
        seen.pull_request(row).unwrap_or_else(|| row.clone())
    }

    #[test]
    fn a_read_stands_in_only_for_the_same_pull_request_at_the_same_host() {
        let mut seen = Observations::default();
        seen.take_row(&row(URL, PullRequestState::Merged, 5, 5));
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
    fn each_surface_keeps_its_own_checks_while_they_still_apply() {
        let detail = [Check {
            name: "build".into(),
            workflow: "ci".into(),
            state: CheckState::Pending,
            url: String::new(),
        }];
        let own = PullRequest {
            checks: Some(Checks {
                pending: 1,
                ..Default::default()
            }),
            review: Some(Review::Approved),
            ..row(URL, PullRequestState::Open, 1, 1)
        };
        let listed = conversation_row(own.clone(), detail.to_vec());
        let sidebar = || {
            let mut row = SidebarPullRequest::new(
                crate::model::ProjectId::new(),
                20,
                "Retry".into(),
                URL.parse().unwrap(),
                "retry".into(),
                None,
                false,
                CheckStatus::Pending,
            )
            .read_by(own.read);
            row.state = Some(WorktreePullRequestState::Open);
            row.head_oid = Some("a1".into());
            row
        };
        let retitled = PullRequest {
            title: "Retry twice".into(),
            ..row(URL, PullRequestState::Open, 2, 2)
        };
        let pushed = PullRequest {
            head_oid: "b2".into(),
            ..retitled.clone()
        };
        let merged = row(URL, PullRequestState::Merged, 2, 2);
        for (newest, checks, review, lines) in [
            // Nothing of it moved but its title.
            (&retitled, true, true, true),
            (&pushed, false, true, false),
            // No check is left running on a finished one.
            (&merged, false, false, true),
        ] {
            let mut seen = Observations::default();
            assert!(seen.take_row(newest));
            let board = shown(&seen, &own);
            assert_eq!(board.checks, own.checks.filter(|_| checks));
            assert_eq!(board.review, own.review.filter(|_| review));
            let inspector = seen.conversation_row(&listed).unwrap();
            assert_eq!(
                inspector.checks.as_slice(),
                if checks { &detail[..] } else { &[] }
            );
            assert_eq!(inspector.diff.is_some(), lines);
            assert_eq!(inspector.observed_at_unix_ms, Some(1));
            assert_eq!(inspector.pull_request.unwrap(), board);
            let mut project = sidebar();
            assert!(seen.show_sidebar(&mut project));
            assert_eq!(project.title, newest.title);
            assert_eq!(project.checks == CheckStatus::Pending, checks);
            assert!(!seen.show_sidebar(&mut project));
        }
        // Checks move without `updatedAt`: another's later read of the same
        // update leaves what each surface read itself.
        let mut seen = Observations::default();
        seen.take_row(&own);
        let later = PullRequest {
            checks: None,
            review: None,
            read: Some(Read::new("me", 2)),
            ..own.clone()
        };
        assert!(!seen.take_row(&later));
        let board = seen.pull_request(&own).unwrap();
        let projected = own.read.map(|read| read.with_state_confirmation(2));
        assert_eq!(board.read, projected);
        assert_eq!(board.checks, own.checks);
        assert_eq!(board.review, own.review);
        let inspector = seen.conversation_row(&listed).unwrap();
        assert_eq!(inspector.observed_at_unix_ms, listed.observed_at_unix_ms);
        assert_eq!(inspector.checks, listed.checks);
        assert_eq!(inspector.pull_request.unwrap(), board);
        let mut project = sidebar();
        assert!(seen.show_sidebar(&mut project));
        assert_eq!(project.read, projected);
        assert_eq!(project.checks, CheckStatus::Pending);
        assert!(!seen.take_row(&later));
    }

    #[test]
    fn a_probe_of_an_older_payload_can_confirm_only_the_same_lifecycle() {
        let mut seen = Observations::default();
        let own = row(URL, PullRequestState::Open, 1, 2);
        assert!(seen.take_row(&own));
        let at = WorktreePullRequestState::Open.confirmed_until(Some(2));
        let probe = Read::new("me", 1).with_state_confirmation(at);
        let mut stale = row(URL, PullRequestState::Closed, 1, 1);
        stale.read = Some(probe);
        assert!(!seen.take_row(&stale));
        assert!(seen.pull_request(&own).is_none());
        stale.state = PullRequestState::Open;
        assert!(seen.take_row(&stale));
        let shown = seen.pull_request(&own).unwrap().read.unwrap();
        assert_eq!(shown.at_unix_ms, 2);
        assert_eq!(shown.state_confirmed_at(), at);
    }

    #[test]
    fn an_older_read_changes_nothing() {
        let mut seen = Observations::default();
        assert!(seen.take_row(&row(URL, PullRequestState::Open, 7, 7)));
        // Asked for later, but of an older state, as a lagging search is.
        assert!(!seen.take_row(&row(URL, PullRequestState::Closed, 5, 9)));
        let own = row(URL, PullRequestState::Closed, 5, 9);
        assert_eq!(shown(&seen, &own).state, PullRequestState::Open);
    }

    #[test]
    fn a_board_read_again_to_the_same_effect_is_left_as_it_is() {
        let mut seen = Observations::default();
        let own = row(URL, PullRequestState::Open, 1, 1);
        seen.take_row(&row(URL, PullRequestState::Open, 1, 2));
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
        seen.take_row(&row(URL, PullRequestState::Merged, 5, 5));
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
            seen.take_row(&row(&url, PullRequestState::Open, 1, number));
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
