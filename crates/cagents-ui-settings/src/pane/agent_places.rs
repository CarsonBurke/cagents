//! How many agents may run at once, and which hold the places now (#4329).
//!
//! The daemon owns both; the application reads them and passes them here.

use cagents::agent_execution::{
    State,
    concurrency::{Caller, Limits, MAX_LIMIT, MIN_LIMIT, Place, Places},
};
use cagents::model::{AgentId, RunId, TerminalId};
use cagents_ui_kit::{
    design::{self, space},
    settings_widgets::{self, Group, Setting, field as setting_field, group as settings_group},
    sidebar,
    ui_controls::{self, fade_text},
};
use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

use super::Action;

/// What the Agents at once settings show.
#[derive(Debug, Clone, Default)]
pub struct AgentPlaces<'a> {
    /// What the daemon last said, and nothing before it did.
    pub places: Option<&'a Places>,
    /// The limits just chosen, until the daemon has taken them.
    pub chosen: Option<Limits>,
    /// Why the last read failed, with the places as they were before it.
    pub unread: Option<&'a str>,
    /// Why the last choice of a limit wasn't made.
    pub refused: Option<&'a str>,
    /// The agent that wasn't closed, and why.
    pub unclosed: Option<(AgentId, &'a str)>,
    /// The interrupted agent being closed.
    pub closing: Option<AgentId>,
    /// Whether every agent is listed, not only the first [`FIRST`].
    pub all: bool,
}

/// What a person does about the places.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentPlacesAction {
    /// Change the limits named, together.
    Limits {
        per_caller: Option<usize>,
        total: Option<usize>,
    },
    Open(TerminalId),
    /// Close this agent, whose interrupted run keeps its place.
    Close(AgentId, RunId),
    ShowAll(bool),
    Retry,
}

const KEYWORDS: &str = "agents at once concurrency limit concurrent running parallel places slots \
                        per_caller total agent-concurrency interrupted";

const IN_USE: &str = "Agents using a place";

/// How many agents are listed before the rest are asked for.
const FIRST: usize = 8;

/// What the limits are offered as. One set elsewhere joins them.
const OFFERED: [usize; 15] = [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, MAX_LIMIT];

pub(super) fn group<'a>(shown: &AgentPlaces<'a>) -> Group<'a, Action> {
    let mut settings = Vec::new();
    match shown.places {
        Some(places) => {
            settings.push(total(shown, places));
            settings.push(per_caller(shown, places));
            settings.push(held(shown, places));
        }
        None => settings.push(unread(shown.unread)),
    }
    settings_group(
        "Agents at once",
        "How many agents may work at the same time. Past that, a new one is refused until another finishes. Chats you write in yourself don’t count.",
        settings,
    )
}

fn unread<'a>(error: Option<&'a str>) -> Setting<'a, Action> {
    let said = match error {
        Some(error) => read_again(error.to_owned()),
        None => design::description("Reading…").into(),
    };
    setting_field(IN_USE, "", said).stacked().keywords(KEYWORDS)
}

fn read_again<'a>(said: String) -> Element<'a, Action> {
    ui_controls::labeled_controls(
        design::body(said),
        [ui_controls::button::secondary("Try again")
            .on_press(Action::AgentPlaces(AgentPlacesAction::Retry))
            .into()],
    )
    .min_label(180.0)
    .label_gap(space::S)
    .into()
}

fn total<'a>(shown: &AgentPlaces<'a>, places: &'a Places) -> Setting<'a, Action> {
    let limits = shown.chosen.unwrap_or(places.limits);
    let used = places.holders.len();
    let detail = if used >= limits.total {
        format!(
            "{used} of {} places in use, so no other can start.",
            limits.total
        )
    } else {
        format!("{used} of {} places in use.", limits.total)
    };
    // One limit alone can't replace a file that can't be used.
    let repair = places.problem.is_some();
    limit(
        "All agents together",
        detail,
        limits.total,
        MAX_LIMIT,
        Limits::default().total,
        move |total| AgentPlacesAction::Limits {
            per_caller: (repair || limits.per_caller > total)
                .then_some(limits.per_caller.min(total)),
            total: Some(total),
        },
    )
    // Under the first of the two, which either change is about.
    .error(shown.refused.or(places.problem.as_deref()))
}

