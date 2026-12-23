//! Presentation of outstanding news and independently observed live activity.
//! A failed notice is an unread historical fact, not the current turn's fate.

use crate::{agent::ActivityState, ui_controls::Icon};

/// An agent's state as the shell shows it, least to most urgent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    /// Doing nothing itself while a command or other task it left running,
    /// or a subagent's, goes on; what that is, the row's own line says.
    Background,
    Unread,
    Working,
    /// Unread news of a run that ended without its provider saying how:
    /// its work may have finished, partly or not at all, so the user should
    /// look. Not a failure, since nothing is known to have gone wrong, and
    /// less pressing than a limit, which stops the agent until it resets.
    Unconfirmed,
    /// A provider usage limit stops the agent until it resets.
    Limited,
    Failed,
    /// Waiting on the user for something its provider does not name.
    Waiting,
    /// Waiting for the user to answer a question.
    Question,
    /// Waiting for the user to review the plan it made.
    Plan,
    /// Waiting for the user to allow or refuse an action.
    Approval,
}

/// What stands for a state: a glyph, or for work and news, a spinner or a
/// dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Glyph(Icon),
    Spinner,
    Dot,
}

/// The palette a state is drawn in. Only what needs the user is yellow, and
/// only a failure red; work in progress is calm and news is the accent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Activity,
    News,
    Attention,
    Failure,
}

impl Tone {
    pub fn color(self) -> fn(&cosmic::Theme) -> cosmic::iced::Color {
        match self {
            Self::Activity => crate::design::activity_color,
            Self::News => crate::design::accent_color,
            Self::Attention => crate::design::warning_color,
            Self::Failure => crate::design::destructive_color,
        }
    }
}

/// How a state looks wherever an agent's state is shown: its own mark, so it
/// is told apart without its colour, its tone, and what it says on hover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub mark: Mark,
    pub tone: Tone,
    pub label: &'static str,
}

impl State {
    pub const ALL: [Self; 10] = [
        Self::Background,
        Self::Unread,
        Self::Working,
        Self::Unconfirmed,
        Self::Limited,
        Self::Failed,
        Self::Waiting,
        Self::Question,
        Self::Plan,
        Self::Approval,
    ];

    pub const fn look(self) -> Look {
        let (mark, tone, label) = match self {
            Self::Approval => (
                Mark::Glyph(Icon::Permission),
                Tone::Attention,
                "Waiting for your permission",
            ),
            Self::Plan => (
                Mark::Glyph(Icon::Plan),
                Tone::Attention,
                "Waiting for you to review a plan",
            ),
            Self::Question => (
                Mark::Glyph(Icon::Question),
                Tone::Attention,
                "Waiting for your answer",
            ),
            Self::Waiting => (
                Mark::Glyph(Icon::AgentWaiting),
                Tone::Attention,
                "Waiting for your input",
            ),
            Self::Limited => (
                Mark::Glyph(Icon::UsageLimit),
                Tone::Attention,
                "Stopped by a usage limit",
            ),
            Self::Failed => (
                Mark::Glyph(Icon::Error),
                Tone::Failure,
                "Unread failed update",
            ),
            Self::Unconfirmed => (
                Mark::Glyph(Icon::Unconfirmed),
                Tone::Attention,
                "Unread update with an unknown outcome",
            ),
            Self::Working => (Mark::Spinner, Tone::Activity, "Working"),
            Self::Unread => (Mark::Dot, Tone::News, "Unread update"),
            Self::Background => (
                Mark::Glyph(Icon::AgentBackground),
                Tone::Activity,
                "Running something in the background",
            ),
        };
        Look { mark, tone, label }
    }

