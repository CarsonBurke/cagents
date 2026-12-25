//! What an agent is doing, decided once from everything known about it.
//!
//! What a provider reports is one part of the answer. An agent that is out of
//! usage, that failed or whose connection was lost still has a last report,
//! and a view that reads the report alone calls it idle. So the facts are
//! joined here, and a view says what [`Evidence::standing`] found.
use super::ActivityState;
use crate::chat::unfinished::{self, Fact};

/// How a chat's last run went wrong, from least to most serious. It holds
/// until the chat is tried again or carries on, or the person marks it done;
/// reading the chat does not end it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Failure {
    /// The machine or the background service stopped while it ran.
    CutOff,
    /// The agent's own program ended by itself.
    Crashed,
    Failed,
}

impl Failure {
    /// The failure `fact` records, or `None` for one that records something
    /// else a stopped chat left behind.
    pub fn of(fact: &Fact) -> Option<Self> {
        match fact.kind.as_str() {
            unfinished::CUT_OFF => Some(Self::CutOff),
            unfinished::CRASHED => Some(Self::Crashed),
            unfinished::FAILED | unfinished::START_REFUSED => Some(Self::Failed),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::CutOff => "Cut off",
            Self::Crashed => "Crashed",
            Self::Failed => "Failed",
        }
    }

    /// What a row says beside its mark, so the mark is not told apart by its
    /// colour and shape alone.
    pub const fn word(self) -> &'static str {
        match self {
            Self::CutOff => "cut off",
            Self::Crashed => "crashed",
            Self::Failed => "failed",
        }
    }
}

/// What an agent is doing, in the order a channel lists its agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Standing {
    Working,
    /// At work still, on a turn it was asked to stop.
    Stopping,
    /// Waiting for the user to allow or refuse an action.
    Approval,
    /// Waiting for the user to review the plan it made.
    Plan,
    /// Waiting for the user to answer a question.
    Question,
    /// Waiting on the user for something its provider does not name.
    Waiting,
    /// Its last run went wrong, and it was not tried again since.
    Failed(Failure),
    /// A usage limit stops it until the limit resets.
    Limited,
    /// Doing nothing itself while something it left running goes on.
    Background,
    Starting,
    /// It said that it does nothing.
    Idle,
    /// It is there but has not said what it is doing, as an agent in a
    /// terminal that reports nothing.
    Running,
    /// Nobody can say for now: its connection was lost, or was never made.
    /// It may be at work all the same.
    NotConnected,
    /// No agent runs: it ended, or was never started.
    NotRunning,
}

impl Standing {
    pub const ALL: [Self; 16] = [
        Self::Working,
        Self::Stopping,
        Self::Approval,
        Self::Plan,
        Self::Question,
        Self::Waiting,
        Self::Failed(Failure::Failed),
        Self::Failed(Failure::Crashed),
        Self::Failed(Failure::CutOff),
        Self::Limited,
        Self::Background,
        Self::Starting,
        Self::Idle,
        Self::Running,
        Self::NotConnected,
        Self::NotRunning,
    ];

    /// What every view calls it.
    pub const fn words(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Stopping => "Stopping",
            Self::Approval => "Waiting for your permission",
            Self::Plan => "Waiting for you to review a plan",
            Self::Question => "Waiting for your answer",
            Self::Waiting => "Waiting for your input",
            Self::Failed(failure) => failure.label(),
            Self::Limited => "Out of usage",
            Self::Background => "Running something in the background",
            Self::Starting => "Starting",
            Self::Idle => "Idle",
            Self::Running => "Running",
            Self::NotConnected => "Not connected",
            Self::NotRunning => "Not running",
        }
    }

    /// [`Self::words`] as they read after the agent's name in a sentence.
    pub fn in_sentence(self) -> String {
        let mut words = self.words().to_owned();
        words[..1].make_ascii_lowercase();
        words
    }

    /// Its name in what the daemon sends, which never changes.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Stopping => "stopping",
            Self::Approval => "approval",
            Self::Plan => "plan",
            Self::Question => "question",
            Self::Waiting => "waiting",
            Self::Failed(Failure::Failed) => "failed",
            Self::Failed(Failure::Crashed) => "crashed",
            Self::Failed(Failure::CutOff) => "cut_off",
            Self::Limited => "limited",
            Self::Background => "background",
            Self::Starting => "starting",
            Self::Idle => "idle",
            Self::Running => "running",
            Self::NotConnected => "not_connected",
            Self::NotRunning => "not_running",
        }
    }

    /// The standing `name` names, or `None` for one a later daemon knows.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|standing| standing.name() == name)
    }

    /// Whether the agent is held up until the user does something it asks.
    pub const fn waits_on_user(self) -> bool {
        matches!(
            self,
            Self::Approval | Self::Plan | Self::Question | Self::Waiting
        )
    }
}

/// What is known of one agent. A fact nobody has is left at its default,
/// which never makes the agent idle: only its own report does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Evidence {
    /// What its provider last reported, or `None` when it has reported
    /// nothing.
    pub activity: Option<ActivityState>,
    /// It asked for something outside its provider's own prompts that only
    /// the user can grant, such as scheduled work.
    pub requesting: bool,
    pub failure: Option<Failure>,
    /// A usage limit stops it. Its failure, if it has one, is that limit.
    pub limited: bool,
    /// The turn it works on was asked to stop.
    pub stopping: bool,
    /// It is being started or reopened.
    pub starting: bool,
    /// Whoever would know what it does can't be asked.
    pub out_of_reach: bool,
    /// Its program is known to have ended, or never to have started.
    pub ended: bool,
}

