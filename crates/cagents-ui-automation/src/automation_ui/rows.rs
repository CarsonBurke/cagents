//! The pane's two long lists, automations and runs. What each row says is
//! derived once per change to what it is drawn from, and the rows' widgets
//! are kept while that stays the same, so an update from elsewhere in the
//! window, a scroll or a hover neither formats, builds nor lays them out.

use super::*;
use std::{
    cell::RefCell,
    ops::{Deref, DerefMut},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(test)]
thread_local! {
    /// How many times the widgets of a list's rows were built.
    pub(super) static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many times a list's rows were derived from what they show.
    pub(super) static DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A value and a version no other value has had, renewed by every mutable
/// borrow, so what is derived from it is known to be current without
/// comparing it.
pub(super) struct Tracked<T> {
    value: T,
    version: u64,
}

impl<T> Tracked<T> {
    fn version() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
}

impl<T> From<T> for Tracked<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            version: Self::version(),
        }
    }
}

impl<T: Default> Default for Tracked<T> {
    fn default() -> Self {
        T::default().into()
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.version = Self::version();
        &mut self.value
    }
}

/// The last rows derived, and what they were derived from.
pub(super) struct Derived<Key, Row>(RefCell<Option<(Key, Rc<Vec<Row>>)>>);

impl<Key, Row> Default for Derived<Key, Row> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<Key: PartialEq, Row> Derived<Key, Row> {
    fn get(&self, key: Key, derive: impl FnOnce() -> Vec<Row>) -> Rc<Vec<Row>> {
        let mut kept = self.0.borrow_mut();
        match &*kept {
            Some((current, rows)) if *current == key => Rc::clone(rows),
            _ => {
                #[cfg(test)]
                DERIVATIONS.with(|count| count.set(count.get() + 1));
                let rows = Rc::new(derive());
                *kept = Some((key, Rc::clone(&rows)));
                rows
            }
        }
    }
}

/// The minute `calendar` reads as now, in its zone. Rows name times by the
/// day or to the minute, so theirs are at most a minute behind.
type Minute = (i64, jiff::tz::TimeZone);

fn minute(calendar: &Calendar) -> Minute {
    (
        calendar.at().as_second().div_euclid(60),
        calendar.zone().clone(),
    )
}

#[derive(PartialEq)]
pub(super) struct AutomationsKey {
    rows: u64,
    unseen_pauses: u64,
    search: String,
    minute: Minute,
}

#[derive(PartialEq)]
pub(super) struct RunsKey {
    history: u64,
    named: bool,
    /// Runs that decided prompts are left to the list of their decisions.
    decisions_listed: bool,
    minute: Minute,
}

/// What a row says at its end, where it isn't cut off. One that runs and needs
/// nobody is the rule and says nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// The system paused it and nobody has looked at that yet.
    UnseenPause,
    /// Its run asks something and waits for the answer, which one started by
    /// hand does under a paused automation as well.
    WaitsForInput,
    /// Its last run failed.
    Failed,
    Paused,
}

/// What a listed automation's row says.
#[derive(PartialEq, Eq)]
pub(super) struct AutomationRow {
    id: Uuid,
    /// Its name as it shows, with anything hidden in it written out.
    name: String,
    end: Option<End>,
    /// What tells it apart at a glance, on one line: where, how its last run
    /// went, and when it runs next or what starts it.
    facts: String,
    /// The same with the whole path, for the row's tip.
    told: String,
    /// Why the system paused it, or what it is blocked over.
    held_up: Option<String>,
    offers: bot_action::Offers,
}

#[cfg(test)]
impl AutomationRow {
    pub(super) fn name(&self) -> &str {
        &self.name
    }
}

/// What a listed run's row says.
#[derive(PartialEq, Eq)]
pub(super) struct RunRow {
    id: Uuid,
    label: String,
    /// What came of it, on a line: what it said, or why it said nothing.
    pub(super) outcome: Option<String>,
}

#[derive(PartialEq, Eq)]
struct AutomationsProps {
    /// The automation whose row is marked as the one shown.
    current: Option<Uuid>,
    busy: bool,
    rows: Rc<Vec<AutomationRow>>,
}