    /// The label as it reads inside a sentence that names the agent first,
    /// as in "An agent is waiting for your input" or "1 agent waiting for
    /// your input", so every surface says a
    /// state in the same words.
    pub fn in_sentence(self) -> String {
        let label = self.look().label;
        let mut chars = label.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_lowercase().chain(chars).collect()
        })
    }

    /// Whether the agent is held up until the user does something.
    pub const fn waits_on_user(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Question | Self::Plan | Self::Approval
        )
    }

    /// The state a status glyph stands for, where a surface names an agent's
    /// state by its glyph: the look's own glyph, or for work, the still
    /// glyph a spinner replaces.
    pub fn of_glyph(icon: Icon) -> Option<Self> {
        if icon == Icon::AgentWorking {
            return Some(Self::Working);
        }
        Self::ALL
            .into_iter()
            .find(|state| state.look().mark == Mark::Glyph(icon))
    }

    /// The glyph that names this state where a surface passes a state by its
    /// glyph; see [`Self::of_glyph`].
    pub const fn glyph(self) -> Option<Icon> {
        match self.look().mark {
            Mark::Glyph(icon) => Some(icon),
            Mark::Spinner => Some(Icon::AgentWorking),
            Mark::Dot => None,
        }
    }

    /// The state an agent's reported activity alone gives it, if any. One
    /// that only has a turn scheduled is idle until then, and shows its
    /// clock.
    pub const fn of_activity(activity: ActivityState) -> Option<Self> {
        match activity {
            ActivityState::Working => Some(Self::Working),
            ActivityState::Waiting => Some(Self::Waiting),
            ActivityState::Question => Some(Self::Question),
            ActivityState::Plan => Some(Self::Plan),
            ActivityState::Approval => Some(Self::Approval),
            ActivityState::Background | ActivityState::LeftRunning => Some(Self::Background),
            ActivityState::Idle | ActivityState::Scheduled | ActivityState::Unknown => None,
        }
    }
}

/// What an unread update says about how its run ended, beyond its being
/// news, from least to most serious. A card with several says the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Concern {
    /// The run ended without its provider saying how.
    Unconfirmed,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub unread: usize,
    pub working: usize,
    pub failed: usize,
    /// Unread news of runs whose outcome is unknown; see [`State::Unconfirmed`].
    pub unconfirmed: usize,
    /// Agents waiting on the user, whatever for; `approval`, `plan` and
    /// `question` count those whose provider said what for.
    pub waiting: usize,
    pub approval: usize,
    pub plan: usize,
    pub question: usize,
    pub limited: usize,
    /// Agents that do nothing themselves while something they left running
    /// goes on; see [`State::Background`].
    pub background: usize,
}

impl Summary {
    pub fn card(activity: Option<ActivityState>, unread: bool, concern: Option<Concern>) -> Self {
        let working = activity == Some(ActivityState::Working);
        // A turn that ended without an outcome is followed by the next one:
        // once the card works again, that turn's own end will say how it
        // went. A failure still stands, since it says what went wrong.
        let concern = concern
            .filter(|_| unread)
            .filter(|concern| !(working && *concern == Concern::Unconfirmed));
        Self {
            unread: usize::from(unread),
            working: usize::from(working),
            failed: usize::from(concern == Some(Concern::Failed)),
            unconfirmed: usize::from(concern == Some(Concern::Unconfirmed)),
            waiting: usize::from(activity.is_some_and(ActivityState::waits_on_user)),
            approval: usize::from(activity == Some(ActivityState::Approval)),
            plan: usize::from(activity == Some(ActivityState::Plan)),
            question: usize::from(activity == Some(ActivityState::Question)),
            limited: 0,
            background: usize::from(activity.is_some_and(ActivityState::runs_in_background)),
        }
    }

    /// A card whose provider a usage limit stops: whatever the provider last
    /// reported, it is not working, and it cannot carry on until the reset.
    /// The limit is judged from the provider's last failure, so an unread
    /// failure on the card is that limit: it reads as the limit, which only
    /// time or another account lifts, rather than as a red failure.
    pub fn limited(mut self, limited: bool) -> Self {
        if limited {
            self.working = 0;
            self.background = 0;
            self.failed = 0;
            self.limited = 1;
        }
        self
    }

