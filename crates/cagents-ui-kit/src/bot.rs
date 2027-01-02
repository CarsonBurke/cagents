//! A bot as its row has it, in the sidebar and wherever else one is listed:
//! what it says at its end, what it offers to do, and what finds it.

use crate::{
    automations::{
        AWAITING_COMMAND, AWAITING_RETRY, AWAITING_SIGN_IN, AWAITING_USAGE, Firing, FiringState,
        LifecycleCause, Summary, When,
    },
    interaction,
    moment::Calendar,
    sidebar::{AttentionState, AttentionSummary},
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
            Self::Export => "Export",
            Self::Remove => "Remove",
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

/// The switch that turns the bot `name` on or off by what `turn` gives, unless
/// it can't be turned on because it is `refused`. What that agrees to is to be
/// read near it.
pub fn switch<'a, Message: 'static>(
    name: &str,
    on: bool,
    refused: Option<&'static str>,
    id: widget::Id,
    turn: Option<impl Fn(bool) -> Message + 'a>,
) -> Element<'a, Message> {
    let turned = widget::Id::new(format!("bot.switch.{name}.{on}"));
    let switch = field::toggle(on)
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

/// What holds a bot up for the person, which its row ends in. One that is on
/// and needs nobody is the rule and has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// A chat of its waits for the person, marked and told as in the chat's own
    /// row. One started by hand does under a paused bot as well.
    Asks(AttentionState),
    /// cagents turned it off, and says why.
    Paused,
    /// It is off because nobody turned it on, or a person turned it off.
    Off,
}

impl End {
    /// What says that a bot is off, if this does.
    pub fn off_label(self) -> Option<&'static str> {
        match self {
            Self::Paused => Some("Paused"),
            Self::Off => Some("Off"),
            Self::Asks(_) => None,
        }
    }
}

/// How `row` reads while it is off.
pub fn off(row: &Summary) -> Option<End> {
    if row.enabled {
        None
    } else if row.paused_because.is_some() {
        Some(End::Paused)
    } else {
        Some(End::Off)
    }
}

/// What a bot does while it asks nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Doing {
    /// A run of it is under way, or a chat of its is at work.
    Working,
    /// Its chat does nothing itself while what it left running goes on.
    Background,
    /// It goes on by itself once there is usage.
    AwaitingUsage,
    /// Its run goes on by itself once there is a free slot, its model or a
    /// connection, or its chat is done with other work.
    Held,
}

impl Doing {
    /// The state of a chat that does the same, which it is marked and told as.
    pub fn state(self) -> Option<AttentionState> {
        match self {
            Self::Working => Some(AttentionState::Working),
            Self::Background => Some(AttentionState::Background),
            Self::AwaitingUsage => Some(AttentionState::UsageWait),
            Self::Held => None,
        }
    }
}

/// How a bot stands, by its newest run and the chats in its place together.
/// Each mark and word for it comes from here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Standing {
    pub end: Option<End>,
    pub doing: Option<Doing>,
    /// What its chats left running, where that is known.
    running: Option<String>,
}

impl Standing {
    /// How `row` stands while the chats in its place have `chats` to say and
    /// left `running` what that names.
    ///
    /// A chat may ask something, or leave something running, after the run that
    /// began it ended. What goes on comes before a run that waits for it.
    pub fn of(row: &Summary, chats: AttentionSummary, running: Option<String>) -> Self {
        let waits = row.waiting.as_deref();
        let asks = if chats.waits_on_user() {
            chats.state()
        } else {
            (waits.is_none() && row.last_state == Some(FiringState::Waiting))
                .then_some(AttentionState::Waiting)
        };
        let doing = if asks.is_some() {
            None
        } else if chats.working != 0 {
            Some(Doing::Working)
        } else if chats.background > chats.left_running {
            // A run's turn is still open while all it does is wait for this.
            Some(Doing::Background)
        } else if row.active_firing.is_some() && waits.is_none() {
            Some(Doing::Working)
        } else if chats.background != 0 {
            Some(Doing::Background)
        } else if waits == Some(AWAITING_USAGE) || waits.is_none() && chats.usage_wait != 0 {
            Some(Doing::AwaitingUsage)
        } else {
            // What only the person can give is its warning.
            (waits.is_some() && waits_for_person(row).is_none()).then_some(Doing::Held)
        };
        Self {
            end: asks.map(End::Asks).or_else(|| off(row)),
            doing,
            running,
        }
    }