#[derive(PartialEq, Eq)]
struct RunsProps {
    busy: bool,
    rows: Rc<Vec<RunRow>>,
}

/// `build`'s widgets, kept while `props` compares equal, as tall as they are.
fn retained<P: PartialEq + 'static>(
    props: P,
    build: fn(&P) -> Element<'static, Action>,
) -> Element<'static, Action> {
    crate::retained_subtree::RetainedSubtree::pure(props, build)
        .with_size(cosmic::iced::Size::new(Length::Fill, Length::Shrink))
        .into()
}

impl State {
    /// The loaded automations the search matches.
    pub(super) fn automation_rows(&self, calendar: &Calendar) -> Rc<Vec<AutomationRow>> {
        let key = AutomationsKey {
            rows: self.rows.version,
            unseen_pauses: self.unseen_pauses.version,
            search: self.search.clone(),
            minute: minute(calendar),
        };
        self.automations_derived.get(key, || {
            let query = Query::new(&self.search);
            self.rows
                .iter()
                .filter(|row| {
                    query.finds(
                        &[
                            &row.name,
                            &row.directory.to_string_lossy(),
                            &scope_label(row),
                        ],
                        &[
                            if row.enabled { "" } else { "paused" },
                            if row.waiting.is_some() { "waiting" } else { "" },
                            last_label(row).unwrap_or_default(),
                        ],
                    )
                })
                .map(|row| self.automation_row(row, calendar))
                .collect()
        })
    }

    fn automation_row(&self, row: &Summary, calendar: &Calendar) -> AutomationRow {
        use crate::automations::FiringState;
        // One held back before it started says what for among the facts.
        let last = row.last_state.filter(|_| row.waiting.is_none());
        let end = match last {
            // A pause the system made and nobody has looked at is what
            // Automations counts: it says so, with the unread mark, until the
            // row is opened.
            _ if !row.enabled && self.unseen_pauses.contains(&row.id) => Some(End::UnseenPause),
            Some(FiringState::Waiting) => Some(End::WaitsForInput),
            _ if !row.enabled => Some(End::Paused),
            Some(FiringState::Failed) => Some(End::Failed),
            _ => None,
        };
        // Where comes first: it tells apart two of one name. The folder's own
        // name does that, and the row's tip has the whole path.
        let scope = scope_label(row);
        let place = scope.rsplit('/').next().unwrap_or(&scope);
        let facts = |place: &str| {
            [
                Some(place.to_owned()),
                // The row's end says these.
                last_label(row)
                    .filter(|_| !matches!(end, Some(End::WaitsForInput | End::Failed)))
                    .map(str::to_owned),
                match end {
                    Some(End::UnseenPause) => Some(UNSEEN_PAUSE.to_owned()),
                    Some(End::WaitsForInput) if !row.enabled => Some("Paused".to_owned()),
                    _ => None,
                },
                // An event or arbitrary trigger says what starts it; a schedule, when.
                // Pausing ends the run that waits then, so one waiting under a paused
                // automation was started by hand since, and goes on.
                match row.event.as_ref().and_then(When::event_summary) {
                    _ if !row.enabled && row.waiting.is_some() => {
                        Some("Started by hand".to_owned())
                    }
                    Some(event) => Some(event.to_owned()),
                    None => row
                        .next
                        .as_ref()
                        .map(|next| format!("Next: {}", moment(calendar, next.due_ms)))
                        .or_else(|| row.trigger_label.clone()),
                },
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
        };
        AutomationRow {
            id: row.id,
            name: crate::hidden_text::shown_line(&row.name).into_owned(),
            end,
            facts: facts(place),
            told: facts(&scope),
            held_up: row.paused_because.clone().or_else(|| row.blocked.clone()),
            offers: bot_action::Offers::of(row),
        }
    }

    /// Whether the open automation's runs show as the decisions they made.
    pub(super) fn lists_decisions(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|selected| selected.definition.when.answers_prompts())
    }