    /// A card whose agent asked for something only the user can grant
    /// outside its provider's own prompts, such as scheduled work. It waits
    /// on the user's approval, which outranks whatever else it reports, and
    /// counts once; its work and its provider's own requests still count.
    pub fn requesting(mut self, requesting: bool) -> Self {
        if requesting {
            self.waiting = 1;
            self.approval = 1;
        }
        self
    }

    pub fn state(self) -> Option<State> {
        if self.approval != 0 {
            Some(State::Approval)
        } else if self.plan != 0 {
            Some(State::Plan)
        } else if self.question != 0 {
            Some(State::Question)
        } else if self.waiting != 0 {
            Some(State::Waiting)
        } else if self.failed != 0 {
            Some(State::Failed)
        } else if self.limited != 0 {
            Some(State::Limited)
        } else if self.unconfirmed != 0 {
            Some(State::Unconfirmed)
        } else if self.working != 0 {
            Some(State::Working)
        } else if self.unread != 0 {
            Some(State::Unread)
        } else if self.background != 0 {
            Some(State::Background)
        } else {
            None
        }
    }

    /// The state a folded project header shows for every row under it: as
    /// [`Self::state`], except that unread news takes the place of work in
    /// progress. The header's unread count already says something inside
    /// wants reading, and a spinner beside it says nothing the user can act
    /// on; the rows under the header still show their work, and the
    /// header's tooltip still counts it. With no news, the spinner stays:
    /// it is then the header's one sign of the work.
    pub fn folded_header_state(self) -> Option<State> {
        match self.state() {
            Some(State::Working) if self.unread != 0 => Some(State::Unread),
            state => state,
        }
    }

    /// What the Attention list puts in front of the user: an agent waiting
    /// for input, an unread failure or unknown outcome, a usage limit, or
    /// unread news. Work in progress alone is not; it waits in its own
    /// section.
    pub fn needs_attention(self) -> bool {
        self.waiting != 0
            || self.failed != 0
            || self.unconfirmed != 0
            || self.limited != 0
            || self.unread != 0
    }

    /// Whether an agent is held up until the user does something: an
    /// approval, a question, a plan to review or an unnamed wait.
    pub fn waits_on_user(self) -> bool {
        self.waiting != 0
    }

    /// The part of the summary that needs the user, without work in
    /// progress, the agents' own or their background's. Where a row is
    /// listed for what needs the user, a spinner would claim the row is
    /// listed for its work instead.
    pub fn without_work(self) -> Self {
        Self {
            working: 0,
            background: 0,
            ..self
        }
    }

    /// Agents working or with something running in their background, and
    /// nothing the user has to act on.
    pub fn only_in_progress(self) -> bool {
        (self.working != 0 || self.background != 0) && !self.needs_attention()
    }

    pub fn activity(self) -> Option<ActivityState> {
        if self.approval != 0 {
            Some(ActivityState::Approval)
        } else if self.plan != 0 {
            Some(ActivityState::Plan)
        } else if self.question != 0 {
            Some(ActivityState::Question)
        } else if self.waiting != 0 {
            Some(ActivityState::Waiting)
        } else if self.working != 0 {
            Some(ActivityState::Working)
        } else if self.background != 0 {
            Some(ActivityState::Background)
        } else {
            None
        }
    }

    pub fn union(&mut self, other: Self) {
        self.unread = self.unread.max(other.unread);
        self.working = self.working.max(other.working);
        self.failed = self.failed.max(other.failed);
        self.unconfirmed = self.unconfirmed.max(other.unconfirmed);
        self.waiting = self.waiting.max(other.waiting);
        // The kinds stay a part of the waits, even where two summaries of
        // one agent disagree on its kind.
        self.approval = self.approval.max(other.approval).min(self.waiting);
        self.plan = self.plan.max(other.plan).min(self.waiting - self.approval);
        self.question = self
            .question
            .max(other.question)
            .min(self.waiting - self.approval - self.plan);
        self.limited = self.limited.max(other.limited);
        self.background = self.background.max(other.background);
    }