fn per_caller<'a>(shown: &AgentPlaces<'a>, places: &'a Places) -> Setting<'a, Action> {
    let limits = shown.chosen.unwrap_or(places.limits);
    let repair = places.problem.is_some();
    limit(
        "Started by one chat or automation",
        "What you start yourself counts only toward all agents together.",
        limits.per_caller,
        limits.total,
        Limits::default().per_caller.min(limits.total),
        move |per_caller| AgentPlacesAction::Limits {
            per_caller: Some(per_caller),
            total: repair.then_some(limits.total),
        },
    )
}

fn limit<'a>(
    label: &'static str,
    detail: impl Into<std::borrow::Cow<'a, str>>,
    current: usize,
    most: usize,
    default: usize,
    chosen: impl Fn(usize) -> AgentPlacesAction + 'static,
) -> Setting<'a, Action> {
    let mut offered: Vec<usize> = OFFERED
        .into_iter()
        .chain([current, most])
        .filter(|value| (MIN_LIMIT..=most).contains(value))
        .collect();
    offered.sort_unstable();
    offered.dedup();
    let selected = offered.iter().position(|value| *value == current);
    let labels = offered
        .iter()
        .map(|value| {
            if *value == default {
                format!("{value} (default)")
            } else {
                value.to_string()
            }
        })
        .collect();
    settings_widgets::choice(label, detail, labels, selected, move |index| {
        Action::AgentPlaces(chosen(offered[index]))
    })
    .keywords(KEYWORDS)
}

/// The agents that hold places, under who started them.
fn held<'a>(shown: &AgentPlaces<'a>, places: &'a Places) -> Setting<'a, Action> {
    let detail = if places.holders.is_empty() {
        "None now."
    } else if places.holders.iter().any(interrupted) {
        "An interrupted agent keeps its place until you close it or whoever started it goes on with it, as it may not have finished."
    } else {
        ""
    };
    let mut groups: Vec<(&Caller, Vec<&'a Place>)> = Vec::new();
    for place in &places.holders {
        match groups
            .iter_mut()
            .find(|(caller, _)| same(caller, &place.caller))
        {
            Some((_, held)) => held.push(place),
            None => groups.push((&place.caller, vec![place])),
        }
    }
    let per_caller = shown.chosen.unwrap_or(places.limits).per_caller;
    let count = places.holders.len();
    // A button that hides a single row saves nothing.
    let folds = count > FIRST + 1;
    let mut room = if shown.all || !folds {
        usize::MAX
    } else {
        FIRST
    };
    let mut rows: Vec<Element<'a, Action>> = Vec::new();
    for (caller, held) in groups {
        if room == 0 {
            break;
        }
        rows.push(heading(caller, held.len(), per_caller));
        for place in held.into_iter().take(room) {
            room = room.saturating_sub(1);
            rows.push(row(place, shown.closing));
            if let Some((_, error)) = shown
                .unclosed
                .filter(|(agent, _)| *agent == place.holder.agent)
            {
                rows.push(
                    widget::container(
                        design::description(error)
                            .class(cosmic::theme::Text::Custom(design::warning_text)),
                    )
                    .padding([0.0, space::S, space::XS, space::S])
                    .into(),
                );
            }
        }
    }
    if folds {
        let (label, all) = if shown.all {
            ("Show fewer".to_owned(), false)
        } else {
            (format!("Show all {count}"), true)
        };
        rows.push(
            ui_controls::button::quiet(label)
                .compact()
                .on_press(Action::AgentPlaces(AgentPlacesAction::ShowAll(all)))
                .into(),
        );
    }
    // What is listed may have changed since.
    let stale = shown
        .unread
        .map(|error| read_again(format!("This may be out of date. {error}")));
    let list: Element<'a, Action> = if rows.is_empty() {
        iced::widget::Space::new().into()
    } else {
        widget::container(widget::column::with_children(rows).width(Length::Fill))
            .padding(space::XS)
            .class(design::surface(
                Some(design::component_base),
                [design::RADIUS_M; 4],
                true,
            ))
            .width(Length::Fill)
            .into()
    };
    let list = match stale {
        Some(stale) => widget::column::with_children(vec![stale, list])
            .spacing(space::S)
            .width(Length::Fill)
            .into(),
        None => list,
    };
    setting_field(IN_USE, detail, list)
        .stacked()
        .keywords(KEYWORDS)
}

