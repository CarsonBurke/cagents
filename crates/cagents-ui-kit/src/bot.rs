//! A bot as its row has it, in the sidebar and wherever else one is listed:
//! what it says at its end, what it offers to do, and what finds it.

use crate::{
    automations::{AWAITING_SIGN_IN, FiringState, LifecycleCause, Summary, When},
    interaction,
    moment::Calendar,
    ui_controls::{Icon, field},
};
use cosmic::{Element, widget};
use std::borrow::Cow;
use unicode_casefold::UnicodeCaseFold;

/// What can be done with a bot away from its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotAction {
    Run,
    Enable,
    Pause,
    Edit,
    Duplicate,
    /// Writes it to a file to give to someone.
    Export,
    Remove,
}

impl BotAction {
    /// What its control says.
    pub fn label(self) -> &'static str {
        match self {
            Self::Run => "Run now",
            Self::Enable => "Turn on",
            Self::Pause => "Turn off",
            Self::Edit => "Edit",
            Self::Duplicate => "Duplicate",
            Self::Export => "Export…",
            Self::Remove => "Remove…",
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            Self::Run => Icon::Run,
            Self::Enable => Icon::Check,
            Self::Pause => Icon::Pause,
            Self::Edit => Icon::Edit,
            Self::Duplicate => Icon::Copy,
            Self::Export => Icon::Export,
            Self::Remove => Icon::Delete,
        }
    }
}

/// How large a bot's [`switch`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// Among the controls of its page.
    Page,
    /// Beside a line of text.
    Beside,
}

/// The switch that turns the bot `name` on or off by what `turn` gives, unless
/// it can't be turned on because it is `refused`. What that agrees to is to be
/// read near it.
pub fn switch<'a, Message: 'static>(
    name: &str,
    size: Size,
    on: bool,
    refused: Option<&'static str>,
    id: widget::Id,
    turn: Option<impl Fn(bool) -> Message + 'a>,
) -> Element<'a, Message> {
    let turned = widget::Id::new(format!("bot.switch.{name}.{on}"));
    let toggle = match size {
        Size::Page => field::toggle(on),
        Size::Beside => field::compact_toggle(on),
    };
    let switch = toggle
        .spacing(0.0)
        .name(name)
        .id(id)
        .on_toggle_maybe(turn.filter(|_| refused.is_none()));
    // A double click, or a key held down, turns it once.
    let switch = interaction::closes_whole(turned, interaction::presses_once(switch));
    match refused {
        Some(reason) => interaction::disabled_tooltip(switch, reason),
        // Its name and state say as much.
        None => interaction::tooltip_described(
            switch,
            format!("Turn {} {name}", if on { "off" } else { "on" }),
            "",
        ),
    }
}

/// Why a bot that is `blocked` over a run or `active` in one, and was paused by
/// `cause`, can't be run by hand or removed yet, and what to do.
pub fn held_reason(
    blocked: bool,
    active: bool,
    cause: Option<LifecycleCause>,
) -> Option<&'static str> {
    if blocked {
        Some(match cause {
            // It has no session to close, and only a restart proves that a
            // command nobody heard from again has ended.
            Some(LifecycleCause::PrecheckInterrupted) => {
                "cagents can't tell whether its first command has ended. Restarting the computer it runs on clears this"
            }
            _ => "Its last run needs your attention first",
        })
    } else if active {
        Some("Wait for its current run to end, or cancel it on the run's page")
    } else {
        None
    }
}

/// The one cause of a pause that keeps a bot from being run, told from why it
/// says it is paused.
pub fn interrupted(paused_because: Option<&str>) -> Option<LifecycleCause> {
    let cause = LifecycleCause::PrecheckInterrupted;
    paused_because
        .filter(|why| Some(*why) == cause.why_paused(None))
        .map(|_| cause)
}