    pub fn add(&mut self, other: Self) {
        self.unread += other.unread;
        self.working += other.working;
        self.failed += other.failed;
        self.unconfirmed += other.unconfirmed;
        self.waiting += other.waiting;
        self.approval += other.approval;
        self.plan += other.plan;
        self.question += other.question;
        self.limited += other.limited;
        self.background += other.background;
    }

    /// What `self` counts beyond `other`: the news of a total that rows
    /// drawn on their own do not show. Never below nothing. The kinds of
    /// wait stay a part of the waits left, so a wait `other` names without
    /// its kind is not said again by its kind.
    pub(super) fn without(self, other: Self) -> Self {
        let waiting = self.waiting.saturating_sub(other.waiting);
        let approval = self.approval.saturating_sub(other.approval).min(waiting);
        let plan = self.plan.saturating_sub(other.plan).min(waiting - approval);
        Self {
            unread: self.unread.saturating_sub(other.unread),
            working: self.working.saturating_sub(other.working),
            failed: self.failed.saturating_sub(other.failed),
            unconfirmed: self.unconfirmed.saturating_sub(other.unconfirmed),
            waiting,
            approval,
            plan,
            question: self
                .question
                .saturating_sub(other.question)
                .min(waiting - approval - plan),
            limited: self.limited.saturating_sub(other.limited),
            background: self.background.saturating_sub(other.background),
        }
    }

    pub(super) fn remove(&mut self, other: Self) {
        self.unread -= other.unread;
        self.working -= other.working;
        self.failed -= other.failed;
        self.unconfirmed -= other.unconfirmed;
        self.waiting -= other.waiting;
        self.approval -= other.approval;
        self.plan -= other.plan;
        self.question -= other.question;
        self.limited -= other.limited;
        self.background -= other.background;
    }

    /// The summary in words, each count with its noun, so it reads on its
    /// own after another count: "4 channels, 1 agent working", never "4
    /// channels, 1 working". An agent's state is in its mark's words; see
    /// [`State::in_sentence`].
    pub fn description(self) -> String {
        let counted = |count: usize, noun: &str, what: &str| {
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} {noun}{plural} {what}")
        };
        let agents = |count, state: State| counted(count, "agent", &state.in_sentence());
        let mut parts = Vec::new();
        if self.approval != 0 {
            parts.push(agents(self.approval, State::Approval));
        }
        if self.plan != 0 {
            let mut plan = agents(self.plan, State::Plan);
            if self.plan != 1 {
                // Each agent has a plan of its own.
                plan = plan.replace("a plan", "plans");
            }
            parts.push(plan);
        }
        if self.question != 0 {
            parts.push(agents(self.question, State::Question));
        }
        let unnamed = self
            .waiting
            .saturating_sub(self.approval + self.plan + self.question);
        if unnamed != 0 {
            parts.push(agents(unnamed, State::Waiting));
        }
        if self.failed != 0 {
            parts.push(counted(
                self.failed,
                "conversation",
                "with unread failed updates",
            ));
        }
        if self.limited != 0 {
            parts.push(agents(self.limited, State::Limited));
        }
        if self.unconfirmed != 0 {
            parts.push(counted(
                self.unconfirmed,
                "conversation",
                "with unread updates of unknown outcome",
            ));
        }
        if self.working != 0 {
            parts.push(agents(self.working, State::Working));
        }
        if self.unread != 0 {
            let plural = if self.unread == 1 { "" } else { "s" };
            parts.push(format!("{} unread conversation{plural}", self.unread));
        }
        if self.background != 0 {
            parts.push(agents(self.background, State::Background));
        }
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project header's unread count takes the place of the work spinner,
    /// never of a mark that needs the user, and work with no news keeps it.
    #[test]
    fn folded_header_state_puts_news_before_work_only() {
        let working = Summary {
            working: 2,
            ..Summary::default()
        };
        assert_eq!(working.folded_header_state(), Some(State::Working));
        let news = Summary {
            unread: 2,
            ..working
        };
        assert_eq!(news.state(), Some(State::Working));
        assert_eq!(news.folded_header_state(), Some(State::Unread));
        assert!(news.description().contains("2 agents working"));
        let waiting = Summary {
            waiting: 1,
            question: 1,
            ..news
        };
        assert_eq!(waiting.folded_header_state(), Some(State::Question));
        let failed = Summary { failed: 1, ..news };
        assert_eq!(failed.folded_header_state(), Some(State::Failed));
        assert_eq!(Summary::default().folded_header_state(), None);
    }

