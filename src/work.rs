//! The Work board's shared-library session and settings adapters.

pub mod holders;
pub mod next_step;
pub mod show;

use serde::{Deserialize, Serialize};

use crate::{
    agent::{
        ActivityState, Provider,
        standing::{Evidence, Standing},
    },
    agent_execution::directory::Shown,
    model::TerminalId,
};

pub use cagents_repository::work::{
    ACTIVE_WINDOW_MS, Activity, ActivitySource, Check, CheckOutcome, CheckState, Checks,
    ClearingPlan, Column, Comparison, ConversationIssue, ConversationPullRequest,
    ConversationPullRequests, ConversationWorktree, DAY_MS, DEFAULT_STALE_AFTER_DAYS, DiffStat,
    Dirty, Forge, Head, HeadComparison, IssueState, ItemKey, Keep, LinearTicket,
    MAX_STALE_AFTER_DAYS, PlanClearing, Project, PullRequest, PullRequestState, Read, Relation,
    Removal, RemovalBlocker, RemovalPlan, Removed, Request, Restore, Restored, Review,
    SavedSnapshot, Scope, Size, TicketSource, TranscriptCoverage, WorkSession, Worktree,
    branch_display, branch_identity, branch_name, checks_may_start, first_sentence, last_activity,
    ticket_from_branch,
};

pub type Board = cagents_repository::work::Board<Session>;
pub type Item = cagents_repository::work::Item<Session>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Board(Board),
    Pinned(Box<Item>),
    /// The answer to a subscription: the board as of `revision`.
    Watching {
        revision: u64,
        board: Box<Board>,
    },
    RemovalPlan(Box<RemovalPlan>),
    Removed(Box<Removed>),
    Snapshots(Vec<SavedSnapshot>),
    /// The answer to a conversation's pull request subscription, as of
    /// `revision`.
    WatchingConversation {
        revision: u64,
        pull_requests: Box<ConversationPullRequests>,
    },
    /// Boards published through this revision predate the saved pin.
    PinSaved {
        through_revision: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: TerminalId,
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    pub title: Option<String>,
    pub state: ActivityState,
    /// What goes on for an agent that does nothing itself.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_background_work",
        deserialize_with = "crate::agent::background::since_background_work"
    )]
    pub background: Option<crate::agent::background::Background>,
    /// What it is doing by everything the daemon knows, where it said so. A
    /// board is sent without it: whoever shows one asks for it beside the
    /// board (`agent.standing.v1`).
    #[serde(skip)]
    pub standing: Option<Standing>,
}

impl Session {
    /// What the daemon knows it is doing, where what it last reported says
    /// something false.
    pub fn corrected(&self) -> Option<Standing> {
        self.standing
            .filter(|known| Shown::correcting(self.state, *known).is_some())
    }

    /// What an agent is doing, as far as anyone can tell.
    pub fn doing(&self) -> Standing {
        self.corrected().unwrap_or_else(|| {
            Evidence {
                activity: Some(self.state),
                ..Evidence::default()
            }
            .standing()
        })
    }

    /// Whether it waits for the person, whether or not its provider knows.
    pub fn waits_on_user(&self) -> bool {
        self.state.waits_on_user() || self.standing == Some(Standing::Approval)
    }

    /// Whether it is at work, as far as anyone can tell. One that a usage limit
    /// stopped isn't, though subagents of its may go on.
    pub fn at_work(&self) -> bool {
        self.state.goes_on() && self.standing != Some(Standing::Limited)
    }

    /// Whether a usage limit stopped it with work under way, such as subagents
    /// that go on. It takes the work up again once there is usage.
    pub fn halted_by_limit(&self) -> bool {
        self.state.goes_on() && self.standing == Some(Standing::Limited)
    }

    /// The same as the command line names it. A terminal where no agent has
    /// been observed has nothing to name.
    pub fn shown(&self) -> Option<Shown> {
        let reported = self.state.observed(self.provider)?;
        Some(
            self.standing
                .and_then(|known| Shown::correcting(reported, known))
                .unwrap_or(Shown::Reported(reported)),
        )
    }
}