/// What a listed bot offers, as far as the list knows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Offers {
    enabled: bool,
    blocked: bool,
    /// Whether a run can be started by hand, unless it is blocked.
    runs: Runs,
    /// Why it can't be run by hand or removed now.
    held: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Runs {
    #[default]
    ByHand,
    /// Only what starts it says what a run is about.
    No,
}

impl Offers {
    pub fn of(row: &Summary) -> Self {
        let blocked = row.blocked.is_some();
        // A daemon that doesn't say leaves it to what is known of its first
        // trigger.
        let by_hand = row.runs_by_hand.unwrap_or(row.next.is_some());
        let runs = match &row.event {
            _ if row.answers_when_run() => Runs::No,
            // One that an event starts may have another trigger beside that.
            Some(When::PullRequestMerged { .. } | When::StewardQueue { .. }) if !by_hand => {
                Runs::No
            }
            _ => Runs::ByHand,
        };
        Self {
            enabled: row.enabled,
            blocked,
            runs,
            held: held_reason(
                blocked,
                row.active_firing.is_some(),
                interrupted(row.paused_because.as_deref()),
            ),
        }
    }

    /// Why it can't be turned on.
    pub fn enable_refused(self) -> Option<&'static str> {
        self.held.filter(|_| self.blocked)
    }

    /// What it names in its menu, in order, and whether each can be chosen.
    pub fn listed(self) -> impl Iterator<Item = (BotAction, bool)> {
        let run = match self.runs {
            Runs::ByHand => Some(self.held.is_none()),
            Runs::No => None,
        };
        let turn = if self.enabled {
            (BotAction::Pause, true)
        } else {
            (BotAction::Enable, !self.blocked)
        };
        run.map(|offered| (BotAction::Run, offered))
            .into_iter()
            .chain([
                turn,
                (BotAction::Edit, true),
                (BotAction::Duplicate, true),
                (BotAction::Export, true),
                (BotAction::Remove, self.held.is_none()),
            ])
    }
}

/// What a row says at its end, where it isn't cut off. A bot that is on and
/// needs nobody is the rule and says nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Its run asks something and waits for the answer, which one started by
    /// hand does under a paused bot as well.
    WaitsForInput,
    /// Its last run failed.
    Failed,
    /// It goes on by itself once there is usage, a free slot, its model or a
    /// connection.
    WaitsItsTurn,
    /// cagents turned it off, and says why.
    Paused,
    /// It is off because nobody turned it on, or a person turned it off.
    Off,
}

/// How `row` reads while it is off.
fn off(row: &Summary) -> End {
    if row.paused_because.is_some() {
        End::Paused
    } else {
        End::Off
    }
}

impl End {
    /// What says that a bot is off, if this does.
    pub fn off_label(self) -> Option<&'static str> {
        match self {
            Self::Paused => Some("Paused"),
            Self::Off => Some("Off"),
            _ => None,
        }
    }

    pub fn of(row: &Summary) -> Option<Self> {
        // One held back before it started says what for in its row's tip.
        let last = row.last_state.filter(|_| row.waiting.is_none());
        match last {
            Some(FiringState::Waiting) => Some(Self::WaitsForInput),
            _ if !row.enabled => Some(off(row)),
            _ if row.waiting.is_some() && waits_for_person(row).is_none() => {
                Some(Self::WaitsItsTurn)
            }
            Some(FiringState::Failed) => Some(Self::Failed),
            _ => None,
        }
    }
}

/// What `row` waits for that only the person can give. The rest it waits for
/// comes by itself.
pub fn waits_for_person(row: &Summary) -> Option<&str> {
    row.waiting
        .as_deref()
        .filter(|waiting| *waiting == AWAITING_SIGN_IN)
}

/// How a bot's newest run reads, if it has run: one that waits says what for.
pub fn last_label(row: &Summary) -> Option<&str> {
    match (&row.waiting, row.last_state) {
        (Some(waiting), _) => Some(waiting),
        (None, Some(state)) => Some(state.label()),
        (None, None) => None,
    }
}