    #[test]
    fn attention_rank_preserves_unread_count_beside_live_activity_and_failure() {
        for waiting in [false, true] {
            for failed in [false, true] {
                for working in [false, true] {
                    let summary = Summary {
                        waiting: usize::from(waiting),
                        failed: usize::from(failed),
                        working: usize::from(working),
                        unread: 3,
                        ..Summary::default()
                    };
                    assert_eq!(
                        summary.state(),
                        Some(if waiting {
                            State::Waiting
                        } else if failed {
                            State::Failed
                        } else if working {
                            State::Working
                        } else {
                            State::Unread
                        })
                    );
                    assert!(summary.description().contains("3 unread conversations"));
                }
            }
        }
        assert_eq!(
            Summary::card(None, false, Some(Concern::Failed)).state(),
            None
        );
    }

    #[test]
    fn a_usage_limit_replaces_working_and_its_own_failure_and_yields_to_waiting() {
        let limited = Summary::card(Some(ActivityState::Working), false, None).limited(true);
        assert_eq!(limited.state(), Some(State::Limited));
        assert_eq!(limited.working, 0);
        assert_eq!(limited.activity(), None);
        assert_eq!(limited.description(), "1 agent stopped by a usage limit");
        assert_eq!(
            Summary::card(Some(ActivityState::Working), false, None)
                .limited(false)
                .state(),
            Some(State::Working)
        );
        assert_eq!(
            Summary::card(Some(ActivityState::Waiting), false, None)
                .limited(true)
                .state(),
            Some(State::Waiting)
        );
        let stopped = Summary::card(None, true, Some(Concern::Failed)).limited(true);
        assert_eq!(stopped.state(), Some(State::Limited));
        assert_eq!(stopped.unread, 1);
        let mut worktree = Summary::default();
        worktree.add(limited);
        worktree.add(Summary::card(Some(ActivityState::Working), false, None));
        assert_eq!(worktree.state(), Some(State::Limited));
        assert_eq!(
            worktree.description(),
            "1 agent stopped by a usage limit, 1 agent working"
        );
        worktree.remove(limited);
        assert_eq!(worktree.state(), Some(State::Working));
    }

    /// Unread news of a run without an outcome asks the user to look, below a
    /// failure and a usage limit, is said in a row's description, and leaves
    /// a worktree's total once that card is read.
    #[test]
    fn an_unknown_outcome_ranks_below_a_limit_and_leaves_totals_when_read() {
        let unknown = Summary::card(None, true, Some(Concern::Unconfirmed));
        assert_eq!((unknown.unconfirmed, unknown.failed), (1, 0));
        assert_eq!(unknown.state(), Some(State::Unconfirmed));
        assert!(unknown.needs_attention());
        assert_eq!(
            Summary::card(None, false, Some(Concern::Unconfirmed)).state(),
            None
        );
        assert_eq!(
            unknown.limited(true).state(),
            Some(State::Limited),
            "a limit stops the agent; it says more"
        );
        assert_eq!(
            Summary::card(
                Some(ActivityState::Working),
                true,
                Some(Concern::Unconfirmed)
            )
            .state(),
            Some(State::Working),
            "the next turn will say how it ends"
        );
        let mut worktree = Summary::default();
        worktree.add(unknown);
        worktree.add(Summary::card(None, true, Some(Concern::Failed)));
        assert_eq!(worktree.state(), Some(State::Failed));
        assert_eq!(
            worktree.description(),
            "1 conversation with unread failed updates, \
             1 conversation with unread updates of unknown outcome, 2 unread conversations"
        );
        worktree.remove(Summary::card(None, true, Some(Concern::Failed)));
        assert_eq!(worktree.state(), Some(State::Unconfirmed));
        worktree.remove(unknown);
        assert_eq!(worktree, Summary::default());
    }

