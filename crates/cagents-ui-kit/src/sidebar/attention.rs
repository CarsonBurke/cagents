//! Presentation of outstanding news and independently observed live activity.
//! Something needs the user, something failed, or something is new, in that
//! order: a failure stays until it is dealt with, and news only until read.

use crate::{
    agent::{
        ActivityState,
        standing::{Evidence, Failure, Standing},
    },
    chat::unfinished::Fact,
    ui_controls::Icon,
};

/// An agent's state as the shell shows it, least to most urgent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    /// Doing nothing itself while a command or other task it left running,
    /// or a subagent's, goes on; what that is, the row's own line says.
    Background,
    /// Out of usage, and going on by itself once there is some again. It asks
    /// nothing of the person, unlike [`Self::Limited`].
    UsageWait,
    Unread,
    Working,
    /// Unread news of a run that ended without its provider saying how:
    /// its work may have finished, partly or not at all, so the user should
    /// look. Not a failure, since nothing is known to have gone wrong, and
    /// less pressing than a limit, which stops the agent until it resets.
    Unconfirmed,
    /// A provider usage limit stops the agent, and it won't go on by itself.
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

/// The palette a state is drawn in. Yellow is reserved for agents that can't
/// go on without the user: those waiting on them, and those a usage limit
/// stopped for good. Red is for failures, calm for work in progress, the
/// accent for unread updates (both finished and with an unknown outcome), and
/// the muted ink of an informative icon for what asks nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Quiet,
    Activity,
    News,
    Attention,
    Failure,
}

