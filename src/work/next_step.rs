//! What comes next for each piece of work, for the person who handed it over:
//! whether it needs them, is ready to merge, or goes on without them.
//!
//! Everything that shows work asks here, so that the window, the command line
//! and the phone say the same of it.

use super::{
    CheckOutcome, Checks, Item, PullRequest, PullRequestState, Review, Session, checks_may_start,
    holders::{Contributor, SendBack, Standing},
};
use crate::agent_execution::directory::UsageLimit;

/// How long what GitHub said of a pull request's checks stands. While someone
/// looks at the work, the daemon reads the checks of their own pull requests
/// again every five minutes, at its next poll, and may take two more to say that
/// nothing else changed. It reads those of someone else's again before they are
/// this old where [`turns_on_checks`]. An older read failed or was never
/// repeated.
pub const FRESH_FOR_MS: u64 = 8 * 60 * 1000;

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
    /// It changed so lately that its checks may not have started.
    ChecksMayStart,
    /// Whether everything here is pushed is still being found out.
    Comparing,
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
    let agents = || {
        item.sessions
            .iter()
            .filter(|session| session.provider.is_some())
    };
    // One that moved on to another conversation says nothing of this work.
    let holder = holder.filter(|holder| !holder.moved_on);
    let holder_is = |standing| holder.is_some_and(|holder| holder.state == standing);
    if agents().any(Session::waits_on_user) || holder_is(Standing::Waiting) {
        return Some(NextStep::NeedsYou(Need::Answer));
    }
    // Something an agent left running, such as a server, holds nothing up.
    if agents().any(Session::at_work)
        || holder.is_some_and(|holder| holder.state.at_work())
        || holder_is(Standing::Background)
    {
        return Some(NextStep::UnderWay(Going::AtWork));
    }
    let pull_request = item.pull_request.as_ref();
    if pull_request.is_some_and(|pull_request| pull_request.state != PullRequestState::Open) {
        return None;
    }
    if let Some(problem) = sent_back.filter(|problem| problem.needs_you()) {
        return Some(NextStep::NeedsYou(Need::Problem(problem.clone())));
    }
    // An agent on it that isn't its holder can be stopped with work under way.
    if holder_is(Standing::Limited) || agents().any(Session::halted_by_limit) {
        let limit = holder
            .filter(|holder| holder.state == Standing::Limited)
            .and_then(|holder| holder.limit.clone());
        return Some(NextStep::UnderWay(Going::Limited(limit)));
    }
    if sent_back == Some(&SendBack::Sent) {
        return Some(NextStep::UnderWay(Going::SentBack));
    }
    let pull_request = pull_request.filter(|pull_request| pull_request.ready())?;
    Some(
        against(pull_request, sent_back)
            .or_else(|| unsettled(item, pull_request, now_unix_ms))
            .unwrap_or(NextStep::ReadyToMerge(Ready {
                reviewed: pull_request.review == Some(Review::Approved),
                checked: pull_request.checks.and_then(Checks::outcome).is_some(),
            })),
    )
}

/// Whether the next step for `pull_request`, once no agent is on it, depends
/// on having read its checks lately: nothing else already stands against it.
pub fn turns_on_checks(pull_request: &PullRequest) -> bool {
    pull_request.ready() && against(pull_request, None).is_none()
}

/// What GitHub last said stands against an open `pull_request` that no agent
/// is on. It stands until GitHub says otherwise, however long ago that was.
fn against(pull_request: &PullRequest, sent_back: Option<&SendBack>) -> Option<NextStep> {
    if pull_request.review == Some(Review::ChangesRequested) {
        return Some(NextStep::NeedsYou(Need::ChangesRequested));
    }
    if pull_request.mergeable == Some(false) {
        return Some(NextStep::NeedsYou(Need::Conflicts));
    }
    let checks = pull_request.checks?;
    match checks.outcome()? {
        CheckOutcome::Failing => Some(match sent_back {
            Some(fails @ SendBack::FailsOnBase { .. }) => {
                NextStep::UnderWay(Going::FailsOnBase(fails.clone()))
            }
            _ => NextStep::NeedsYou(Need::ChecksFailed(checks.failed)),
        }),
        CheckOutcome::Cancelled => Some(NextStep::NeedsYou(Need::ChecksCancelled)),
        CheckOutcome::Pending | CheckOutcome::Passing | CheckOutcome::Skipped => None,
    }
}