    /// The loaded runs, each named by its automation where runs of several
    /// are listed.
    pub(super) fn run_rows(&self, calendar: &Calendar) -> Rc<Vec<RunRow>> {
        // Under one automation, its name would repeat on every row.
        let named = self.is_all_history();
        let decisions_listed = self.lists_decisions();
        let key = RunsKey {
            history: self.history.version,
            named,
            decisions_listed,
            minute: minute(calendar),
        };
        self.runs_derived.get(key, || {
            self.history
                .iter()
                .filter(|firing| {
                    !decisions_listed || firing.state != crate::automations::FiringState::Succeeded
                })
                .map(|firing| RunRow {
                    id: firing.id,
                    label: run_label(firing, named, calendar),
                    outcome: run_outcome(firing),
                })
                .collect()
        })
    }
}

/// The words of a search, each to be found somewhere in a row.
pub(super) struct Query(Vec<String>);

/// As short as a word may be to stand for the state it begins, so that the
/// first letters of a name don't list every automation that is paused.
const STATE_PREFIX: usize = 3;

impl Query {
    pub(super) fn new(search: &str) -> Self {
        Self(
            search
                .to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        )
    }

    /// Whether each word is part of one of `texts`, or begins one of `states`.
    pub(super) fn finds(&self, texts: &[&str], states: &[&str]) -> bool {
        self.0.iter().all(|word| {
            texts.iter().any(|text| text.to_lowercase().contains(word))
                || (word.chars().count() >= STATE_PREFIX
                    && states
                        .iter()
                        .any(|state| state.to_lowercase().starts_with(word)))
        })
    }
}

/// How an automation's newest run reads, if it has run: one that waits says
/// what for.
pub(super) fn last_label(row: &Summary) -> Option<&str> {
    match (&row.waiting, row.last_state) {
        (Some(waiting), _) => Some(waiting),
        (None, Some(state)) => Some(state.label()),
        (None, None) => None,
    }
}

fn run_label(firing: &Firing, named: bool, calendar: &Calendar) -> String {
    use crate::automations::Trigger;
    let origin = match &firing.trigger {
        // A group's state label already gives its time range.
        Trigger::Scheduled { .. } if firing.skipped_occurrences.is_some() => "Scheduled".to_owned(),
        // The run is known by the time it was due, which a late start would
        // otherwise shift.
        Trigger::Scheduled { occurrence } => {
            format!("{} · Scheduled", ago(calendar, occurrence.due_ms))
        }
        _ => format!(
            "{} · {}",
            ago(calendar, firing.created_ms),
            started_by(firing)
        ),
    };
    format!(
        "{}{origin} · {}{}",
        if named {
            format!("{} · ", crate::hidden_text::shown_line(&firing.name))
        } else {
            String::new()
        },
        firing_state_label(firing, calendar),
        if firing.release_pending {
            " · Session still closing"
        } else {
            ""
        }
    )
}

/// What started `firing`, without when: for one that a command or another
/// program triggered, which.
pub(super) fn started_by(firing: &Firing) -> String {
    use crate::automations::Trigger;
    match (&firing.trigger, firing.trigger_source.as_deref()) {
        (Trigger::Manual { .. }, Some(source)) if !source.trim().is_empty() => {
            format!("Triggered ({})", crate::hidden_text::shown_line(source))
        }
        (trigger @ Trigger::PermissionPrompts { .. }, Some(device)) => format!(
            "{} on {}",
            event_label(trigger),
            crate::hidden_text::shown_line(device)
        ),
        (trigger, _) => event_label(trigger),
    }
}

/// What started a run, without when: the event, for one that an event did.
fn event_label(trigger: &crate::automations::Trigger) -> String {
    use crate::automations::Trigger;
    match trigger {
        Trigger::Scheduled { .. } => "Scheduled".into(),
        Trigger::Manual { .. } => "Started by hand".into(),
        Trigger::PermissionPrompts { prompts, .. } => format!(
            "{prompts} permission prompt{}",
            if *prompts == 1 { "" } else { "s" }
        ),
        Trigger::PullRequestMerged {
            repository, number, ..
        } => format!("{repository}#{number} merged"),
        Trigger::StewardQueue { work, mode, .. } => format!("{}: {work}", mode.label()),
        Trigger::RetiredCandidateSteward { .. } => "Candidate steward".into(),
    }
}