/// Which project a bot belongs to. One that only events in every project start
/// belongs to none: its agent runs in whichever is open.
pub fn place(row: &Summary) -> Cow<'_, str> {
    if row.answers_everywhere() {
        return "Every project".into();
    }
    if row.project_agnostic {
        "No project".into()
    } else {
        crate::ui_controls::display_path(&row.directory)
    }
}

/// What tells `row` apart from another of its name, and how it stands: where,
/// whether it is paused, how its last run went, and when it runs next or what
/// starts it. Of several triggers it names the first and counts the rest,
/// which [`trigger_words`] has for a search.
pub fn facts(row: &Summary, calendar: &Calendar) -> String {
    let started_by_hand = !row.enabled && row.waiting.is_some();
    let others = row.trigger_count.saturating_sub(1);
    [
        Some(place(row).into_owned()),
        (!row.enabled)
            .then(|| off(row).off_label())
            .flatten()
            .map(str::to_owned),
        last_label(row).map(str::to_owned),
        // An event says what starts it; a schedule, when. Pausing ends the run
        // that waits then, so one waiting under a paused bot was started by
        // hand since, and goes on.
        match row.event.as_ref().and_then(When::event_summary) {
            _ if started_by_hand => Some("Started by hand".to_owned()),
            Some(event) => Some(event.to_owned()),
            None => row
                .next
                .as_ref()
                .and_then(|next| crate::ui_controls::timestamp_ms(next.due_ms))
                .map(|at| format!("Next: {}", calendar.moment(at)))
                .or_else(|| row.trigger_label.clone()),
        },
        match others {
            0 => None,
            1 => Some("+1 trigger".to_owned()),
            _ => Some(format!("+{others} triggers")),
        },
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// What a search finds `row` by of each of its triggers.
pub fn trigger_words(row: &Summary) -> String {
    let first = row
        .trigger_label
        .clone()
        .or_else(|| row.event.as_ref().map(When::trigger_summary));
    let others = row.other_triggers.iter().flat_map(|when| {
        // As its page names it, and as `facts` does the first.
        [
            Some(when.trigger_summary()),
            when.event_summary().map(str::to_owned),
        ]
    });
    std::iter::once(first)
        .chain(others)
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The states a search finds `row` by.
pub fn states(row: &Summary) -> Vec<String> {
    [
        // Either word finds it.
        (!row.enabled).then_some("Paused"),
        (!row.enabled).then_some("Off"),
        row.waiting.is_some().then_some("Waiting"),
        last_label(row),
    ]
    .into_iter()
    .flatten()
    .map(str::to_owned)
    .collect()
}

/// The words of a search, each to be found somewhere in a row.
pub struct Query(Vec<Box<str>>);

/// As short as a word may be to stand for the state it begins, so that the
/// first letters of a name don't list every bot that is paused.
const STATE_PREFIX: usize = 3;

impl Query {
    pub fn new(search: &str) -> Self {
        Self(
            search
                .split_whitespace()
                .map(|word| word.case_fold().collect())
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether each word is part of one of `texts`, or begins one of `states`.
    pub fn finds<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a str>,
        states: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        if self.is_empty() {
            return true;
        }
        let fold = |text: &str| text.case_fold().collect::<String>();
        let texts: Vec<_> = texts.into_iter().map(fold).collect();
        let states: Vec<_> = states.into_iter().map(fold).collect();
        self.0.iter().all(|word| {
            texts.iter().any(|text| text.contains(&**word))
                || (word.chars().count() >= STATE_PREFIX
                    && states.iter().any(|state| state.starts_with(&**word)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_finds_a_bot_by_its_name_or_its_state() {
        let finds = |search: &str| {
            Query::new(search).finds(["Pull request triage", "~/project"], ["Paused", "Failed"])
        };
        for found in ["", "triage", "PROJECT pull", "paused", "fail", "pau triage"] {
            assert!(finds(found), "{found}");
        }
        for missed in ["weekly", "triage weekly", "aused"] {
            assert!(!finds(missed), "{missed}");
        }
    }
}
