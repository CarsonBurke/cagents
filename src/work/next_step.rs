//! What comes next for each piece of work, for the person who handed it over:
//! whether it needs them, is ready to merge, or goes on without them.
//!
//! Everything that shows work asks here, so that the window, the command line
//! and the phone say the same of it.

use super::{
    CheckOutcome, Item, PullRequest, PullRequestState, Review,
    holders::{Contributor, SendBack, Standing},
};
use crate::agent_execution::directory::UsageLimit;

/// How long what GitHub said of a pull request stands. While someone looks at
/// the work, the daemon confirms their own pull requests far more often, so an
/// older read of one failed or was never repeated. It asks after someone
/// else's more rarely, and those are unread in between.
pub const FRESH_FOR_MS: u64 = 5 * 60 * 1000;

/// What comes next for a piece of work, in the order it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    /// Nothing more happens until the person does something.
    NeedsYou(Need),
    /// Merging is all that is left.
    ReadyToMerge(Ready),
    /// It goes on without the person.
    UnderWay(Going),
}

/// What a piece of work needs the person for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// Its agent waits for their answer.
    Answer,
    /// Its agent gave up on its problems, or was never given them.
    Problem(SendBack),
    ChangesRequested,
    Conflicts,
    ChecksFailed(u32),
    /// Checks that were cancelled prove nothing.
    ChecksCancelled,
    /// Merging now would leave out commits that are only on this computer.
    Unpushed,
}

/// What to know of a pull request that can be merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ready {
    /// Whether someone approved it. One the repository wants reviewed is not
    /// ready before.
    pub reviewed: bool,
    /// Whether there are checks, all of which passed or had nothing to do.
    pub checked: bool,
}

/// What a piece of work goes on with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Going {
    /// An agent works on it.
    AtWork,
    /// Its agent was told of its problems.
    SentBack,
    /// Its agent goes on once its account has usage left.
    Limited(Option<UsageLimit>),
    /// A check that fails without its changes too.
    FailsOnBase(SendBack),
    ChecksRunning(u32),
    /// The repository wants a review that it hasn't had.
    AwaitsReview,
    /// What GitHub says of it is not known, or too old to go by.
    Unread,
}

/// What comes next for `item`, whose holder and problems the daemon
/// [reports](super::holders::Holders) beside it. `None` where nothing is under
/// way and nothing waits: merged or closed work, a draft, or a branch without
/// a pull request, that no agent is on.
pub fn next_step(
    item: &Item,
    holder: Option<&Contributor>,
    sent_back: Option<&SendBack>,
    now_unix_ms: u64,
) -> Option<NextStep> {
    let pull_request = item.pull_request.as_ref();
    if pull_request.is_some_and(|pull_request| pull_request.state != PullRequestState::Open) {
        return None;
    }
    let agents = || {
        item.sessions
            .iter()
            .filter(|session| session.provider.is_some())
            .map(|session| session.state)
    };
    let holder_is = |standing| holder.is_some_and(|holder| holder.state == standing);
    if agents().any(|state| state.waits_on_user()) || holder_is(Standing::Waiting) {
        return Some(NextStep::NeedsYou(Need::Answer));
    }
    // Something an agent left running, such as a server, holds nothing up.
    if agents().any(|state| state.goes_on()) || holder_is(Standing::Working) {
        return Some(NextStep::UnderWay(Going::AtWork));
    }
    if let Some(problem) = sent_back.filter(|problem| problem.needs_you()) {
        return Some(NextStep::NeedsYou(Need::Problem(problem.clone())));
    }
    if holder_is(Standing::Limited) {
        let limit = holder.and_then(|holder| holder.limit.clone());
        return Some(NextStep::UnderWay(Going::Limited(limit)));
    }
    if sent_back == Some(&SendBack::Sent) {
        return Some(NextStep::UnderWay(Going::SentBack));
    }
    let pull_request = pull_request.filter(|pull_request| pull_request.ready())?;
    Some(standing(item, pull_request, sent_back, now_unix_ms))
}