    /// What says how `row` stands, in the order it matters: what it asks or
    /// does, what it left running, and the run that waits meanwhile.
    fn words(&self, row: &Summary) -> Vec<String> {
        let state = match self.end {
            Some(End::Asks(state)) => Some(state),
            _ => self.doing.and_then(Doing::state),
        };
        let Some(state) = state else {
            return last_label(row).map(str::to_owned).into_iter().collect();
        };
        let label = state.look().label.to_owned();
        let goes_on = matches!(state, AttentionState::Working | AttentionState::Background);
        let mut words = match self.running.clone().filter(|_| goes_on) {
            // It names what the label only says there is.
            Some(running) if state == AttentionState::Background => vec![running],
            running => std::iter::once(label).chain(running).collect(),
        };
        if state != AttentionState::UsageWait {
            words.extend(run_due(row, goes_on && self.running.is_some()));
        }
        words
    }
}

/// What a run of `row` waits for while its chat is at something else, which is
/// `named` where it's known what that left running. A wait for the person is
/// told as the bot's warning.
fn run_due(row: &Summary, named: bool) -> Option<String> {
    let waits = row
        .waiting
        .as_deref()
        .filter(|_| waits_for_person(row).is_none())?;
    // A retry has many causes, and what the chat is at is only one of them.
    if waits == AWAITING_RETRY {
        return Some("Another run is waiting to start".to_owned());
    }
    if waits == AWAITING_COMMAND && named {
        return Some("Another run is waiting for that to end".to_owned());
    }
    let mut rest = waits.chars();
    let first = rest.next()?;
    Some(format!(
        "Another run is {}{}",
        first.to_lowercase(),
        rest.as_str()
    ))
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
        (None, Some(state)) => Some(state_label(state)),
        (None, None) => None,
    }
}

/// How a run in `state` reads. One that waits for the person reads as its chat
/// does.
pub fn state_label(state: FiringState) -> &'static str {
    match state {
        FiringState::Waiting => AttentionState::Waiting.look().label,
        state => state.label(),
    }
}