    /// Every state has a mark of its own, so it is told apart without its
    /// colour, and only what needs the user takes the attention or failure
    /// tone: work and news never look like a problem.
    #[test]
    fn each_state_has_its_own_mark_and_only_what_needs_the_user_is_toned_as_such() {
        let expected = [
            (
                State::Background,
                Mark::Glyph(Icon::AgentBackground),
                Tone::Activity,
            ),
            (State::Unread, Mark::Dot, Tone::News),
            (State::Working, Mark::Spinner, Tone::Activity),
            (
                State::Unconfirmed,
                Mark::Glyph(Icon::Unconfirmed),
                Tone::Attention,
            ),
            (
                State::Limited,
                Mark::Glyph(Icon::UsageLimit),
                Tone::Attention,
            ),
            (State::Failed, Mark::Glyph(Icon::Error), Tone::Failure),
            (
                State::Waiting,
                Mark::Glyph(Icon::AgentWaiting),
                Tone::Attention,
            ),
            (
                State::Question,
                Mark::Glyph(Icon::Question),
                Tone::Attention,
            ),
            (State::Plan, Mark::Glyph(Icon::Plan), Tone::Attention),
            (
                State::Approval,
                Mark::Glyph(Icon::Permission),
                Tone::Attention,
            ),
        ];
        assert_eq!(expected.map(|(state, ..)| state), State::ALL);
        for (state, mark, tone) in expected {
            let look = state.look();
            assert_eq!((look.mark, look.tone), (mark, tone), "{state:?}");
        }
        let marks: std::collections::HashSet<_> = State::ALL
            .iter()
            .map(|state| format!("{:?}", state.look().mark))
            .collect();
        assert_eq!(marks.len(), State::ALL.len(), "two states share a mark");
        let labels: std::collections::HashSet<_> =
            State::ALL.iter().map(|state| state.look().label).collect();
        assert_eq!(labels.len(), State::ALL.len(), "two states share a label");
        for state in State::ALL {
            if let Some(glyph) = state.glyph() {
                assert_eq!(State::of_glyph(glyph), Some(state));
            }
        }
    }

    /// What a waiting agent waits for comes from its provider's report, and
    /// a permission outranks a plan, which outranks a question, which
    /// outranks a wait no one named.
    #[test]
    fn a_wait_keeps_its_kind_and_the_most_urgent_kind_wins() {
        for (activity, state) in [
            (ActivityState::Approval, State::Approval),
            (ActivityState::Plan, State::Plan),
            (ActivityState::Question, State::Question),
            (ActivityState::Waiting, State::Waiting),
        ] {
            let card = Summary::card(Some(activity), true, Some(Concern::Failed));
            assert_eq!(card.state(), Some(state));
            assert_eq!(card.activity(), Some(activity));
            assert_eq!(State::of_activity(activity), Some(state));
        }
        let mut worktree = Summary::default();
        worktree.add(Summary::card(Some(ActivityState::Waiting), false, None));
        assert_eq!(worktree.state(), Some(State::Waiting));
        worktree.add(Summary::card(Some(ActivityState::Question), false, None));
        assert_eq!(worktree.state(), Some(State::Question));
        let plan = Summary::card(Some(ActivityState::Plan), false, None);
        worktree.add(plan);
        assert_eq!(worktree.state(), Some(State::Plan));
        let approval = Summary::card(Some(ActivityState::Approval), false, None);
        worktree.add(approval);
        assert_eq!(worktree.state(), Some(State::Approval));
        assert_eq!(
            worktree.description(),
            "1 agent waiting for your permission, 1 agent waiting for you to review a plan, \
             1 agent waiting for your answer, 1 agent waiting for your input"
        );
        worktree.remove(approval);
        assert_eq!(worktree.state(), Some(State::Plan));
        worktree.remove(plan);
        assert_eq!(worktree.state(), Some(State::Question));
    }