/// What came of a run that is over, or why it never started.
fn run_outcome(firing: &Firing) -> Option<String> {
    use crate::automations::FiringState;
    if firing.state.is_active() {
        return None;
    }
    if let Some(skip) = firing
        .skip
        .as_ref()
        .filter(|_| firing.state == FiringState::Skipped)
    {
        return Some(if firing.awaited_answer() {
            crate::automations::WAITED_FOR_ANSWER.into()
        } else {
            skip.why().into()
        });
    }
    // One that finished may carry a note on how it started, which says nothing
    // of what came of it. What was cut short as its chat closed does, and that
    // its subagents are still at work says why nothing is known yet.
    let why = firing
        .note()
        .filter(|why| {
            firing.state != FiringState::Succeeded
                || firing.awaits_subagents()
                || why.starts_with(crate::automations::STOPPED_WITH_IT)
        })
        .map(|why| crate::notifications::presentation::line(why, 240))
        .filter(|why| !why.is_empty());
    why.or_else(|| firing.said.clone())
}

/// The automations' rows, with `current`'s marked as the one shown. While
/// `busy`, none can be chosen.
pub(super) fn automations(
    rows: Rc<Vec<AutomationRow>>,
    current: Option<Uuid>,
    busy: bool,
) -> Element<'static, Action> {
    retained(
        AutomationsProps {
            current,
            busy,
            rows,
        },
        build_automations,
    )
}

/// The runs' rows. While `busy`, none can be chosen.
pub(super) fn runs(rows: Rc<Vec<RunRow>>, busy: bool) -> Element<'static, Action> {
    retained(RunsProps { busy, rows }, build_runs)
}

fn build_automations(props: &AutomationsProps) -> Element<'static, Action> {
    #[cfg(test)]
    BUILDS.with(|count| count.set(count.get() + 1));
    widget::column::with_children(
        props
            .rows
            .iter()
            .map(|row| automation_button(row, props.current == Some(row.id), props.busy)),
    )
    .spacing(space::XXS)
    .width(Length::Fill)
    .into()
}

fn automation_button(row: &AutomationRow, selected: bool, busy: bool) -> Element<'static, Action> {
    use crate::automations::FiringState;
    let mut line = crate::ui_controls::list_row(None, row.name.clone())
        .caption(row.facts.clone())
        .name(if row.end == Some(End::UnseenPause) {
            format!(
                "Select automation {}, {}",
                row.name,
                UNSEEN_PAUSE.to_lowercase()
            )
        } else {
            format!("Select automation {}", row.name)
        })
        .description(match row.end {
            Some(End::WaitsForInput) => format!("{} · {}", FiringState::Waiting.label(), row.told),
            Some(End::Failed) => format!("{} · {}", FiringState::Failed.label(), row.told),
            _ => row.told.clone(),
        })
        .selected(selected)
        .on_press_maybe((!busy).then_some(Action::Select(row.id)));
    line = match row.end {
        Some(End::UnseenPause) => line.title_trailing(crate::sidebar::attention_mark(
            crate::sidebar::AttentionState::Unread,
            crate::design::ROW_ICON_SIZE,
        )),
        Some(End::WaitsForInput) => line.title_trailing(
            crate::design::caption(FiringState::Waiting.label())
                .class(cosmic::theme::Text::Custom(crate::design::warning_text)),
        ),
        Some(End::Failed) => line.title_trailing(
            crate::design::caption(FiringState::Failed.label())
                .class(cosmic::theme::Text::Custom(crate::design::destructive_text)),
        ),
        Some(End::Paused) => line.title_trailing(paused(row, selected, busy)),
        None => line,
    };
    let content = widget::column::with_capacity(2)
        // The name and the facts are cut to a line each.
        .push(crate::interaction::tooltip(
            line,
            crate::interaction::RichTip::new(row.name.clone()).note(row.told.clone()),
        ))
        .push_maybe(row.held_up.clone().map(|why| {
            widget::container(crate::design::caption(why)).padding([
                0.0,
                crate::design::list::INSET,
                space::XS,
                crate::design::list::INSET,
            ])
        }))
        .width(Length::Fill);
    let offers = row.offers;
    crate::ui_controls::owned(
        row.id,
        crate::interaction::context_menu_lazy(content, move || offers.menu(busy)),
    )
}