impl Evidence {
    pub fn standing(self) -> Standing {
        let activity = self.activity.unwrap_or_default();
        if self.requesting {
            return Standing::Approval;
        }
        match activity {
            ActivityState::Approval => return Standing::Approval,
            ActivityState::Plan => return Standing::Plan,
            ActivityState::Question => return Standing::Question,
            ActivityState::Waiting => return Standing::Waiting,
            _ => {}
        }
        if self.limited {
            return Standing::Limited;
        }
        // One at work again was tried again.
        if activity == ActivityState::Working {
            return if self.stopping {
                Standing::Stopping
            } else {
                Standing::Working
            };
        }
        if let Some(failure) = self.failure {
            return Standing::Failed(failure);
        }
        if activity.runs_in_background() {
            return Standing::Background;
        }
        if self.starting {
            return Standing::Starting;
        }
        if self.out_of_reach {
            return Standing::NotConnected;
        }
        if activity.at_rest() {
            // One with a turn scheduled is idle until then; when that is,
            // the row's clock says.
            return Standing::Idle;
        }
        if self.ended {
            return Standing::NotRunning;
        }
        Standing::Running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(activity: ActivityState) -> Evidence {
        Evidence {
            activity: Some(activity),
            ..Evidence::default()
        }
    }

    #[test]
    fn only_a_report_of_it_makes_an_agent_idle() {
        assert_eq!(Evidence::default().standing(), Standing::Running);
        for evidence in [Evidence::default(), reported(ActivityState::Unknown)] {
            for (evidence, expected) in [
                (
                    Evidence {
                        starting: true,
                        ..evidence
                    },
                    Standing::Starting,
                ),
                (
                    Evidence {
                        out_of_reach: true,
                        ..evidence
                    },
                    Standing::NotConnected,
                ),
                (
                    Evidence {
                        ended: true,
                        ..evidence
                    },
                    Standing::NotRunning,
                ),
            ] {
                assert_eq!(evidence.standing(), expected, "{evidence:?}");
            }
        }
        assert_eq!(reported(ActivityState::Idle).standing(), Standing::Idle);
        // What it said before its connection was lost may be over.
        assert_eq!(
            Evidence {
                out_of_reach: true,
                ..reported(ActivityState::Idle)
            }
            .standing(),
            Standing::NotConnected
        );
    }

    #[test]
    fn every_standing_is_known_by_its_name() {
        for standing in Standing::ALL {
            assert_eq!(Standing::named(standing.name()), Some(standing));
        }
        assert_eq!(Standing::named("of a later daemon"), None);
    }

    #[test]
    fn a_stopped_agent_is_not_what_it_last_reported() {
        for activity in [ActivityState::Idle, ActivityState::Unknown] {
            assert_eq!(
                Evidence {
                    failure: Some(Failure::Crashed),
                    ended: true,
                    ..reported(activity)
                }
                .standing(),
                Standing::Failed(Failure::Crashed)
            );
        }
        for activity in [ActivityState::Idle, ActivityState::Working] {
            assert_eq!(
                Evidence {
                    limited: true,
                    failure: Some(Failure::Failed),
                    ..reported(activity)
                }
                .standing(),
                Standing::Limited,
                "the failure is the limit"
            );
        }
        assert_eq!(
            Evidence {
                limited: true,
                ..reported(ActivityState::Approval)
            }
            .standing(),
            Standing::Approval,
            "the user can still answer"
        );
        assert_eq!(
            Evidence {
                failure: Some(Failure::Failed),
                ..reported(ActivityState::Working)
            }
            .standing(),
            Standing::Working,
            "it was tried again"
        );
    }

    /// A stop is over with the turn it was for, and hides nothing the user
    /// can act on.
    #[test]
    fn only_an_agent_at_work_is_stopping() {
        for (activity, expected) in [
            (ActivityState::Working, Standing::Stopping),
            (ActivityState::Approval, Standing::Approval),
            (ActivityState::Background, Standing::Background),
            (ActivityState::Idle, Standing::Idle),
        ] {
            assert_eq!(
                Evidence {
                    stopping: true,
                    ..reported(activity)
                }
                .standing(),
                expected
            );
        }
        assert_eq!(
            Evidence {
                stopping: true,
                limited: true,
                ..reported(ActivityState::Working)
            }
            .standing(),
            Standing::Limited
        );
    }

    #[test]
    fn a_reported_state_keeps_its_words() {
        for activity in [
            ActivityState::Working,
            ActivityState::Waiting,
            ActivityState::Approval,
            ActivityState::Question,
            ActivityState::Plan,
            ActivityState::Background,
            ActivityState::LeftRunning,
        ] {
            assert_eq!(
                Some(reported(activity).standing().words()),
                activity.words()
            );
        }
    }

    #[test]
    fn every_standing_is_listed_once_with_words_of_its_own() {
        let mut said = std::collections::HashSet::new();
        for standing in Standing::ALL {
            assert!(said.insert(standing.words()), "{standing:?}");
        }
        assert_eq!(
            Standing::Approval.in_sentence(),
            "waiting for your permission"
        );
    }
}