/// What comes next for an open `pull_request` that no agent is on.
fn standing(
    item: &Item,
    pull_request: &PullRequest,
    sent_back: Option<&SendBack>,
    now_unix_ms: u64,
) -> NextStep {
    let read = pull_request
        .read
        .is_some_and(|read| now_unix_ms.saturating_sub(read.at_unix_ms) <= FRESH_FOR_MS);
    let (Some(checks), true) = (pull_request.checks, read) else {
        return NextStep::UnderWay(Going::Unread);
    };
    if pull_request.review == Some(Review::ChangesRequested) {
        return NextStep::NeedsYou(Need::ChangesRequested);
    }
    if pull_request.mergeable == Some(false) {
        return NextStep::NeedsYou(Need::Conflicts);
    }
    let outcome = checks.outcome();
    match outcome {
        Some(CheckOutcome::Failing) => {
            return match sent_back {
                Some(fails @ SendBack::FailsOnBase { .. }) => {
                    NextStep::UnderWay(Going::FailsOnBase(fails.clone()))
                }
                _ => NextStep::NeedsYou(Need::ChecksFailed(checks.failed)),
            };
        }
        Some(CheckOutcome::Pending) => {
            return NextStep::UnderWay(Going::ChecksRunning(checks.pending));
        }
        Some(CheckOutcome::Cancelled) => return NextStep::NeedsYou(Need::ChecksCancelled),
        Some(CheckOutcome::Passing | CheckOutcome::Skipped) | None => {}
    }
    let unpushed = item
        .head_comparison
        .and_then(|comparison| comparison.unpushed)
        .unwrap_or(!pull_request.contains_local_head);
    if unpushed {
        return NextStep::NeedsYou(Need::Unpushed);
    }
    if pull_request.review == Some(Review::Required) {
        return NextStep::UnderWay(Going::AwaitsReview);
    }
    if pull_request.mergeable.is_none() {
        return NextStep::UnderWay(Going::Unread);
    }
    NextStep::ReadyToMerge(Ready {
        reviewed: pull_request.review == Some(Review::Approved),
        checked: outcome.is_some(),
    })
}

impl NextStep {
    /// The heading its row stands under.
    pub const fn heading(&self) -> &'static str {
        match self {
            Self::NeedsYou(_) => "Needs you",
            Self::ReadyToMerge(_) => "Ready to merge",
            Self::UnderWay(_) => "Under way",
        }
    }

    /// Why it stands there, for its row.
    pub fn reason(&self) -> String {
        match self {
            Self::NeedsYou(need) => need.reason(),
            Self::ReadyToMerge(ready) => ready.reason().into(),
            Self::UnderWay(going) => going.reason(),
        }
    }
}

impl Need {
    fn reason(&self) -> String {
        match self {
            Self::Answer => "Its agent waits for your answer".into(),
            Self::Problem(problem) => {
                let label = problem.label().unwrap_or_default();
                let label = label.strip_prefix("Needs you: ").unwrap_or(&label);
                sentence(label)
            }
            Self::ChangesRequested => "A reviewer asks for changes".into(),
            Self::Conflicts => "Conflicts with the branch it goes into".into(),
            Self::ChecksFailed(1) => "1 check failed".into(),
            Self::ChecksFailed(count) => format!("{count} checks failed"),
            Self::ChecksCancelled => "Its checks were cancelled".into(),
            Self::Unpushed => "Has commits that aren't pushed".into(),
        }
    }
}

impl Ready {
    const fn reason(self) -> &'static str {
        match (self.reviewed, self.checked) {
            (true, true) => "Approved, checks passed",
            (true, false) => "Approved, no checks",
            (false, true) => "Not reviewed, checks passed",
            (false, false) => "Not reviewed, no checks",
        }
    }
}

impl Going {
    fn reason(&self) -> String {
        match self {
            Self::AtWork => "An agent works on it".into(),
            Self::SentBack => "Sent back to its agent".into(),
            // The limit says when it resets, which each view tells in its own
            // reader's time.
            Self::Limited(_) => "Goes on once its account has usage left".into(),
            Self::FailsOnBase(fails) => sentence(&fails.label().unwrap_or_default()),
            Self::ChecksRunning(1) => "1 check is running".into(),
            Self::ChecksRunning(count) => format!("{count} checks are running"),
            Self::AwaitsReview => "Waits for a review".into(),
            Self::Unread => "Waits for GitHub to say how it stands".into(),
        }
    }
}