/// Tells each of `board`'s sessions what it is doing, from the daemon's
/// answer beside it. One the answer leaves out keeps what it reported.
pub fn tell_standings(
    board: &mut Board,
    standings: &std::collections::BTreeMap<TerminalId, Standing>,
) {
    for session in board.items.iter_mut().flat_map(|item| &mut item.sessions) {
        session.standing = standings.get(&session.id).copied();
    }
}

impl cagents_repository::work::WorkSession for Session {
    fn is_live(&self) -> bool {
        // One whose build still runs, or that goes on by itself in an hour,
        // is not done with the work, though nothing shows it at work now.
        match self.state {
            ActivityState::LeftRunning | ActivityState::Scheduled => true,
            state => state.is_unfinished(),
        }
    }

    fn is_agent(&self) -> bool {
        self.provider.is_some()
    }

    fn title(&self) -> Option<&str> {
        self.provider.and(self.title.as_deref())
    }
}

/// The column a card belongs in given its activity and repository facts.
pub fn derive_column(item: &Item, now_unix_ms: u64, stale_after_days: u16) -> Column {
    cagents_repository::work::derive_column(item, now_unix_ms, stale_after_days)
}

/// When the clock alone may next move the card to another column.
pub fn column_changes_at(item: &Item, now_unix_ms: u64, stale_after_days: u16) -> Option<u64> {
    cagents_repository::work::column_changes_at(item, now_unix_ms, stale_after_days)
}

/// Sets the derived column and applies any pin to the displayed column.
pub fn place(item: &mut Item, pin: Option<Column>, now_unix_ms: u64, stale_after_days: u16) {
    cagents_repository::work::place(item, pin, now_unix_ms, stale_after_days);
}

/// Orders cards by newest activity, with stable ties.
pub fn sort(items: &mut [Item]) {
    cagents_repository::work::sort(items);
}