/// What keeps an open `pull_request` with nothing against it from being ready:
/// something that is unknown, still runs or is still to come.
fn unsettled(item: &Item, pull_request: &PullRequest, now_unix_ms: u64) -> Option<NextStep> {
    let unread = Some(NextStep::UnderWay(Going::Unread));
    let read = pull_request
        .read
        .is_some_and(|read| now_unix_ms.saturating_sub(read.checks_at_unix_ms) <= FRESH_FOR_MS);
    let (Some(checks), true) = (pull_request.checks, read) else {
        return unread;
    };
    if checks.pending > 0 {
        return Some(NextStep::UnderWay(Going::ChecksRunning(checks.pending)));
    }
    if checks.outcome().is_none()
        && checks_may_start(pull_request.updated_at_unix_ms(), now_unix_ms)
    {
        return Some(NextStep::UnderWay(Going::ChecksMayStart));
    }
    // A branch that is only on GitHub has nothing here to push.
    if item.head.is_some() {
        let unpushed = match item.head_comparison {
            Some(compared) => compared.unpushed,
            // A daemon before the comparison says only this much.
            None => Some(!pull_request.contains_local_head),
        };
        match unpushed {
            Some(true) => return Some(NextStep::NeedsYou(Need::Unpushed)),
            None if !pull_request.contains_local_head => {
                return Some(NextStep::UnderWay(Going::Comparing));
            }
            Some(false) | None => {}
        }
    }
    if pull_request.review == Some(Review::Required) {
        return Some(NextStep::UnderWay(Going::AwaitsReview));
    }
    if pull_request.mergeable.is_none() {
        return unread;
    }
    None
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
            Self::ChecksMayStart => "Waits to see whether checks start".into(),
            Self::Comparing => "Finding out whether everything is pushed".into(),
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
        work::{Head, HeadComparison, ItemKey, Read, Relation},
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

    /// One whose branch is here too, with a commit GitHub doesn't have for all
    /// the pull request says.
    fn here(head_comparison: Option<HeadComparison>) -> Item {
        let mut item = with(|it| it.contains_local_head = false);
        item.head = Some(Head {
            oid: "def".into(),
            committed_at_unix_ms: None,
        });
        item.head_comparison = head_comparison;
        item
    }

    fn agent(state: ActivityState) -> Session {
        Session {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: None,
            state,
            background: None,
            standing: None,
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
        // GitHub confirms a list without a word on whether its checks ran again.
        let confirmed = Read {
            at_unix_ms: NOW,
            ..Read::new("someone", NOW - FRESH_FOR_MS - 1)
        };
        assert_eq!(alone(&with(|it| it.read = Some(confirmed))), unread);
        assert_eq!(read_ago(FRESH_FOR_MS), READY);
        // What stood against it still does, for all that is known.
        let old = with(|it| {
            it.read = None;
            it.mergeable = Some(false);
        });
        assert_eq!(alone(&old), Some(NextStep::NeedsYou(Need::Conflicts)));
        // Right after a push, no checks may mean none yet.
        let pushed = |ago| {
            let mut item = with(|it| it.checks = Some(Checks::default()));
            let updated = item.pull_request.as_ref().unwrap().updated_at_unix_ms();
            let now = updated.unwrap() + ago;
            item.pull_request.as_mut().unwrap().read = Some(Read::new("someone", now));
            next_step(&item, None, None, now).unwrap()
        };
        assert_eq!(pushed(60_000), NextStep::UnderWay(Going::ChecksMayStart));
        assert_eq!(pushed(3_600_000).heading(), "Ready to merge");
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
            (here(None), Need::Unpushed),
        ] {
            assert_eq!(alone(&item), Some(NextStep::NeedsYou(need)));
        }

        let compared = |unpushed| {
            alone(&here(Some(HeadComparison {
                unpushed,
                unpulled: Some(true),
            })))
        };
        assert_eq!(
            compared(Some(true)),
            Some(NextStep::NeedsYou(Need::Unpushed))
        );
        assert_eq!(compared(None), Some(NextStep::UnderWay(Going::Comparing)));
        // Commits that are only on GitHub are merged with the rest, and so is
        // a branch that is only there.
        assert_eq!(compared(Some(false)), READY);
        assert_eq!(alone(&with(|it| it.contains_local_head = false)), READY);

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
        // It asked to save a command and went on, or finished.
        for state in [ActivityState::Idle, ActivityState::Working] {
            let mut item = ready();
            item.sessions = vec![Session {
                standing: Some(crate::agent::standing::Standing::Approval),
                ..agent(state)
            }];
            assert_eq!(alone(&item), answer, "{state:?}");
        }
        // A server left running, or an agent that is done, holds nothing up.
        assert_eq!(step(ActivityState::LeftRunning), READY);
        assert_eq!(step(ActivityState::Idle), READY);

        // Its holder can work elsewhere than in its checkout.
        let held = |state| next_step(&ready(), Some(&holder(state)), None, NOW);
        for state in [Standing::Working, Standing::Stopping] {
            assert_eq!(held(state), at_work, "{state:?}");
        }
        assert_eq!(held(Standing::Waiting), answer);
        assert_eq!(
            held(Standing::Limited),
            Some(NextStep::UnderWay(Going::Limited(None)))
        );
        assert_eq!(held(Standing::Background), at_work);
        assert_eq!(held(Standing::LeftRunning), READY);
        assert_eq!(held(Standing::Closed), READY);
        let moved_on = Contributor {
            moved_on: true,
            ..holder(Standing::Waiting)
        };
        assert_eq!(next_step(&ready(), Some(&moved_on), None, NOW), READY);

        // One a usage limit stopped goes on once there is usage again, though
        // subagents of its still work.
        let mut limited = ready();
        limited.sessions = vec![Session {
            standing: Some(crate::agent::standing::Standing::Limited),
            ..agent(ActivityState::Working)
        }];
        assert_eq!(
            next_step(&limited, Some(&holder(Standing::Limited)), None, NOW),
            Some(NextStep::UnderWay(Going::Limited(None)))
        );
        // Whether or not the daemon counts it as the one that holds the work.
        assert_eq!(
            alone(&limited),
            Some(NextStep::UnderWay(Going::Limited(None)))
        );
        limited.sessions[0].state = ActivityState::Approval;
        assert_eq!(alone(&limited), answer);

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
            assert_eq!(alone(&done), None, "{state:?}");
            // Its branch can be used again.
            done.sessions = vec![agent(ActivityState::Question)];
            assert_eq!(alone(&done), Some(NextStep::NeedsYou(Need::Answer)));
        }
        let mut branch = ready();
        branch.pull_request = None;
        assert_eq!(alone(&branch), None);
        branch.sessions = vec![agent(ActivityState::Working)];
        assert_eq!(alone(&branch), Some(NextStep::UnderWay(Going::AtWork)));
    }
}