impl Tone {
    pub fn color(self) -> fn(&cosmic::Theme) -> cosmic::iced::Color {
        match self {
            Self::Quiet => crate::design::muted_icon_color,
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
    pub const ALL: [Self; 11] = [
        Self::Background,
        Self::UsageWait,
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
                "Out of usage",
            ),
            Self::UsageWait => (
                Mark::Glyph(Icon::UsageWait),
                Tone::Quiet,
                "Waiting for usage",
            ),
            Self::Failed => (
                Mark::Glyph(Icon::Error),
                Tone::Failure,
                Failure::Failed.label(),
            ),
            Self::Unconfirmed => (
                Mark::Glyph(Icon::Unconfirmed),
                Tone::News,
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

    /// The mark of what a stopped chat left unfinished: a failure's, or that
    /// of work that may not be finished.
    pub fn of_left(fact: &Fact) -> Self {
        match Failure::of(fact) {
            Some(_) => Self::Failed,
            None => Self::Unconfirmed,
        }
    }

    /// The mark of an agent's standing, if it has one. Unread news has a
    /// mark too, but tells of the reader and not of the agent.
    pub const fn of_standing(standing: Standing) -> Option<Self> {
        match standing {
            Standing::Working | Standing::Stopping => Some(Self::Working),
            Standing::Approval => Some(Self::Approval),
            Standing::Plan => Some(Self::Plan),
            Standing::Question => Some(Self::Question),
            Standing::Waiting => Some(Self::Waiting),
            Standing::Failed(_) => Some(Self::Failed),
            Standing::Limited => Some(Self::Limited),
            Standing::Background => Some(Self::Background),
            Standing::Starting
            | Standing::Idle
            | Standing::Running
            | Standing::NotConnected
            | Standing::NotRunning => None,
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
    /// Those of `working` whose turn was asked to stop.
    pub stopping: usize,
    /// Conversations whose last run went wrong, however; `crashed` and
    /// `cut_off` count those that did not simply fail.
    pub failed: usize,
    pub crashed: usize,
    pub cut_off: usize,
    /// Unread news of runs whose outcome is unknown; see [`State::Unconfirmed`].
    pub unconfirmed: usize,
    /// Agents waiting on the user, whatever for; `approval`, `plan` and
    /// `question` count those whose provider said what for.
    pub waiting: usize,
    pub approval: usize,
    pub plan: usize,
    pub question: usize,
    /// Those of `question` that a web page asks rather than an agent.
    pub pages: usize,
    pub limited: usize,
    /// Those of `limited` that go on by themselves once there is usage; see
    /// [`State::UsageWait`].
    pub usage_wait: usize,
    /// Agents that do nothing themselves while something they left running
    /// goes on; see [`State::Background`].
    pub background: usize,
    /// Those of `background` that finished what they were asked.
    pub left_running: usize,
}

impl Summary {
    pub fn card(activity: Option<ActivityState>, unread: bool, concern: Option<Concern>) -> Self {
        let working = activity == Some(ActivityState::Working);
        // The next turn follows one that failed or ended without an outcome:
        // once the card works again it was tried again, and that turn's own
        // end will say how it went.
        let concern = concern.filter(|_| unread && !working);
        Self {
            unread: usize::from(unread),
            working: usize::from(working),
            stopping: 0,
            failed: usize::from(concern == Some(Concern::Failed)),
            crashed: 0,
            cut_off: 0,
            unconfirmed: usize::from(concern == Some(Concern::Unconfirmed)),
            waiting: usize::from(activity.is_some_and(ActivityState::waits_on_user)),
            approval: usize::from(activity == Some(ActivityState::Approval)),
            plan: usize::from(activity == Some(ActivityState::Plan)),
            question: usize::from(activity == Some(ActivityState::Question)),
            pages: 0,
            limited: 0,
            usage_wait: 0,
            background: usize::from(activity.is_some_and(ActivityState::runs_in_background)),
            left_running: usize::from(activity == Some(ActivityState::LeftRunning)),
        }
    }

    /// A card of which `evidence` is known, with its unread news.
    pub fn of(evidence: Evidence, unread: bool, concern: Option<Concern>) -> Self {
        Self::card(evidence.activity, unread, concern)
            .stopping(evidence.stopping)
            .failing(evidence.failure)
            .limited(evidence.limited)
            .requesting(evidence.requesting)
    }

    /// A card whose turn was asked to stop. It works until that turn ends.
    pub fn stopping(mut self, stopping: bool) -> Self {
        if stopping {
            self.stopping = self.working;
        }
        self
    }

    /// A card whose last run went wrong and was not dealt with since, read or
    /// not. It says how the run ended, so an unread update that only says
    /// that is unknown adds nothing. A card at work again was tried again.
    pub fn failing(mut self, failure: Option<Failure>) -> Self {
        if let Some(failure) = failure.filter(|_| self.working == 0) {
            self.failed = 1;
            self.crashed = usize::from(failure == Failure::Crashed);
            self.cut_off = usize::from(failure == Failure::CutOff);
            self.unconfirmed = 0;
        }
        self
    }

    /// The worst of the failures counted.
    pub fn failure(self) -> Option<Failure> {
        if self.failed > self.crashed + self.cut_off {
            Some(Failure::Failed)
        } else if self.crashed != 0 {
            Some(Failure::Crashed)
        } else if self.cut_off != 0 {
            Some(Failure::CutOff)
        } else {
            None
        }
    }

    /// A card whose provider a usage limit stops: whatever the provider last
    /// reported, it is not working, and it cannot carry on until the reset.
    /// The limit is judged from the provider's last failure, so a failure on
    /// the card is that limit: it reads as the limit, which only time or
    /// another account lifts, rather than as a red failure.
    pub fn limited(mut self, limited: bool) -> Self {
        if limited {
            self.working = 0;
            self.stopping = 0;
            self.background = 0;
            self.left_running = 0;
            self.failed = 0;
            self.crashed = 0;
            self.cut_off = 0;
            self.limited = 1;
        }
        self
    }

    /// A card whose agent goes on by itself once its account has usage again.
    /// The limit says how its run ended, so news that only says that is
    /// unknown adds nothing for the user to look into.
    pub fn waiting_for_usage(mut self, waits: bool) -> Self {
        if waits && self.limited != 0 {
            self.usage_wait = self.limited;
            self.unconfirmed = 0;
        }
        self
    }

    /// Those a usage limit stops that go on only once the user acts.
    fn stuck(self) -> usize {
        self.limited - self.usage_wait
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

    /// A browser pane whose page waits for the user to answer it.
    pub fn page_asking(mut self, asking: bool) -> Self {
        if asking {
            self.waiting = 1;
            self.question = 1;
            self.pages = 1;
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
        } else if self.stuck() != 0 {
            Some(State::Limited)
        } else if self.unconfirmed != 0 {
            Some(State::Unconfirmed)
        } else if self.working != 0 {
            Some(State::Working)
        } else if self.unread != 0 {
            Some(State::Unread)
        } else if self.usage_wait != 0 {
            Some(State::UsageWait)
        } else if self.background != 0 {
            Some(State::Background)
        } else {
            None
        }
    }

    /// The state a folded project header shows for every row under it: as
    /// [`Self::state`], except that unread news takes the place of work in
    /// progress. A header's title is always strong, so only its mark can say
    /// that something inside wants reading, and a spinner says nothing the
    /// user can act on; the rows under the header still show their work, and
    /// the header's tooltip still counts it. With no news, the spinner
    /// stays: it is then the header's one sign of the work.
    pub fn folded_header_state(self) -> Option<State> {
        match self.state() {
            Some(State::Working) if self.unread != 0 => Some(State::Unread),
            state => state,
        }
    }

    /// What the Attention list puts in front of the user: an agent waiting
    /// for input, a failure, an unread run of unknown outcome, or a usage
    /// limit it won't go on from by itself. A finished chat nobody read yet is not: it needs nothing, and
    /// its own row says it is new. Nor is work in progress, which waits in
    /// its own section.
    pub fn needs_attention(self) -> bool {
        self.waiting != 0 || self.failed != 0 || self.unconfirmed != 0 || self.stuck() != 0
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
            stopping: 0,
            background: 0,
            left_running: 0,
            ..self
        }
    }

    /// Agents working or waiting for something in their background, and
    /// nothing the user has to act on. One that finished is done, whatever
    /// it left running.
    pub fn only_in_progress(self) -> bool {
        self.in_progress() != 0 && !self.needs_attention()
    }

    /// How many agents work or wait for something in their background.
    pub fn in_progress(self) -> usize {
        self.working + self.background.saturating_sub(self.left_running)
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
        self.stopping = self.stopping.max(other.stopping).min(self.working);
        self.failed = self.failed.max(other.failed);
        // As the kinds of wait below: one failure is told one way.
        self.crashed = self.crashed.max(other.crashed).min(self.failed);
        self.cut_off = self
            .cut_off
            .max(other.cut_off)
            .min(self.failed - self.crashed);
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
        self.pages = self.pages.max(other.pages).min(self.question);
        // One view may know of the wait and another only of the limit.
        self.usage_wait = self.usage_wait.max(other.usage_wait);
        self.limited = self.limited.max(other.limited);
        self.background = self.background.max(other.background);
        self.left_running = self
            .left_running
            .max(other.left_running)
            .min(self.background);
    }

    pub fn add(&mut self, other: Self) {
        self.unread += other.unread;
        self.working += other.working;
        self.stopping += other.stopping;
        self.failed += other.failed;
        self.crashed += other.crashed;
        self.cut_off += other.cut_off;
        self.unconfirmed += other.unconfirmed;
        self.waiting += other.waiting;
        self.approval += other.approval;
        self.plan += other.plan;
        self.question += other.question;
        self.pages += other.pages;
        self.limited += other.limited;
        self.usage_wait += other.usage_wait;
        self.background += other.background;
        self.left_running += other.left_running;
    }

    /// What `self` counts beyond `other`: the news of a total that rows
    /// drawn on their own do not show. Never below nothing. The kinds of
    /// wait and of failure stay a part of those left, so one `other` names
    /// without its kind is not said again by its kind.
    pub(super) fn without(self, other: Self) -> Self {
        let working = self.working.saturating_sub(other.working);
        let waiting = self.waiting.saturating_sub(other.waiting);
        let approval = self.approval.saturating_sub(other.approval).min(waiting);
        let plan = self.plan.saturating_sub(other.plan).min(waiting - approval);
        let question = self
            .question
            .saturating_sub(other.question)
            .min(waiting - approval - plan);
        let failed = self.failed.saturating_sub(other.failed);
        let crashed = self.crashed.saturating_sub(other.crashed).min(failed);
        let limited = self.limited.saturating_sub(other.limited);
        let background = self.background.saturating_sub(other.background);
        Self {
            unread: self.unread.saturating_sub(other.unread),
            working,
            stopping: self.stopping.saturating_sub(other.stopping).min(working),
            failed,
            crashed,
            cut_off: self
                .cut_off
                .saturating_sub(other.cut_off)
                .min(failed - crashed),
            unconfirmed: self.unconfirmed.saturating_sub(other.unconfirmed),
            waiting,
            approval,
            plan,
            question,
            pages: self.pages.saturating_sub(other.pages).min(question),
            limited,
            usage_wait: self
                .usage_wait
                .saturating_sub(other.usage_wait)
                .min(limited),
            background,
            left_running: self
                .left_running
                .saturating_sub(other.left_running)
                .min(background),
        }
    }

    pub(super) fn remove(&mut self, other: Self) {
        self.unread -= other.unread;
        self.working -= other.working;
        self.stopping -= other.stopping;
        self.failed -= other.failed;
        self.crashed -= other.crashed;
        self.cut_off -= other.cut_off;
        self.unconfirmed -= other.unconfirmed;
        self.waiting -= other.waiting;
        self.approval -= other.approval;
        self.plan -= other.plan;
        self.question -= other.question;
        self.pages -= other.pages;
        self.limited -= other.limited;
        self.usage_wait -= other.usage_wait;
        self.background -= other.background;
        self.left_running -= other.left_running;
    }

    /// What the mark of `state` says where it stands for this summary alone.
    /// One that is stopping has the mark of work, but is not called working.
    pub fn label(self, state: State) -> &'static str {
        if state == State::Working && self.stopping != 0 && self.stopping == self.working {
            Standing::Stopping.words()
        } else {
            state.look().label
        }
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
        let asking = self.question.saturating_sub(self.pages);
        if asking != 0 {
            parts.push(agents(asking, State::Question));
        }
        if self.pages != 0 {
            parts.push(counted(
                self.pages,
                "web page",
                &State::Question.in_sentence(),
            ));
        }
        let unnamed = self
            .waiting
            .saturating_sub(self.approval + self.plan + self.question);
        if unnamed != 0 {
            parts.push(agents(unnamed, State::Waiting));
        }
        for (count, failure) in [
            (
                self.failed.saturating_sub(self.crashed + self.cut_off),
                Failure::Failed,
            ),
            (self.crashed, Failure::Crashed),
            (self.cut_off, Failure::CutOff),
        ] {
            if count != 0 {
                parts.push(counted(count, "chat", failure.word()));
            }
        }
        if self.stuck() != 0 {
            parts.push(agents(self.stuck(), State::Limited));
        }
        if self.unconfirmed != 0 {
            parts.push(counted(
                self.unconfirmed,
                "chat",
                "with unread updates of unknown outcome",
            ));
        }
        let working = self.working.saturating_sub(self.stopping);
        if working != 0 {
            parts.push(agents(working, State::Working));
        }
        if self.stopping != 0 {
            parts.push(counted(
                self.stopping,
                "agent",
                &Standing::Stopping.in_sentence(),
            ));
        }
        if self.unread != 0 {
            let plural = if self.unread == 1 { "" } else { "s" };
            parts.push(format!("{} unread chat{plural}", self.unread));
        }
        if self.usage_wait != 0 {
            parts.push(agents(self.usage_wait, State::UsageWait));
        }
        if self.background != 0 {
            parts.push(agents(self.background, State::Background));
        }
        parts.join(", ")
    }

    /// The summary for a single pane (such as a workspace tab), without counts
    /// or container nouns: `"Unread"` instead of `"1 unread chat"`, `"Working"`
    /// instead of `"1 agent working"`.
    pub fn pane_description(self) -> String {
        self.pane_description_naming(None)
    }

    /// [`Self::pane_description`], with `running`, where it is known, saying
    /// what goes on in the background.
    pub(super) fn pane_description_naming(self, running: Option<&str>) -> String {
        let mut parts = Vec::new();
        if self.approval != 0 {
            parts.push(State::Approval.look().label);
        }
        if self.plan != 0 {
            parts.push(State::Plan.look().label);
        }
        let asking = self.question.saturating_sub(self.pages);
        if asking != 0 {
            parts.push(State::Question.look().label);
        }
        if self.pages != 0 {
            parts.push("Web page waiting for your answer");
        }
        let unnamed = self
            .waiting
            .saturating_sub(self.approval + self.plan + self.question);
        if unnamed != 0 {
            parts.push(State::Waiting.look().label);
        }
        for (count, failure) in [
            (
                self.failed.saturating_sub(self.crashed + self.cut_off),
                Failure::Failed,
            ),
            (self.crashed, Failure::Crashed),
            (self.cut_off, Failure::CutOff),
        ] {
            if count != 0 {
                parts.push(failure.label());
            }
        }
        if self.stuck() != 0 {
            parts.push(State::Limited.look().label);
        }
        if self.unconfirmed != 0 {
            parts.push(State::Unconfirmed.look().label);
        }
        let working = self.working.saturating_sub(self.stopping);
        if working != 0 {
            parts.push(State::Working.look().label);
        }
        if self.stopping != 0 {
            parts.push(Standing::Stopping.words());
        }
        if self.unread != 0 {
            parts.push("Unread");
        }
        if self.usage_wait != 0 {
            parts.push(State::UsageWait.look().label);
        }
        if self.background != 0 {
            parts.push(running.unwrap_or(State::Background.look().label));
        }
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project header's unread mark takes the place of the work spinner,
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
                    assert!(summary.description().contains("3 unread chats"));
                }
            }
        }
        assert_eq!(
            Summary::card(None, false, Some(Concern::Failed)).state(),
            None
        );
    }

    /// A failure holds once its news is read and ends when the card works
    /// again, whether the notice or the kept record says it.
    #[test]
    fn a_failure_outlasts_reading_and_ends_with_the_next_try() {
        for (failure, words) in [
            (Failure::Failed, "1 chat failed"),
            (Failure::Crashed, "1 chat crashed"),
            (Failure::CutOff, "1 chat cut off"),
        ] {
            let read = Summary::card(None, false, None).failing(Some(failure));
            assert_eq!(read.state(), Some(State::Failed), "{failure:?}");
            assert_eq!(read.failure(), Some(failure));
            assert_eq!(read.description(), words);
            assert!(read.needs_attention());
            let again =
                Summary::card(Some(ActivityState::Working), true, None).failing(Some(failure));
            assert_eq!(again.state(), Some(State::Working));
            assert_eq!(read.limited(true).failure(), None, "the limit is why");
        }
        let retried = Summary::card(Some(ActivityState::Working), true, Some(Concern::Failed));
        assert_eq!(retried.state(), Some(State::Working));
        // The record says how the run ended where its news could not.
        let known =
            Summary::card(None, true, Some(Concern::Unconfirmed)).failing(Some(Failure::CutOff));
        assert_eq!(known.description(), "1 chat cut off, 1 unread chat");
        // One wait and one failure in a channel: the wait comes first, and
        // neither hides the other.
        let mut channel = known;
        channel.add(Summary::card(Some(ActivityState::Question), false, None));
        assert_eq!(channel.state(), Some(State::Question));
        assert_eq!(channel.failure(), Some(Failure::CutOff));
    }

    /// Totals name the worst failure and count each kind once.
    #[test]
    fn failures_keep_their_kinds_through_totals() {
        let failing = |failure| Summary::default().failing(Some(failure));
        let mut project = failing(Failure::CutOff);
        assert_eq!(project.failure(), Some(Failure::CutOff));
        project.add(failing(Failure::Crashed));
        assert_eq!(project.failure(), Some(Failure::Crashed));
        project.add(failing(Failure::Failed));
        assert_eq!(project.failure(), Some(Failure::Failed));
        assert_eq!(
            project.description(),
            "1 chat failed, 1 chat crashed, 1 chat cut off"
        );
        assert_eq!(
            project.without(failing(Failure::Failed)).description(),
            "1 chat crashed, 1 chat cut off"
        );
        project.remove(failing(Failure::Failed));
        assert_eq!(project.failure(), Some(Failure::Crashed));
        // Two cards of one conversation that disagree say it failed once.
        let mut one = failing(Failure::CutOff);
        one.union(failing(Failure::Crashed));
        assert_eq!(one.description(), "1 chat crashed");
        let unnamed = Summary {
            failed: 1,
            ..Summary::default()
        };
        assert_eq!(one.without(unnamed), Summary::default());
    }

    /// One that is stopping still works, and is counted apart from those
    /// nobody stopped.
    #[test]
    fn a_stopping_agent_is_work_under_its_own_name() {
        let working = Summary::card(Some(ActivityState::Working), false, None);
        let stopping = working.stopping(true);
        assert_eq!(stopping.state(), Some(State::Working));
        assert_eq!(stopping.in_progress(), 1);
        assert_eq!(stopping.without_work(), Summary::default());
        let idle = Summary::card(Some(ActivityState::Idle), false, None);
        assert_eq!(idle.stopping(true), idle, "that stop is over");
        let mut channel = stopping;
        channel.add(working);
        assert_eq!(channel.description(), "1 agent working, 1 agent stopping");
        assert_eq!(channel.label(State::Working), "Working");
        assert_eq!(channel.without(stopping), working);
        assert_eq!(channel.without(working), stopping);
        channel.remove(working);
        assert_eq!(channel, stopping);
        // Two panes of one conversation, of which one was told of the stop.
        channel.union(working);
        assert_eq!(channel.description(), "1 agent stopping");
    }

    /// Finished and unread is news, not something the person has to do.
    #[test]
    fn unread_news_alone_asks_for_nothing() {
        let unread = Summary::card(None, true, None);
        assert_eq!(unread.state(), Some(State::Unread));
        assert!(!unread.needs_attention());
        let working = Summary::card(Some(ActivityState::Working), true, None);
        assert!(working.only_in_progress());
    }

    #[test]
    fn a_usage_limit_replaces_working_and_its_own_failure_and_yields_to_waiting() {
        let limited = Summary::card(Some(ActivityState::Working), false, None).limited(true);
        assert_eq!(limited.state(), Some(State::Limited));
        assert_eq!(limited.working, 0);
        assert_eq!(limited.activity(), None);
        assert_eq!(limited.description(), "1 agent out of usage");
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
            "1 agent out of usage, 1 agent working"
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
            "1 chat failed, \
             1 chat with unread updates of unknown outcome, 2 unread chats"
        );
        worktree.remove(Summary::card(None, true, Some(Concern::Failed)));
        assert_eq!(worktree.state(), Some(State::Unconfirmed));
        worktree.remove(unknown);
        assert_eq!(worktree, Summary::default());
    }