/// The `work_stale_after_days` preference from the settings file at `path`.
/// Only that key is read, so the daemon needs none of the UI's settings model.
/// A missing file or key is the default; a file that exists but cannot be read
/// is an error, so a broken file is reported rather than silently ignored.
pub fn stale_after_days(path: &std::path::Path) -> Result<u16, String> {
    #[derive(Deserialize)]
    struct Preference {
        #[serde(default = "default_stale_after_days")]
        work_stale_after_days: u16,
    }
    fn default_stale_after_days() -> u16 {
        DEFAULT_STALE_AFTER_DAYS
    }
    let document = match std::fs::read_to_string(path) {
        Ok(document) => document,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DEFAULT_STALE_AFTER_DAYS);
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let days = toml::from_str::<Preference>(&document)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?
        .work_stale_after_days;
    Ok(days.clamp(1, MAX_STALE_AFTER_DAYS))
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    #[cfg(unix)]
    use std::ffi::OsStr;

    use super::*;

    const NOW: u64 = 1_800_000_000_000;
    const HOUR: u64 = 60 * 60 * 1000;

    fn item() -> Item {
        Item {
            project: "/repo/.git".into(),
            project_name: "repo".into(),
            key: ItemKey::Branch("feature".into()),
            branch: Some("feature".into()),
            worktree: None,
            head: None,
            comparison: None,
            dirty: None,
            pull_request: None,
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: Column::InProgress,
            derived: Column::InProgress,
            pinned: false,
            head_comparison: None,
            subject: None,
            summary: None,
            size: None,
        }
    }

    fn activity(age: u64, source: ActivitySource) -> Option<Activity> {
        Some(Activity {
            at_unix_ms: NOW - age,
            source,
        })
    }

    fn pull_request(state: PullRequestState, draft: bool) -> PullRequest {
        PullRequest {
            number: 7,
            title: "Feature".into(),
            url: "https://github.com/o/r/pull/7".into(),
            state,
            draft,
            head_oid: "abc".into(),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-10-21T00:00:00Z".into(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        }
    }

    fn session(state: ActivityState) -> Session {
        Session {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: None,
            state,
            background: None,
            standing: None,
        }
    }

    /// Work an agent waits for, or a turn it starts later, keeps its card
    /// active though nothing shows the agent at work.
    #[test]
    fn an_agent_with_something_still_going_keeps_its_card_active() {
        use cagents_repository::work::WorkSession as _;
        for (state, active) in [
            (ActivityState::Working, true),
            (ActivityState::Approval, true),
            (ActivityState::Background, true),
            (ActivityState::LeftRunning, true),
            (ActivityState::Scheduled, true),
            (ActivityState::Idle, false),
            (ActivityState::Unknown, false),
        ] {
            assert_eq!(session(state).is_live(), active, "{state:?}");
        }
    }

    #[test]
    fn work_cards_follow_the_scoped_peer_encoding() {
        use crate::terminal_ipc::{WORKTREE_HEAD_COMPARISON, encoding_for};

        let card = item();
        let has_head_comparison = || {
            serde_json::to_value(&card)
                .unwrap()
                .get("head_comparison")
                .is_some()
        };
        assert!(has_head_comparison());
        encoding_for(WORKTREE_HEAD_COMPARISON - 1, || {
            assert!(!has_head_comparison());
            assert!(encoding_for(WORKTREE_HEAD_COMPARISON, has_head_comparison));
            assert!(!has_head_comparison());
        });
        assert!(has_head_comparison());
    }

    #[test]
    fn sessions_keep_older_provider_and_activity_encodings() {
        use crate::terminal_ipc::{
            ANTIGRAVITY_AND_MUSE, PLAN_WAITS, PROTOCOL_VERSION, decoding_from, encoding_for,
        };

        let session = Session {
            provider: Some(Provider::Muse),
            state: ActivityState::Plan,
            ..session(ActivityState::Plan)
        };
        let encode_for =
            |protocol| encoding_for(protocol, || postcard::to_allocvec(&session).unwrap());
        let read = |protocol| {
            let bytes = encode_for(protocol);
            decoding_from(protocol, || {
                postcard::from_bytes::<Session>(&bytes).unwrap()
            })
        };
        assert_eq!(
            read(ANTIGRAVITY_AND_MUSE - 1),
            Session {
                provider: None,
                state: ActivityState::Waiting,
                ..session.clone()
            }
        );
        assert_eq!(
            read(PLAN_WAITS - 1),
            Session {
                state: ActivityState::Approval,
                ..session.clone()
            }
        );
        assert_eq!(read(PROTOCOL_VERSION), session);
    }

    #[test]
    fn checks_keep_cancelled_and_skipped_distinct_in_outcomes_and_on_the_wire() {
        let mut checks = Checks {
            skipped: 1,
            ..Default::default()
        };
        assert_eq!(checks.outcome(), Some(CheckOutcome::Skipped));
        checks.passed = 2;
        assert_eq!(checks.outcome(), Some(CheckOutcome::Passing));
        checks.cancelled = 3;
        assert_eq!(checks.outcome(), Some(CheckOutcome::Cancelled));
        checks.pending = 4;
        assert_eq!(checks.outcome(), Some(CheckOutcome::Pending));
        checks.failed = 5;
        assert_eq!(checks.outcome(), Some(CheckOutcome::Failing));
        let bytes = postcard::to_allocvec(&checks).unwrap();
        assert_eq!(postcard::from_bytes::<Checks>(&bytes).unwrap(), checks);
        assert_eq!(Checks::default().outcome(), None);
    }

    #[test]
    fn a_working_or_waiting_session_makes_a_card_active_over_everything_else() {
        for state in [ActivityState::Working, ActivityState::Waiting] {
            let mut card = item();
            card.pull_request = Some(pull_request(PullRequestState::Merged, false));
            card.last_activity = activity(40 * 24 * HOUR, ActivitySource::Commit);
            card.sessions = vec![session(ActivityState::Idle), session(state)];
            assert_eq!(derive_column(&card, NOW, 7), Column::Active);
        }
        let mut idle = item();
        idle.sessions = vec![session(ActivityState::Idle)];
        idle.last_activity = activity(10 * 24 * HOUR, ActivitySource::Session);
        assert_eq!(derive_column(&idle, NOW, 7), Column::Stale);
    }

    #[test]
    fn a_recent_local_change_is_active_but_a_just_merged_branch_is_landed() {
        let mut card = item();
        card.last_activity = activity(2 * HOUR, ActivitySource::Files);
        assert_eq!(derive_column(&card, NOW, 7), Column::Active);
        card.last_activity = activity(4 * HOUR, ActivitySource::Files);
        assert_eq!(derive_column(&card, NOW, 7), Column::InProgress);

        let mut merged = item();
        merged.last_activity = activity(HOUR, ActivitySource::Commit);
        merged.pull_request = Some(pull_request(PullRequestState::Merged, false));
        assert_eq!(derive_column(&merged, NOW, 7), Column::Landed);
        // Anything local beyond the merge keeps it out of Landed.
        merged.dirty = Some(Dirty {
            paths: 1,
            conflicted: 0,
            newest_modified_at_unix_ms: Some(NOW - HOUR),
        });
        assert_eq!(derive_column(&merged, NOW, 7), Column::Active);
        merged.dirty = None;
        merged.pull_request.as_mut().unwrap().contains_local_head = false;
        assert_eq!(derive_column(&merged, NOW, 7), Column::Active);

        // A worktree must have read clean, not merely failed to read.
        merged.pull_request.as_mut().unwrap().contains_local_head = true;
        merged.worktree = Some(Worktree {
            path: "/repo/.worktrees/feature".into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        });
        assert_eq!(derive_column(&merged, NOW, 7), Column::Active);
        merged.dirty = Some(Dirty::default());
        assert_eq!(derive_column(&merged, NOW, 7), Column::Landed);
    }

    #[test]
    fn forge_only_activity_never_makes_a_card_active() {
        let mut card = item();
        card.pull_request = Some(pull_request(PullRequestState::Open, false));
        card.last_activity = activity(HOUR, ActivitySource::PullRequest);
        assert_eq!(derive_column(&card, NOW, 7), Column::InReview);
    }

    #[test]
    fn stale_follows_the_configured_days_and_ranks_above_review() {
        let mut card = item();
        card.pull_request = Some(pull_request(PullRequestState::Open, false));
        card.last_activity = activity(3 * 24 * HOUR, ActivitySource::Commit);
        assert_eq!(derive_column(&card, NOW, 7), Column::InReview);
        assert_eq!(derive_column(&card, NOW, 2), Column::Stale);
        // Zero is treated as one day rather than making every card stale.
        card.last_activity = activity(12 * HOUR, ActivitySource::Commit);
        assert_eq!(derive_column(&card, NOW, 0), Column::InReview);
    }

    #[test]
    fn a_change_to_its_pull_request_keeps_old_work_from_going_stale() {
        let mut card = item();
        card.last_activity = activity(30 * 24 * HOUR, ActivitySource::Commit);
        card.pull_request = Some(PullRequest {
            // Two days before `NOW`.
            updated_at: "2027-01-13T08:00:00Z".into(),
            ..pull_request(PullRequestState::Open, false)
        });
        assert_eq!(card.touched_at_unix_ms(), Some(NOW - 48 * HOUR));
        assert_eq!(derive_column(&card, NOW, 7), Column::InReview);
        assert_eq!(
            column_changes_at(&card, NOW, 7),
            Some(NOW + 5 * 24 * HOUR + 1)
        );
        // It is still not a change made here, however recent.
        assert_eq!(derive_column(&card, NOW - 47 * HOUR, 7), Column::InReview);

        // A date GitHub did not send leaves what happened here to say.
        card.pull_request.as_mut().unwrap().updated_at = String::new();
        assert_eq!(card.touched_at_unix_ms(), Some(NOW - 30 * 24 * HOUR));
        assert_eq!(derive_column(&card, NOW, 7), Column::Stale);
    }

    #[test]
    fn work_goes_by_the_best_words_anyone_has_for_it() {
        let mut card = item();
        card.key = ItemKey::Branch("fix/redirect".into());
        assert_eq!(card.words(), None);
        assert_eq!(card.title(), "fix/redirect");
        let titled = |provider, title: &str| Session {
            provider,
            title: Some(title.into()),
            ..session(ActivityState::Idle)
        };
        // A shell's title is where it is, not what the work is.
        card.sessions = vec![titled(None, "~/repo")];
        assert_eq!(card.words(), None);
        card.sessions
            .push(titled(Some(crate::agent::Provider::Claude), "Redirects"));
        assert_eq!(card.title(), "Redirects");
        card.subject = Some("fix: keep the query on a redirect".into());
        assert_eq!(card.title(), "fix: keep the query on a redirect");
        card.pull_request = Some(PullRequest {
            title: "Redirects keep their query".into(),
            ..pull_request(PullRequestState::Merged, false)
        });
        assert_eq!(card.title(), "Redirects keep their query");
    }

    #[test]
    fn an_open_pull_request_counts_its_own_changes() {
        let size = |additions| {
            Some(Size {
                additions,
                ..Size::default()
            })
        };
        let mut card = item();
        card.size = size(3);
        assert_eq!(card.size(), size(3));
        card.pull_request = Some(pull_request(PullRequestState::Open, false));
        assert_eq!(card.size(), size(3), "GitHub has not said");
        card.pull_request.as_mut().unwrap().size = size(5);
        assert_eq!(card.size(), size(5));
        // Commits made after it merged are not in it.
        card.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
        assert_eq!(card.size(), size(3));
    }

    #[test]
    fn candidates_are_open_pull_requests_and_work_nothing_else_has() {
        let project = Project {
            repository: "/repo/.git".into(),
            name: "repo".into(),
            root: Some("/repo".into()),
            base: Some("origin/main".into()),
            scanned_at_unix_ms: None,
            scan_error: None,
            forge: Forge::NotGitHub,
        };
        let ahead = |ahead| {
            Some(Comparison {
                base: "origin/main".into(),
                ahead,
                behind: 3,
            })
        };
        let changed = |paths| {
            Some(Dirty {
                paths,
                ..Dirty::default()
            })
        };
        let listed = |item: &Item| item.is_candidate(&project);

        // Commits or uncommitted changes of its own make a branch one.
        let mut branch = item();
        assert!(!listed(&branch));
        (branch.comparison, branch.dirty) = (ahead(0), changed(0));
        branch.sessions = vec![session(ActivityState::Working)];
        assert!(!listed(&branch), "an agent that has made nothing yet");
        branch.comparison = ahead(1);
        assert!(listed(&branch));
        (branch.comparison, branch.dirty) = (ahead(0), changed(2));
        assert!(listed(&branch));

        // An open pull request always is, with or without a branch here.
        for draft in [false, true] {
            let mut open = item();
            open.pull_request = Some(PullRequest {
                contains_local_head: !draft,
                ..pull_request(PullRequestState::Open, draft)
            });
            assert!(listed(&open));
        }
        // One that ended ends the work with it, down to files left behind,
        // until there are commits it never had.
        for state in [PullRequestState::Merged, PullRequestState::Closed] {
            let mut ended = item();
            (ended.comparison, ended.dirty) = (ahead(4), changed(1));
            ended.pull_request = Some(pull_request(state, false));
            assert!(!listed(&ended));
            ended.pull_request.as_mut().unwrap().contains_local_head = false;
            assert!(listed(&ended));
        }

        // What work lands on is not work, in whichever checkout.
        for primary in [true, false] {
            let mut checkout = item();
            checkout.branch = Some("main".into());
            checkout.worktree = Some(Worktree {
                path: "/repo".into(),
                primary,
                locked: false,
                created_at_unix_ms: None,
            });
            (checkout.comparison, checkout.dirty) = (ahead(2), changed(5));
            assert!(!listed(&checkout));
            checkout.branch = Some("fix/main".into());
            assert!(listed(&checkout));

            // With no default branch known, the primary checkout stands for
            // it, and only uncommitted changes can be told.
            let unknown = Project {
                base: None,
                ..project.clone()
            };
            checkout.comparison = None;
            assert_eq!(checkout.is_candidate(&unknown), !primary);
        }

        // A detached head is nobody's until an agent is in it.
        let mut detached = item();
        detached.branch = None;
        (detached.comparison, detached.dirty) = (ahead(2), changed(0));
        assert!(!listed(&detached));
        detached.sessions = vec![Session {
            provider: None,
            ..session(ActivityState::Idle)
        }];
        assert!(!listed(&detached), "a shell is not an agent");
        detached.sessions = vec![session(ActivityState::Idle)];
        assert!(listed(&detached));
    }

    #[test]
    fn a_default_branch_is_known_by_its_own_name_and_its_remotes() {
        let project = |base: Option<&str>| Project {
            repository: "/repo/.git".into(),
            name: "repo".into(),
            root: None,
            base: base.map(str::to_owned),
            scanned_at_unix_ms: None,
            scan_error: None,
            forge: Forge::Pending,
        };
        assert!(project(Some("origin/main")).is_default_branch("main"));
        assert!(project(Some("main")).is_default_branch("main"));
        assert!(project(Some("origin/release/next")).is_default_branch("release/next"));
        assert!(!project(Some("origin/release/next")).is_default_branch("next"));
        assert!(!project(None).is_default_branch("main"));
    }

    #[test]
    fn drafts_closed_drafts_and_plain_branches_are_in_progress() {
        for pull_request in [
            Some(pull_request(PullRequestState::Open, true)),
            Some(pull_request(PullRequestState::Closed, true)),
            Some(pull_request(PullRequestState::Closed, false)),
            None,
        ] {
            let mut card = item();
            card.pull_request = pull_request;
            card.last_activity = activity(24 * HOUR, ActivitySource::Commit);
            assert_eq!(derive_column(&card, NOW, 7), Column::InProgress);
        }
    }

    #[test]
    fn a_pin_overrides_the_derived_column_and_is_reported() {
        let mut card = item();
        card.last_activity = activity(HOUR, ActivitySource::Commit);
        place(&mut card, Some(Column::Stale), NOW, 7);
        assert_eq!(
            (card.column, card.derived, card.pinned),
            (Column::Stale, Column::Active, true)
        );
        place(&mut card, None, NOW, 7);
        assert_eq!(
            (card.column, card.derived, card.pinned),
            (Column::Active, Column::Active, false)
        );
    }

    #[test]
    fn last_activity_ignores_a_base_commit_and_falls_back_to_creation() {
        let head = Head {
            oid: "abc".into(),
            committed_at_unix_ms: Some(NOW - HOUR),
        };
        let at_base = Comparison {
            base: "origin/main".into(),
            ahead: 0,
            behind: 3,
        };
        assert_eq!(
            last_activity(
                Some(&head),
                Some(&at_base),
                None,
                None,
                Some(NOW - 2 * HOUR)
            ),
            activity(2 * HOUR, ActivitySource::Created)
        );
        let ahead = Comparison {
            ahead: 2,
            ..at_base.clone()
        };
        assert_eq!(
            last_activity(Some(&head), Some(&ahead), None, None, Some(NOW - 2 * HOUR)),
            activity(HOUR, ActivitySource::Commit)
        );
        let dirty = Dirty {
            paths: 2,
            conflicted: 0,
            newest_modified_at_unix_ms: Some(NOW - 60_000),
        };
        assert_eq!(
            last_activity(
                Some(&head),
                Some(&ahead),
                Some(&dirty),
                Some(NOW - 120_000),
                None
            ),
            activity(60_000, ActivitySource::Files)
        );
        assert_eq!(
            last_activity(
                Some(&head),
                Some(&ahead),
                Some(&dirty),
                Some(NOW - 1_000),
                None
            ),
            activity(1_000, ActivitySource::Session)
        );
        assert_eq!(last_activity(None, None, None, None, None), None);
        assert_eq!(
            last_activity(None, None, None, Some(NOW - 2 * HOUR), Some(NOW - HOUR)),
            Some(Activity {
                at_unix_ms: NOW - HOUR,
                source: ActivitySource::Created
            }),
            "an earlier checkout's agent at the same path"
        );
    }

    #[test]
    fn boards_sort_newest_first_with_unknown_activity_last_and_stable_ties() {
        let mut items = [
            (None, "a"),
            (Some(5 * HOUR), "b"),
            (Some(HOUR), "d"),
            (Some(HOUR), "c"),
        ]
        .map(|(age, name)| {
            let mut card = item();
            card.key = ItemKey::Branch(name.into());
            card.last_activity = age.and_then(|age| activity(age, ActivitySource::Commit));
            card
        });
        sort(&mut items);
        assert_eq!(
            items.iter().map(Item::label).collect::<Vec<_>>(),
            ["c", "d", "b", "a"]
        );
    }

    #[test]
    fn ticket_identifiers_are_read_only_from_linear_style_branch_names() {
        for (branch, expected) in [
            ("fix/team-123-display", Some("TEAM-123")),
            ("developer/team-456-search", Some("TEAM-456")),
            ("eng-12", Some("ENG-12")),
            ("fix/browser-refresh-20261019", None),
            ("audit/v2-release-20261020", None),
            ("feat/activity-comments", None),
            ("main", None),
            ("x-1-short-team", None),
            ("team-0123-leading-zero", None),
            ("team-1234567-too-long", None),
        ] {
            assert_eq!(ticket_from_branch(branch).as_deref(), expected, "{branch}");
        }
    }

    #[test]
    fn columns_parse_from_either_separator_and_round_trip() {
        for column in Column::ALL {
            assert_eq!(column.as_str().parse::<Column>(), Ok(column));
            assert_eq!(
                column.as_str().replace('_', "-").parse::<Column>(),
                Ok(column)
            );
        }
        assert_eq!("started".parse::<Column>(), Ok(Column::InProgress));
        assert!("done".parse::<Column>().is_err());
    }

    #[test]
    fn item_keys_round_trip_through_storage() {
        for key in [
            ItemKey::Branch("fix/a:b".into()),
            ItemKey::Worktree("/repo/.worktrees/x".into()),
        ] {
            assert_eq!(ItemKey::from_storage_key(&key.storage_key()), Some(key));
        }
        assert_eq!(ItemKey::from_storage_key("branch:"), None);
        assert_eq!(ItemKey::from_storage_key("worktree:relative"), None);
        assert_eq!(ItemKey::from_storage_key("other"), None);
    }

    #[test]
    fn stale_days_come_from_settings_with_a_default_and_bounds() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        assert_eq!(stale_after_days(&path), Ok(DEFAULT_STALE_AFTER_DAYS));
        std::fs::write(&path, "theme = \"dark\"\n").unwrap();
        assert_eq!(stale_after_days(&path), Ok(DEFAULT_STALE_AFTER_DAYS));
        std::fs::write(&path, "work_stale_after_days = 14\n").unwrap();
        assert_eq!(stale_after_days(&path), Ok(14));
        std::fs::write(&path, "work_stale_after_days = 0\n").unwrap();
        assert_eq!(stale_after_days(&path), Ok(1));
        std::fs::write(&path, "work_stale_after_days = \"soon\"\n").unwrap();
        assert!(stale_after_days(&path).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn branch_identities_round_trip_bytes_without_aliasing_display_labels() {
        use std::os::unix::ffi::OsStrExt;
        let raw = OsStr::from_bytes(b"legacy-\xff");
        let identity = branch_identity(raw);
        assert_eq!(branch_name(&identity), raw);
        assert_ne!(identity, branch_identity(OsStr::new("legacy-\u{fffd}")));
        assert_eq!(branch_name(&format!("{identity}:checkout")), raw);
        assert_eq!(branch_display(&branch_name(&identity)), r"legacy-\xFF");
        assert_eq!(
            ItemKey::from_storage_key(&ItemKey::Branch(identity.clone()).storage_key()),
            Some(ItemKey::Branch(identity))
        );
    }

    #[cfg(unix)]
    #[test]
    fn branch_display_preserves_valid_utf8_and_escapes_each_invalid_byte() {
        use std::os::unix::ffi::OsStrExt;

        for (bytes, expected) in [
            (b"legacy-\xff".as_slice(), r"legacy-\xFF"),
            ("legacy-\u{fffd}".as_bytes(), "legacy-\u{fffd}"),
            (b"legacy-\xf0\x90\x80", r"legacy-\xF0\x90\x80"),
            (
                b"caf\xc3\xa9-\xff-\xe6\x9e\x9d-\xe2\x82",
                "café-\\xFF-枝-\\xE2\\x82",
            ),
        ] {
            assert_eq!(branch_display(OsStr::from_bytes(bytes)), expected);
        }
    }
}