    /// A wait said elsewhere without its kind is not said again by its kind.
    #[test]
    fn taking_out_waits_takes_their_kinds_with_them() {
        let mut channel = Summary::default();
        channel.add(Summary::card(Some(ActivityState::Approval), false, None));
        channel.add(Summary::card(Some(ActivityState::Question), false, None));
        let unnamed = Summary {
            waiting: 2,
            ..Summary::default()
        };
        assert_eq!(channel.without(unnamed).description(), "");
        let one = Summary {
            waiting: 1,
            ..Summary::default()
        };
        assert_eq!(
            channel.without(one).description(),
            "1 agent waiting for your permission"
        );
        let named = Summary {
            waiting: 1,
            question: 1,
            ..Summary::default()
        };
        assert_eq!(
            channel.without(named).description(),
            "1 agent waiting for your permission"
        );
        let mut planning = Summary::default();
        planning.add(Summary::card(Some(ActivityState::Plan), false, None));
        planning.add(Summary::card(Some(ActivityState::Question), false, None));
        assert_eq!(planning.without(unnamed).description(), "");
        assert_eq!(
            planning.without(named).description(),
            "1 agent waiting for you to review a plan"
        );
        let mut both = planning;
        both.union(Summary::card(Some(ActivityState::Plan), false, None));
        assert_eq!(both, planning, "one agent's plan is counted once");
        both.add(Summary::card(Some(ActivityState::Plan), false, None));
        assert_eq!(
            both.description(),
            "2 agents waiting for you to review plans, 1 agent waiting for your answer"
        );
    }

    /// A count says an agent's state in the words its mark's tooltip says.
    #[test]
    fn every_count_says_an_agent_state_as_its_mark_does() {
        let one = |summary: Summary, state: State| {
            assert_eq!(
                summary.description(),
                format!("1 agent {}", state.in_sentence()),
                "{state:?}"
            );
        };
        let waiting = |summary: Summary| Summary {
            waiting: 1,
            ..summary
        };
        one(
            waiting(Summary {
                approval: 1,
                ..Summary::default()
            }),
            State::Approval,
        );
        one(
            waiting(Summary {
                plan: 1,
                ..Summary::default()
            }),
            State::Plan,
        );
        one(
            waiting(Summary {
                question: 1,
                ..Summary::default()
            }),
            State::Question,
        );
        one(waiting(Summary::default()), State::Waiting);
        one(
            Summary {
                limited: 1,
                ..Summary::default()
            },
            State::Limited,
        );
        one(
            Summary {
                working: 1,
                ..Summary::default()
            },
            State::Working,
        );
        one(
            Summary {
                background: 1,
                ..Summary::default()
            },
            State::Background,
        );
    }

    /// An agent that left something running is not one the user has to look
    /// at, so news, work and every mark of a problem stand before it; and
    /// its mark says what the state's own words say everywhere else.
    #[test]
    fn background_work_is_shown_last_and_asks_for_nothing() {
        let background = Summary::card(Some(ActivityState::Background), false, None);
        assert_eq!(background.state(), Some(State::Background));
        assert_eq!(background.activity(), Some(ActivityState::Background));
        assert!(!background.needs_attention() && background.only_in_progress());
        assert_eq!(background.without_work(), Summary::default());
        assert_eq!(
            Summary::card(Some(ActivityState::LeftRunning), false, None),
            background
        );
        let unread = Summary::card(Some(ActivityState::Background), true, None);
        assert_eq!(unread.state(), Some(State::Unread));
        let mut channel = background;
        channel.add(Summary::card(Some(ActivityState::Working), false, None));
        assert_eq!(channel.state(), Some(State::Working));
        assert_eq!(
            channel.description(),
            "1 agent working, 1 agent running something in the background"
        );
        assert_eq!(
            Some(State::Background.look().label),
            ActivityState::Background.words()
        );
        assert_eq!(
            Summary::card(Some(ActivityState::Scheduled), false, None).state(),
            None
        );
    }
}