/// What says a row's automation is paused, and turns it on. It is as tall as the
/// name's line, so the row reads as it does without it.
fn paused(row: &AutomationRow, selected: bool, busy: bool) -> Element<'static, Action> {
    let blocked = row.offers.enable_refused();
    let button = widget::button::custom(
        widget::container(crate::design::caption("Paused"))
            .class(crate::design::transparent())
            .center_y(Length::Fill),
    )
    .name(format!("Paused. Enable {}", row.name))
    .id(widget::Id::new(format!("automations.paused.{}", row.id)))
    .class(crate::ui_controls::button::secondary_class())
    .padding([0.0, space::XS])
    .height(crate::design::line_body())
    .on_press_maybe((!busy && blocked.is_none()).then_some(Action::Bot(row.id, BotAction::Enable)));
    let button = match blocked {
        Some(reason) => crate::interaction::disabled_tooltip(button, reason),
        None => crate::interaction::tooltip(button, BotAction::Enable.label()),
    };
    // Its press opens the page, whose own button takes a press of its own:
    // neither a double click nor a held Enter goes on to that.
    let button = crate::interaction::closes_whole(
        widget::Id::new(format!("automations.paused.{}.{selected}", row.id)),
        crate::interaction::presses_once(button),
    );
    // The word ends where the other rows' do. Space presses it rather than
    // the row around it.
    widget::container(crate::interaction::space_presses(button))
        .class(crate::design::transparent())
        .padding(cosmic::iced::Padding::ZERO.right(-space::XS))
        .into()
}

fn run_button(row: &RunRow, busy: bool) -> Element<'static, Action> {
    let mut lines = widget::column::with_capacity(2)
        .spacing(space::XXS)
        .push(crate::design::body(row.label.clone()));
    let mut name = row.label.clone();
    if let Some(outcome) = &row.outcome {
        lines = lines.push(crate::ui_controls::FadeText::caption(outcome.clone()));
        name.push_str(". ");
        name.push_str(outcome);
    }
    widget::button::custom(lines)
        .name(name)
        .padding([space::XS, crate::design::list::INSET])
        .class(crate::sidebar::sidebar_button_style(false))
        .height(Length::Shrink)
        .width(Length::Fill)
        .on_press_maybe((!busy).then_some(Action::Run(row.id)))
        .into()
}