/// `label` as it reads at the start of a line.
fn sentence(label: &str) -> String {
    let mut rest = label.chars();
    rest.next()
        .map(|first| first.to_uppercase().chain(rest).collect())
        .unwrap_or_default()
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::{
        agent::{ActivityState, Provider},
        agent_execution::Lineage,
        model::TerminalId,
        work::{Checks, HeadComparison, ItemKey, Read, Relation, Session},
    };

    const NOW: u64 = 1_800_000_000_000;

    fn passed() -> Checks {
        Checks {
            passed: 3,
            ..Default::default()
        }
    }

    /// An open pull request GitHub was just asked about, with nothing against
    /// it and no agent on it.
    fn ready() -> Item {
        Item {
            project: "/repo/.git".into(),
            project_name: "repo".into(),
            key: ItemKey::Branch("feature".into()),
            branch: Some("feature".into()),
            worktree: None,
            head: None,
            comparison: None,
            dirty: None,
            pull_request: Some(PullRequest {
                number: 7,
                title: "Feature".into(),
                url: "https://github.com/o/r/pull/7".into(),
                state: PullRequestState::Open,
                draft: false,
                head_oid: "abc".into(),
                contains_local_head: true,
                checks: Some(passed()),
                review: Some(Review::Approved),
                updated_at: "2026-10-21T00:00:00Z".into(),
                read: Some(Read::new("someone", NOW - 1000)),
                size: None,
                created_at: Some("2026-10-20T00:00:00Z".into()),
                mergeable: Some(true),
            }),
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: crate::work::Column::InReview,
            derived: crate::work::Column::InReview,
            pinned: false,
            head_comparison: None,
            subject: None,
            summary: None,
            size: None,
        }
    }

    fn with(change: impl FnOnce(&mut PullRequest)) -> Item {
        let mut item = ready();
        change(item.pull_request.as_mut().unwrap());
        item
    }

    fn agent(state: ActivityState) -> Session {
        Session {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: None,
            state,
            background: None,
        }
    }

    fn holder(state: Standing) -> Contributor {
        let session = TerminalId::new();
        Contributor {
            session,
            lineage: Lineage(session),
            provider: Some(Provider::Claude),
            title: None,
            state,
            account: None,
            limit: None,
            cache: None,
            relation: Relation::Pushed,
            first_at_unix_ms: 0,
            last_at_unix_ms: 0,
            by_subagent: false,
            moved_on: false,
        }
    }

    fn alone(item: &Item) -> Option<NextStep> {
        next_step(item, None, None, NOW)
    }

    const READY: Option<NextStep> = Some(NextStep::ReadyToMerge(Ready {
        reviewed: true,
        checked: true,
    }));

    #[test]
    fn a_pull_request_with_nothing_against_it_is_ready_and_says_what_it_lacks() {
        assert_eq!(alone(&ready()), READY);
        for (review, checks, says) in [
            (Some(Review::Approved), passed(), "Approved, checks passed"),
            (None, passed(), "Not reviewed, checks passed"),
            (None, Checks::default(), "Not reviewed, no checks"),
            (
                Some(Review::Approved),
                Checks::default(),
                "Approved, no checks",
            ),
        ] {
            let step = alone(&with(|pull_request| {
                pull_request.review = review;
                pull_request.checks = Some(checks);
            }))
            .unwrap();
            assert_eq!(step.heading(), "Ready to merge");
            assert_eq!(step.reason(), says);
        }
    }

    #[test]
    fn nothing_is_ready_on_what_is_unknown_old_or_still_running() {
        let unread = Some(NextStep::UnderWay(Going::Unread));
        assert_eq!(alone(&with(|it| it.checks = None)), unread);
        assert_eq!(alone(&with(|it| it.read = None)), unread);
        assert_eq!(alone(&with(|it| it.mergeable = None)), unread);
        let read_ago = |ago| alone(&with(|it| it.read = Some(Read::new("someone", NOW - ago))));
        assert_eq!(read_ago(FRESH_FOR_MS), READY);
        assert_eq!(read_ago(FRESH_FOR_MS + 1), unread);
        assert_eq!(
            alone(&with(|it| it.checks = Some(Checks {
                pending: 1,
                ..passed()
            }))),
            Some(NextStep::UnderWay(Going::ChecksRunning(1)))
        );
        assert_eq!(
            alone(&with(|it| it.review = Some(Review::Required))),
            Some(NextStep::UnderWay(Going::AwaitsReview))
        );
    }

    #[test]
    fn what_stands_against_it_needs_the_person_where_no_agent_has_it() {
        let failing = |it: &mut PullRequest| {
            it.checks = Some(Checks {
                failed: 2,
                ..passed()
            });
        };
        for (item, need) in [
            (
                with(|it| it.review = Some(Review::ChangesRequested)),
                Need::ChangesRequested,
            ),
            (with(|it| it.mergeable = Some(false)), Need::Conflicts),
            (with(failing), Need::ChecksFailed(2)),
            (
                with(|it| {
                    it.checks = Some(Checks {
                        cancelled: 1,
                        ..passed()
                    });
                }),
                Need::ChecksCancelled,
            ),
            (with(|it| it.contains_local_head = false), Need::Unpushed),
        ] {
            assert_eq!(alone(&item), Some(NextStep::NeedsYou(need)));
        }

        // Commits that are only on GitHub are merged with the rest.
        let mut behind = with(|it| it.contains_local_head = false);
        behind.head_comparison = Some(HeadComparison {
            unpushed: Some(false),
            unpulled: Some(true),
        });
        assert_eq!(alone(&behind), READY);

        let base = SendBack::FailsOnBase {
            check: "test".into(),
            base: "main".into(),
        };
        let step = next_step(&with(failing), None, Some(&base), NOW).unwrap();
        assert_eq!(step.heading(), "Under way");
        assert_eq!(step.reason(), "`test` fails on main too");
    }

    #[test]
    fn an_agent_on_it_comes_before_what_github_says() {
        let step = |state| {
            let mut item = ready();
            item.sessions = vec![agent(state)];
            next_step(&item, None, None, NOW)
        };
        let at_work = Some(NextStep::UnderWay(Going::AtWork));
        let answer = Some(NextStep::NeedsYou(Need::Answer));
        assert_eq!(step(ActivityState::Working), at_work);
        assert_eq!(step(ActivityState::Background), at_work);
        assert_eq!(step(ActivityState::Question), answer);
        assert_eq!(step(ActivityState::Approval), answer);
        // A server left running, or an agent that is done, holds nothing up.
        assert_eq!(step(ActivityState::LeftRunning), READY);
        assert_eq!(step(ActivityState::Idle), READY);

        // Its holder can work elsewhere than in its checkout.
        let held = |state| next_step(&ready(), Some(&holder(state)), None, NOW);
        assert_eq!(held(Standing::Working), at_work);
        assert_eq!(held(Standing::Waiting), answer);
        assert_eq!(
            held(Standing::Limited),
            Some(NextStep::UnderWay(Going::Limited(None)))
        );
        assert_eq!(held(Standing::Closed), READY);

        // A shell says nothing of the work.
        let mut shell = ready();
        shell.sessions = vec![Session {
            provider: None,
            ..agent(ActivityState::Working)
        }];
        assert_eq!(alone(&shell), READY);
    }

    #[test]
    fn problems_wait_for_whoever_has_them() {
        let conflicts = with(|it| it.mergeable = Some(false));
        let sent = |sent_back, agent| next_step(&conflicts, agent, Some(&sent_back), NOW).unwrap();
        assert_eq!(
            sent(SendBack::Sent, None),
            NextStep::UnderWay(Going::SentBack)
        );
        let gave_up = SendBack::Conflicts {
            base: "main".into(),
            tries: 2,
        };
        let step = sent(gave_up.clone(), None);
        assert_eq!(step.heading(), "Needs you");
        assert_eq!(step.reason(), "Still conflicts with main after two tries");
        // One it works on again is not the person's yet.
        assert_eq!(
            sent(gave_up, Some(&holder(Standing::Working))),
            NextStep::UnderWay(Going::AtWork)
        );
    }

    #[test]
    fn work_nobody_is_on_and_nothing_waits_for_has_no_next_step() {
        assert_eq!(alone(&with(|it| it.draft = true)), None);
        for state in [PullRequestState::Merged, PullRequestState::Closed] {
            let mut done = with(|it| it.state = state);
            done.sessions = vec![agent(ActivityState::Working)];
            assert_eq!(alone(&done), None, "{state:?}");
        }
        let mut branch = ready();
        branch.pull_request = None;
        assert_eq!(alone(&branch), None);
        branch.sessions = vec![agent(ActivityState::Working)];
        assert_eq!(alone(&branch), Some(NextStep::UnderWay(Going::AtWork)));
    }
}