fn interrupted(place: &Place) -> bool {
    place.holder.state == State::Interrupted
}

/// Whether two agents count against the same caller's limit. A chat's title
/// can change between them, and never tells them apart.
fn same(a: &Caller, b: &Caller) -> bool {
    match (a, b) {
        (Caller::Person, Caller::Person) => true,
        (Caller::Session { lineage: a, .. }, Caller::Session { lineage: b, .. }) => a == b,
        (Caller::Automation { id: a, .. }, Caller::Automation { id: b, .. }) => a == b,
        _ => false,
    }
}

fn heading<'a>(caller: &Caller, held: usize, per_caller: usize) -> Element<'a, Action> {
    let who = match caller {
        Caller::Person => "Started by you".to_owned(),
        Caller::Session { title, .. } => title.as_ref().map_or_else(
            || "Started by a chat that is gone".to_owned(),
            |title| format!("Started by “{title}”"),
        ),
        Caller::Automation { name, .. } => name.as_ref().map_or_else(
            || "Started by an automation".to_owned(),
            |name| format!("Started by the automation “{name}”"),
        ),
    };
    let count = match caller {
        Caller::Person => held.to_string(),
        Caller::Session { .. } | Caller::Automation { .. } => format!("{held} of {per_caller}"),
    };
    widget::container(
        widget::row::with_children(vec![
            widget::container(fade_text(who)).width(Length::Fill).into(),
            design::caption(count)
                .class(cosmic::theme::Text::Custom(design::secondary_text))
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .padding([space::XS, space::S])
    .width(Length::Fill)
    .into()
}

fn row<'a>(place: &'a Place, closing: Option<AgentId>) -> Element<'a, Action> {
    let agent = place.holder.agent;
    let title = place.title.as_deref().unwrap_or("Untitled agent");
    let state = match place.holder.state {
        State::Accepted if place.out_of_usage => "Out of usage",
        State::Accepted => "Starting",
        State::Waiting => "Waiting for you",
        State::Interrupted => "Interrupted",
        // Its last answer is in, and its run is about to be recorded so.
        State::Running | State::Succeeded | State::Failed | State::Cancelled => "Working",
    };
    let said = design::caption(state).class(cosmic::theme::Text::Custom(
        if matches!(place.holder.state, State::Waiting | State::Interrupted) {
            design::warning_text
        } else {
            design::secondary_text
        },
    ));
    let open = widget::button::custom(
        widget::row::with_children(vec![
            widget::icon(ui_controls::provider_icon(place.provider))
                .size(design::ROW_ICON_SIZE)
                .into(),
            widget::container(fade_text(title))
                .width(Length::Fill)
                .into(),
            said.into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .name(format!("Open {title}"))
    .description(state)
    .id(widget::Id::new(format!("settings-agent-place-{agent}")))
    .class(sidebar::sidebar_button_style(false))
    .padding([space::XS, space::S])
    .width(Length::Fill)
    .on_press_maybe(
        place
            .session
            .map(|session| Action::AgentPlaces(AgentPlacesAction::Open(session))),
    );
    if !interrupted(place) {
        return open.into();
    }
    let label = if closing == Some(agent) {
        "Closing…"
    } else {
        "Close agent"
    };
    widget::row::with_children(vec![
        open.into(),
        ui_controls::button::secondary(label)
            .compact()
            .name(format!("Close {title}"))
            .on_press_maybe(closing.is_none().then_some(Action::AgentPlaces(
                AgentPlacesAction::Close(agent, place.holder.run),
            )))
            .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into()
}