fn build_runs(props: &RunsProps) -> Element<'static, Action> {
    #[cfg(test)]
    BUILDS.with(|count| count.set(count.get() + 1));
    widget::column::with_children(
        props
            .rows
            .iter()
            .map(|row| crate::ui_controls::owned(row.id, run_button(row, props.busy))),
    )
    .spacing(space::XXS)
    .width(Length::Fill)
    .into()
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            test_support::automation,
            tests::{buttons, run_of},
        },
        *,
    };
    use crate::automations::{FiringState, HistoryPage, Trigger};
    use cosmic::iced::{
        Size, mouse,
        runtime::{UserInterface, user_interface::Cache},
    };

    fn owner(index: usize) -> Automation {
        let mut owner = automation();
        owner.id = Uuid::from_u128(index as u128 + 1);
        owner.definition.name = format!("Automation {index:02}");
        owner.enabled = true;
        owner
    }

    fn firing(owner: &Automation, index: u64) -> Firing {
        Firing {
            id: Uuid::from_u128(1_000 + u128::from(index)),
            automation: owner.id,
            name: owner.definition.name.clone(),
            revision: 1,
            trigger: Trigger::Manual {
                request: Uuid::new_v4(),
            },
            state: FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: 1_000 + index,
            started_ms: None,
            finished_ms: None,
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
        }
    }

    /// A run that a command or another program started was not started by hand.
    #[test]
    fn a_triggered_run_says_what_triggered_it() {
        let mut run = firing(&owner(0), 0);
        assert_eq!(started_by(&run), "Started by hand");
        run.trigger_source = Some("cat news".into());
        assert_eq!(started_by(&run), "Triggered (cat news)");
        assert!(run_label(&run, false, &Calendar::now()).contains("Triggered (cat news)"));
    }

    fn history(owner: &Automation) -> HistoryPage {
        HistoryPage {
            firings: (0..PAGE as u64).rev().map(|at| firing(owner, at)).collect(),
            next: None,
        }
    }

    /// A pane showing the first of a page of automations and its runs.
    fn populated() -> State {
        let owners: Vec<_> = (0..PAGE).map(owner).collect();
        State {
            rows: owners
                .iter()
                .map(|owner| owner.summary(None))
                .collect::<Vec<_>>()
                .into(),
            list_status: ListStatus::Loaded,
            history: history(&owners[0]).firings.into(),
            history_status: HistoryStatus::Loaded,
            selected: owners.into_iter().next(),
            calendar: Some(Calendar::at_unix_ms(1_800_000_000_000)),
            ..State::default()
        }
    }

    fn frame(state: &State, width: f32, cache: Cache, renderer: &mut cosmic::Renderer) -> Cache {
        let mut ui = UserInterface::build(state.view(), Size::new(width, 700.0), cache, renderer);
        ui.draw(
            renderer,
            &cosmic::theme::active(),
            &cosmic::iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        ui.into_cache()
    }

    fn builds() -> usize {
        BUILDS.with(std::cell::Cell::get)
    }

    fn derivations() -> usize {
        DERIVATIONS.with(std::cell::Cell::get)
    }

    /// Frames and updates that change nothing the rows say neither derive
    /// nor build them.
    #[test]
    fn unrelated_updates_keep_the_rows() {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut state = populated();
        let cache = frame(&state, 900.0, Cache::new(), &mut renderer);
        let (built, derived) = (builds(), derivations());
        assert!(built > 0 && derived > 0, "both lists were drawn");

        let mut cache = frame(&state, 900.0, cache, &mut renderer);
        state.set_labels(Vec::new(), true);
        state.set_turned_off(BTreeSet::new());
        state.set_unseen_pauses(BTreeSet::new());
        for _ in 0..3 {
            cache = frame(&state, 900.0, cache, &mut renderer);
        }
        state.changed();
        assert!(state.update(Action::Tick).is_some(), "read behind the rows");
        cache = frame(&state, 900.0, cache, &mut renderer);
        assert_eq!((builds(), derivations()), (built, derived));

        // Something they say changing does.
        let paused = state.rows[1].id;
        state.rows[1].enabled = false;
        state.set_unseen_pauses(BTreeSet::from([paused]));
        frame(&state, 900.0, cache, &mut renderer);
        assert_eq!(derivations(), derived + 1, "only the automations' rows");
        assert_eq!(builds(), built + 1);
    }

    #[test]
    fn rows_follow_the_search_and_the_minute() {
        let mut state = populated();
        let at = |second| {
            Calendar::new(
                jiff::Timestamp::from_second(second).unwrap(),
                jiff::tz::TimeZone::UTC,
            )
        };
        let first = state.automation_rows(&at(6_000));
        assert_eq!(first.len(), PAGE);
        assert!(Rc::ptr_eq(&first, &state.automation_rows(&at(6_059))));
        assert!(!Rc::ptr_eq(&first, &state.automation_rows(&at(6_060))));
        state.update(Action::Search("automation 07".into()));
        let found = state.automation_rows(&at(6_060));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Automation 07");
    }

    fn received(state: &mut State, sequence: u64, response: Response) -> Option<Effect> {
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(response)),
        })
    }

    /// Answers the reads the pane asks for from `effect` on, and returns
    /// them in order.
    fn answered(state: &mut State, effect: Option<Effect>, shown: &Automation) -> Vec<Request> {
        let mut asked = Vec::new();
        let mut effect = effect;
        while let Some(Effect::Request { sequence, request }) = effect {
            let response = match &request {
                Request::Show { .. } => Response::Automation(Box::new(shown.clone())),
                Request::History { .. } => Response::History(history(shown)),
                Request::List { .. } => Response::Listed(state.rows.clone()),
                request => panic!("unexpected read {request:?}"),
            };
            asked.push(request);
            effect = received(state, sequence, response);
        }
        assert!(effect.is_none() && state.pending.is_none());
        asked
    }

    /// What the pane goes on to ask for is known when it asks for the
    /// automation, so it can all be read in one round trip. The row is
    /// marked before that.
    #[test]
    fn an_automation_opens_with_only_the_reads_foreseen() {
        let mut state = populated();
        state.selected = None;
        let opened = owner(3);
        let effect = state.update(Action::Select(opened.id));
        assert_eq!(state.current_row(), Some(opened.id));
        let foreseen = state.read_with();
        let asked = answered(&mut state, effect, &opened);
        assert_eq!(asked[0], Request::Show { id: opened.id });
        assert_eq!(asked[1..], foreseen);
        assert_eq!(foreseen.len(), 1, "its runs");
        assert_eq!(state.selected.as_ref().unwrap().id, opened.id);
        assert_eq!(state.history.len(), PAGE);
    }

    #[test]
    fn a_change_is_read_with_only_the_reads_foreseen() {
        let mut state = populated();
        state.changed();
        let effect = state.update(Action::Tick);
        assert!(state.pending.unwrap().1.background_read());
        let shown = state.selected.clone().unwrap();
        let foreseen = state.read_with();
        let asked = answered(&mut state, effect, &shown);
        assert_eq!(asked[1..], foreseen);
        assert_eq!(foreseen.len(), 2, "its runs and the list beside it");
        assert!(!state.read_owed());
    }

    /// Reopening shows the open automation at once, but if it may have
    /// changed out of sight it can't be edited or run before it is read.
    #[test]
    fn a_reopened_automation_is_read_before_it_is_acted_on() {
        let editable = |state: &State| {
            let buttons = buttons(state, 900.0);
            let edit = buttons.iter().find(|(name, _)| name == "Edit");
            edit.expect("the open automation can be edited").1
        };
        let mut state = populated();
        state.reopened();
        assert!(editable(&state), "nothing changed while it was hidden");
        state.set_error("Couldn't pause".into(), true);
        state.told_changed();
        state.reopened();
        assert!(state.error.is_none());
        assert!(!editable(&state));
        let effect = state.update(Action::Tick);
        // Opening it once more doesn't lift that.
        state.reopened();
        assert!(!editable(&state));
        assert_eq!(state.header_progress(false), Some("Refreshing automation…"));
        let shown = state.selected.clone().unwrap();
        answered(&mut state, effect, &shown);
        assert!(editable(&state));
        assert_eq!(state.header_progress(false), None);
    }

    /// Reads of a run say nothing of the automation beneath it.
    #[test]
    fn an_automation_beneath_a_run_is_read_once_the_run_is_left() {
        for leaves in [&[Action::CloseRun][..], &[Action::New, Action::CancelEdit]] {
            automation_is_read_after(leaves);
        }
    }

    fn automation_is_read_after(leaves: &[Action]) {
        let mut state = populated();
        state.run = state.selected.as_ref().map(run_of);
        state.told_changed();
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!("the run is read");
        };
        assert!(matches!(request, Request::ShowFiring { .. }));
        let detail = state.run.clone().unwrap();
        received(&mut state, sequence, Response::Detail(Box::new(detail)));
        // The list behind it is read by itself, for the sidebar's bots.
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!("the list is read");
        };
        assert!(matches!(request, Request::List { .. }));
        let rows = state.rows.to_vec();
        received(&mut state, sequence, Response::Listed(rows));
        assert!(!state.read_owed());
        for action in leaves {
            state.update(action.clone());
        }
        assert!(state.selected_unconfirmed());
        assert!(state.read_owed());
        let effect = state.update(Action::Tick);
        let shown = state.selected.clone().unwrap();
        answered(&mut state, effect, &shown);
        assert!(!state.selected_unconfirmed());
    }

    #[test]
    fn only_actions_that_open_a_draft_need_its_choices() {
        let mut state = populated();
        assert!(state.starts_draft(&Action::New));
        assert!(state.starts_draft(&Action::Edit));
        assert!(!state.starts_draft(&Action::Tick));
        assert!(!state.starts_draft(&Action::Select(Uuid::nil())));
        state.update(Action::New);
        state.update(Action::Field(Field::Name, "Kept".into()));
        // Confirming that the draft may go is what opens the next one.
        state.update(Action::New);
        let generation = state.discard_generation;
        assert!(state.starts_draft(&Action::DiscardDraft(generation)));
        assert!(!state.starts_draft(&Action::DiscardDraft(generation + 1)));
    }
}