/// How `firing` reads: one that waits says what for.
pub fn run_label(firing: &Firing) -> &'static str {
    firing
        .waits_for()
        .unwrap_or_else(|| state_label(firing.state))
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
/// whether it is paused, what it does or how its last run went, and when it
/// runs next or what starts it. Of several triggers it names the first and
/// counts the rest, which [`trigger_words`] has for a search.
pub fn facts(row: &Summary, standing: &Standing, calendar: &Calendar) -> String {
    let started_by_hand = !row.enabled && row.waiting.is_some();
    let others = row.trigger_count.saturating_sub(1);
    let stands = [
        Some(place(row).into_owned()),
        off(row).and_then(End::off_label).map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .chain(standing.words(row));
    let starts = [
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
    ];
    stands
        .chain(starts.into_iter().flatten())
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

/// The states a search finds `row` by, which has what its `facts` say as well.
pub fn states(row: &Summary, standing: &Standing) -> Vec<String> {
    let asks = matches!(standing.end, Some(End::Asks(_)));
    [
        // Either word finds it.
        (!row.enabled).then_some("Paused"),
        (!row.enabled).then_some("Off"),
        (asks || row.waiting.is_some()).then_some("Waiting"),
        // However its chat names what it waits for.
        asks.then_some("Input"),
        (standing.doing == Some(Doing::Working)).then_some("Running"),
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

    /// A bot at `~/project` that is on, keeps one chat and last finished.
    fn summary() -> Summary {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::from_u128(1),
            "revision": 1,
            "name": "Release watch",
            "provider": "Claude",
            "directory": "/srv/project",
            "enabled": true,
            "next": null,
            "active_firing": null,
            "last_state": "succeeded",
            "blocked": null,
            "trigger_label": "Every hour",
            "trigger_count": 1,
            "reuse_agent": uuid::Uuid::from_u128(2),
        }))
        .unwrap()
    }

    /// `row` with a run that hasn't started, for the reason `waiting` gives.
    fn queued(waiting: &str) -> Summary {
        Summary {
            active_firing: Some(uuid::Uuid::from_u128(3)),
            last_state: Some(FiringState::Accepted),
            waiting: Some(waiting.into()),
            ..summary()
        }
    }

    fn says(row: &Summary, standing: &Standing) -> String {
        let facts = facts(row, standing, &Calendar::now());
        let facts = facts.strip_prefix("/srv/project · ").unwrap();
        facts.strip_suffix(" · Every hour").unwrap_or(facts).into()
    }

    const WAIT: &str = "Still running: Wait for 200 machines";

    /// What goes on is told before the run that waits for it, which its tip
    /// has too.
    #[test]
    fn a_queued_run_hides_nothing_its_bot_does() {
        use crate::automations::AWAITING_CHAT;
        let working = AttentionSummary {
            working: 1,
            ..AttentionSummary::default()
        };
        let background = AttentionSummary {
            background: 1,
            left_running: 1,
            ..AttentionSummary::default()
        };
        let busy = queued(AWAITING_RETRY);
        let turn_open = AttentionSummary {
            left_running: 0,
            ..background
        };
        let under_way = Summary {
            last_state: Some(FiringState::Running),
            waiting: None,
            ..busy.clone()
        };
        let usage = queued(AWAITING_USAGE);
        let command = queued(AWAITING_COMMAND);
        let chat = queued(AWAITING_CHAT);
        for (row, chats, running, doing, said) in [
            (
                &busy,
                working,
                None,
                Doing::Working,
                "Working · Another run is waiting to start".to_owned(),
            ),
            (
                &busy,
                background,
                Some(WAIT),
                Doing::Background,
                format!("{WAIT} · Another run is waiting to start"),
            ),
            (
                &command,
                background,
                Some(WAIT),
                Doing::Background,
                format!("{WAIT} · Another run is waiting for that to end"),
            ),
            (
                &command,
                background,
                None,
                Doing::Background,
                "Running something in the background · Another run is waiting for a command in its chat".into(),
            ),
            (
                &chat,
                working,
                None,
                Doing::Working,
                "Working · Another run is waiting for its chat".into(),
            ),
            (
                &usage,
                background,
                None,
                Doing::Background,
                "Running something in the background · Another run is waiting for usage".into(),
            ),
            (
                &under_way,
                turn_open,
                Some(WAIT),
                Doing::Background,
                WAIT.into(),
            ),
            (
                &under_way,
                background,
                Some(WAIT),
                Doing::Working,
                format!("Working · {WAIT}"),
            ),
            (
                &summary(),
                background,
                Some(WAIT),
                Doing::Background,
                WAIT.into(),
            ),
        ] {
            let standing = Standing::of(row, chats, running.map(str::to_owned));
            assert_eq!((standing.end, standing.doing), (None, Some(doing)));
            assert_eq!(says(row, &standing), said);
        }
    }

    /// Each reason a run is held by is told in its own words.
    #[test]
    fn a_held_run_says_what_for() {
        use crate::automations::{
            AWAITING_AGENT_SLOT, AWAITING_CAPACITY, AWAITING_CHAT, AWAITING_CONNECTION,
        };
        for (waiting, doing) in [
            (AWAITING_USAGE, Some(Doing::AwaitingUsage)),
            (AWAITING_AGENT_SLOT, Some(Doing::Held)),
            (AWAITING_CAPACITY, Some(Doing::Held)),
            (AWAITING_CONNECTION, Some(Doing::Held)),
            (AWAITING_RETRY, Some(Doing::Held)),
            (AWAITING_CHAT, Some(Doing::Held)),
            (AWAITING_COMMAND, Some(Doing::Held)),
            // Only the person can give it, so the bot is marked with a warning.
            (AWAITING_SIGN_IN, None),
        ] {
            let row = queued(waiting);
            let standing = Standing::of(&row, AttentionSummary::default(), None);
            assert_eq!((standing.end, standing.doing), (None, doing), "{waiting}");
            assert_eq!(says(&row, &standing), waiting);
            let states = states(&row, &standing);
            let states = || states.iter().map(String::as_str);
            assert!(Query::new("waiting").finds([], states()), "{waiting}");
        }
    }

    /// What a chat asks is told as the chat's own row tells it, whatever else
    /// goes on and whether or not the bot is on. What searches found such a bot
    /// by before still does.
    #[test]
    fn a_bot_that_asks_says_what_as_its_chat_does() {
        let asks = |chats: AttentionSummary| AttentionSummary {
            waiting: 1,
            background: 1,
            ..chats
        };
        let none = AttentionSummary::default();
        let question = AttentionSummary {
            question: 1,
            ..none
        };
        let approval = AttentionSummary {
            approval: 1,
            ..none
        };
        let off = Summary {
            enabled: false,
            ..summary()
        };
        for (row, chats, state, said) in [
            (
                summary(),
                asks(question),
                AttentionState::Question,
                "Waiting for your answer",
            ),
            (
                queued(AWAITING_RETRY),
                asks(approval),
                AttentionState::Approval,
                "Waiting for your permission · Another run is waiting to start",
            ),
            (
                off,
                asks(question),
                AttentionState::Question,
                "Off · Waiting for your answer",
            ),
            (
                Summary {
                    active_firing: Some(uuid::Uuid::from_u128(3)),
                    last_state: Some(FiringState::Waiting),
                    ..summary()
                },
                none,
                AttentionState::Waiting,
                "Waiting for your input",
            ),
        ] {
            let standing = Standing::of(&row, chats, Some(WAIT.into()));
            assert_eq!(standing.end, Some(End::Asks(state)));
            assert_eq!(standing.doing, None);
            assert_eq!(says(&row, &standing), said);
            let (facts, states) = (says(&row, &standing), states(&row, &standing));
            assert!(
                Query::new("waiting for input").finds([&*facts], states.iter().map(String::as_str))
            );
        }
    }

    #[test]
    fn a_bot_that_is_off_still_says_what_a_run_by_hand_does() {
        let off = |row: Summary| Summary {
            enabled: false,
            ..row
        };
        let stands = |row: &Summary| {
            let standing = Standing::of(row, AttentionSummary::default(), None);
            let said = says(row, &standing);
            (standing.end, standing.doing, said)
        };
        let mut row = off(summary());
        assert_eq!(
            stands(&row),
            (Some(End::Off), None, "Off · Finished".into())
        );
        row.paused_because = Some("Its project was closed.".into());
        assert_eq!(stands(&row).0, Some(End::Paused));
        // One started by hand since then is what its row tells of.
        row.last_state = Some(FiringState::Waiting);
        assert_eq!(stands(&row).0, Some(End::Asks(AttentionState::Waiting)));
        assert_eq!(
            stands(&off(queued(AWAITING_USAGE))),
            (
                Some(End::Off),
                Some(Doing::AwaitingUsage),
                "Off · Waiting for usage · Started by hand".into()
            )
        );
        let under_way = Summary {
            active_firing: Some(uuid::Uuid::from_u128(3)),
            last_state: Some(FiringState::Running),
            ..off(summary())
        };
        assert_eq!(
            stands(&under_way),
            (Some(End::Off), Some(Doing::Working), "Off · Working".into())
        );
        let failed = Summary {
            last_state: Some(FiringState::Failed),
            ..summary()
        };
        assert_eq!(stands(&failed), (None, None, "Failed".into()));
    }
}