    /// Every state has a mark of its own, so it is told apart without its
    /// colour. Yellow is reserved for active waits and limits an agent won't go
    /// on from by itself, red for failures, calm for work in progress, and news (including unread runs of
    /// unknown outcome) takes the accent so it never looks like a waiting
    /// decision.
    #[test]
    fn each_state_has_its_own_mark_and_only_what_needs_the_user_is_toned_as_such() {
        let expected = [
            (
                State::Background,
                Mark::Glyph(Icon::AgentBackground),
                Tone::Activity,
            ),
            (State::UsageWait, Mark::Glyph(Icon::UsageWait), Tone::Quiet),
            (State::Unread, Mark::Dot, Tone::News),
            (State::Working, Mark::Spinner, Tone::Activity),
            (
                State::Unconfirmed,
                Mark::Glyph(Icon::Unconfirmed),
                Tone::News,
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

    /// A page that waits on its dialog has the mark of a question, and no
    /// total calls it an agent.
    #[test]
    fn a_page_waiting_for_an_answer_is_marked_as_a_question_but_is_no_agent() {
        let page = Summary::default().page_asking(true);
        assert_eq!(page.state(), Some(State::Question));
        assert!(page.waits_on_user() && page.needs_attention());
        assert_eq!(page.description(), "1 web page waiting for your answer");
        let agent = Summary::card(Some(ActivityState::Question), false, None);
        let mut channel = agent;
        channel.add(page);
        assert_eq!(
            channel.description(),
            "1 agent waiting for your answer, 1 web page waiting for your answer"
        );
        assert_eq!(channel.without(agent), page);
        assert_eq!(channel.without(page), agent);
        channel.remove(page);
        assert_eq!(channel, agent);
        assert_eq!(Summary::default().page_asking(false), Summary::default());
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
        assert_eq!(background.in_progress(), 1);
        assert_eq!(background.without_work(), Summary::default());
        // One that finished looks the same, and is not in progress.
        let left = Summary::card(Some(ActivityState::LeftRunning), false, None);
        assert_eq!(left.state(), background.state());
        assert_eq!(left.description(), background.description());
        assert!(!left.needs_attention() && !left.only_in_progress());
        assert_eq!(left.without_work(), Summary::default());
        let mut both = left;
        both.add(background);
        assert!(both.only_in_progress());
        assert_eq!(both.in_progress(), 1);
        both.remove(background);
        assert_eq!(both, left);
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

    /// A row counts what its agents do and other views name what one does:
    /// the two never disagree about the same facts.
    #[test]
    fn a_row_marks_what_the_agents_standing_says() {
        for activity in [
            None,
            Some(ActivityState::Unknown),
            Some(ActivityState::Idle),
            Some(ActivityState::Working),
            Some(ActivityState::Waiting),
            Some(ActivityState::Approval),
            Some(ActivityState::Question),
            Some(ActivityState::Plan),
            Some(ActivityState::Background),
            Some(ActivityState::LeftRunning),
            Some(ActivityState::Scheduled),
        ] {
            for failure in [
                None,
                Some(Failure::CutOff),
                Some(Failure::Crashed),
                Some(Failure::Failed),
            ] {
                for (limited, requesting) in
                    [(false, false), (false, true), (true, false), (true, true)]
                {
                    for stopping in [false, true] {
                        let evidence = Evidence {
                            activity,
                            requesting,
                            failure,
                            limited,
                            stopping,
                            ..Evidence::default()
                        };
                        let standing = evidence.standing();
                        let summary = Summary::of(evidence, false, None);
                        assert_eq!(
                            State::of_standing(standing),
                            summary.state(),
                            "{evidence:?}"
                        );
                        if matches!(standing, Standing::Working | Standing::Stopping) {
                            assert_eq!(summary.label(State::Working), standing.words());
                            assert_eq!(
                                summary.description(),
                                format!("1 agent {}", standing.in_sentence()),
                                "{evidence:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Out of usage asks for the user only where the agent won't go on by
    /// itself, in every count and beside one that will.
    #[test]
    fn a_limit_it_goes_on_from_by_itself_asks_nothing() {
        let idle = Some(ActivityState::Idle);
        let stuck = Summary::card(idle, false, None).limited(true);
        let waits = stuck.waiting_for_usage(true);
        assert_eq!(stuck.waiting_for_usage(false), stuck);
        assert_eq!(waits.state(), Some(State::UsageWait));
        assert!(stuck.needs_attention() && !waits.needs_attention());
        assert_eq!(waits.description(), "1 agent waiting for usage");
        assert_eq!(waits.pane_description(), "Waiting for usage");
        // Without a limit there is nothing to wait for.
        let idle_card = Summary::card(idle, false, None);
        assert_eq!(idle_card.waiting_for_usage(true), idle_card);
        // News of how its run ended is read, not looked into.
        let unread = Summary::card(idle, true, Some(Concern::Unconfirmed))
            .limited(true)
            .waiting_for_usage(true);
        assert_eq!(unread.state(), Some(State::Unread));
        assert!(!unread.needs_attention());

        let mut both = waits;
        both.add(stuck);
        assert_eq!(both.state(), Some(State::Limited));
        assert_eq!(
            both.description(),
            "1 agent out of usage, 1 agent waiting for usage"
        );
        assert_eq!(both.without(stuck).state(), Some(State::UsageWait));
        both.remove(stuck);
        assert_eq!(both, waits);
        both.union(stuck);
        assert_eq!(both, waits, "two views of one agent");
    }

    #[test]
    fn pane_description_omits_counts_for_single_tabs() {
        let unread = Summary {
            unread: 1,
            ..Summary::default()
        };
        assert_eq!(unread.description(), "1 unread chat");
        assert_eq!(unread.pane_description(), "Unread");

        let working_and_unread = Summary {
            working: 1,
            unread: 1,
            ..Summary::default()
        };
        assert_eq!(working_and_unread.pane_description(), "Working, Unread");

        let stopping = Summary {
            working: 1,
            stopping: 1,
            ..Summary::default()
        };
        assert_eq!(stopping.pane_description(), "Stopping");

        let failed = Summary {
            failed: 1,
            cut_off: 1,
            unread: 1,
            ..Summary::default()
        };
        assert_eq!(failed.pane_description(), "Cut off, Unread");

        let page = Summary {
            waiting: 1,
            question: 1,
            pages: 1,
            ..Summary::default()
        };
        assert_eq!(page.pane_description(), "Web page waiting for your answer");
    }

    #[test]
    fn a_pane_names_what_runs_in_its_background_where_that_is_known() {
        let background = Summary {
            unread: 1,
            background: 1,
            ..Summary::default()
        };
        assert_eq!(
            background.pane_description(),
            "Unread, Running something in the background"
        );
        let running = Some("A background command is still running: cargo build");
        assert_eq!(
            background.pane_description_naming(running),
            "Unread, A background command is still running: cargo build"
        );
        // It is not what the agent does now.
        let working = Summary {
            working: 1,
            ..Summary::default()
        };
        assert_eq!(working.pane_description_naming(running), "Working");
    }
}
