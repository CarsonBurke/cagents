//! The review of a file that holds several bots, where the person says which
//! of them to add.
//!
//! Whoever wrote the file may mean harm, so the page shows all that a bot
//! would run and may do before it is added, and every one is added paused:
//! nothing here can turn one on. Turning it on asks as it does for any bot.

use super::{
    AUTOMATION_PROVIDERS, COMPACT_HEADER_WIDTH,
    bot_page::{Fact, fact_row, first_runs_fact, hides_text, permissions_fact, trigger_fact},
    formatting::provider_index,
    page,
};
use crate::{
    agent_execution::{Surface, Target},
    automations::{
        CommandChoice, Definition, PromptScope, REMOVED_SINCE, Request,
        share::{OpenProject, Project, Shared},
    },
    design::{self, space},
    hidden_text::{self, reveal, reveal_line, shown_line},
    moment::Calendar,
    settings_widgets::{Setting, field, group},
    ui_controls::{self, CheckState, button},
};
use cosmic::{Element, iced::Length, widget};
use std::borrow::Cow;
use uuid::Uuid;

/// The first control of the page, for the keyboard to begin at.
pub fn focus_id() -> widget::Id {
    widget::Id::new("automations.import.first")
}

/// An open project a bot can be put in.
#[derive(Debug, Clone)]
pub struct Place {
    /// What the person tells it from the other projects by.
    pub label: String,
    pub open: OpenProject,
    pub target: Target,
}

/// One bot of the file, with what this computer has for it.
#[derive(Debug, Clone)]
pub struct Found {
    pub shared: Shared,
    pub command: SavedCommand,
}

/// What there is here of the saved command a bot of the file ran, if it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedCommand {
    /// None of its name.
    Missing,
    /// One of its name that says something else.
    Different,
    /// One it goes on following; see [`Shared::follows`].
    Followed(CommandChoice),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    ChooseAll(bool),
    Choose(usize, bool),
    /// The place of a bot, both by their order.
    Place(usize, usize),
    Instructions(usize),
    Import,
    /// How the request last asked for went.
    Saved(Uuid, Result<(), Unsaved>),
    Close,
}

/// Why a bot wasn't added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsaved {
    pub why: String,
    /// Nothing answered, so the others needn't be tried now.
    pub unanswered: bool,
}

/// What the page asks of the application.
#[derive(Debug)]
pub enum Step {
    /// Send this, and answer with [`Message::Saved`] and the same ID.
    Save { id: Uuid, request: Box<Request> },
    /// Everything chosen was added, the `first` of the `count` the page added
    /// being the one to go on with.
    Done { first: Uuid, count: usize },
    /// The person left the page.
    Close,
}

struct Bot {
    shared: Shared,
    command: SavedCommand,
    /// It is made under this, so that asking again adds nothing twice.
    id: Uuid,
    chosen: bool,
    place: Option<usize>,
    /// There is a bot of its name already.
    named_before: bool,
    instructions_open: bool,
    failure: Option<String>,
    saved: bool,
}

pub struct ImportReview {
    bots: Vec<Bot>,
    places: Vec<Place>,
    /// Those still to add, the one asked for now first.
    queue: Vec<usize>,
}

impl ImportReview {
    /// The review of what a file holds, `taken` being the names of the bots
    /// there are.
    pub fn new(found: Vec<Found>, places: Vec<Place>, taken: &[&str]) -> Self {
        let open: Vec<_> = places.iter().map(|place| place.open.clone()).collect();
        let bots = found
            .into_iter()
            .map(|Found { shared, command }| Bot {
                id: Uuid::new_v4(),
                place: shared
                    .project
                    .as_ref()
                    .and_then(|project| project.find(&open)),
                named_before: taken.contains(&shared.name.as_str()),
                chosen: shared.project.is_none() || !places.is_empty(),
                shared,
                command,
                instructions_open: false,
                failure: None,
                saved: false,
            })
            .collect();
        Self {
            bots,
            places,
            queue: Vec::new(),
        }
    }

    /// Whether bots are being added, which closing the page would not stop.
    pub fn importing(&self) -> bool {
        !self.queue.is_empty()
    }

    pub fn update(&mut self, message: Message) -> Option<Step> {
        match message {
            Message::Saved(id, result) => return self.saved(id, result),
            // Its answer decides what comes next.
            _ if self.importing() => {}
            Message::ChooseAll(chosen) => {
                let can = self.choosable();
                for index in can {
                    self.bots[index].chosen = chosen;
                }
            }
            Message::Choose(index, chosen) => {
                if self.choosable().contains(&index) {
                    self.bots[index].chosen = chosen;
                }
            }
            Message::Place(index, place) => self.put(index, place),
            Message::Instructions(index) => {
                if let Some(bot) = self.bots.get_mut(index) {
                    bot.instructions_open ^= true;
                }
            }
            Message::Import => {
                if self.obstacle().is_none() {
                    self.queue = self.to_add();
                    for index in self.queue.clone() {
                        self.bots[index].failure = None;
                    }
                    return self.next();
                }
            }
            Message::Close => return Some(Step::Close),
        }
        None
    }

    /// Puts a bot in a project, and with it those of the same project that
    /// have none yet.
    fn put(&mut self, index: usize, place: usize) {
        let Some(bot) = self.bots.get(index).filter(|bot| !bot.saved) else {
            return;
        };
        if place >= self.places.len() {
            return;
        }
        let project = bot.shared.project.clone();
        for (at, bot) in self.bots.iter_mut().enumerate() {
            if at == index || (bot.place.is_none() && bot.shared.project == project) {
                bot.place = Some(place);
            }
        }
    }

    fn saved(&mut self, id: Uuid, result: Result<(), Unsaved>) -> Option<Step> {
        let index = *self.queue.first()?;
        let bot = &mut self.bots[index];
        if bot.id != id {
            return None;
        }
        self.queue.remove(0);
        match result {
            Ok(()) => bot.saved = true,
            Err(unsaved) => {
                if unsaved.why.contains(REMOVED_SINCE) {
                    // It was added and removed since: the next is a new one.
                    bot.id = Uuid::new_v4();
                }
                bot.failure = Some(unsaved.why);
                if unsaved.unanswered {
                    self.queue.clear();
                }
            }
        }
        if self.importing() {
            self.next()
        } else {
            if !self.to_add().is_empty() {
                return None;
            }
            let added = self.which(|bot| bot.saved);
            Some(Step::Done {
                first: self.bots[*added.first()?].id,
                count: added.len(),
            })
        }
    }

    fn next(&self) -> Option<Step> {
        let bot = &self.bots[*self.queue.first()?];
        Some(Step::Save {
            id: bot.id,
            request: Box::new(Request::Create {
                id: Some(bot.id),
                definition: self.definition(bot),
            }),
        })
    }

    fn definition(&self, bot: &Bot) -> Definition {
        let target = bot
            .place
            .map(|place| self.places[place].target.clone())
            .unwrap_or_else(|| Target {
                repository: Default::default(),
                directory: Default::default(),
                placement: None,
            });
        Definition {
            command: match &bot.command {
                SavedCommand::Followed(choice) => Some(choice.clone()),
                SavedCommand::Missing | SavedCommand::Different => None,
            },
            ..bot.shared.definition(target)
        }
    }

    /// The bots whose checkbox does something.
    fn choosable(&self) -> Vec<usize> {
        self.which(|bot| !bot.saved && (bot.shared.project.is_none() || !self.places.is_empty()))
    }

    fn to_add(&self) -> Vec<usize> {
        self.which(|bot| bot.chosen && !bot.saved)
    }

    fn which(&self, is: impl Fn(&Bot) -> bool) -> Vec<usize> {
        let bots = self.bots.iter().enumerate();
        bots.filter(|(_, bot)| is(bot)).map(|(at, _)| at).collect()
    }

    /// Why nothing can be imported yet.
    fn obstacle(&self) -> Option<String> {
        let to_add = self.to_add();
        if to_add.is_empty() {
            return Some("Choose a bot to import".into());
        }
        to_add
            .iter()
            .map(|index| &self.bots[*index])
            .find(|bot| bot.shared.project.is_some() && bot.place.is_none())
            .map(|bot| format!("Choose a project for {}", shown_line(&bot.shared.name)))
    }

    pub fn view(&self) -> Element<'_, Message> {
        cosmic::iced::widget::responsive(|size| self.view_in(size.width, &Calendar::now())).into()
    }

    fn view_in<'a>(&'a self, width: f32, calendar: &Calendar) -> Element<'a, Message> {
        let top = if width < COMPACT_HEADER_WIDTH {
            space::M
        } else {
            space::XL
        };
        let mut content = widget::column::with_capacity(self.bots.len() + 1).spacing(space::L);
        let choosable = self.choosable();
        if choosable.len() > 1 {
            let chosen = choosable.iter().filter(|at| self.bots[**at].chosen).count();
            content = content.push(
                ui_controls::field::checkbox(CheckState::of(chosen, choosable.len()))
                    .id(focus_id())
                    .label("All")
                    .on_toggle_maybe((!self.importing()).then_some(Message::ChooseAll)),
            );
        }
        for (index, bot) in self.bots.iter().enumerate() {
            content = content.push(self.card(index, bot, calendar));
        }
        let page = widget::scrollable(page::column(content, width, space::L, space::XL))
            .id(widget::Id::new("automations.import"))
            .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .class(cosmic::style::iced::Scrollable::Minimal)
            .height(Length::Fill)
            .width(Length::Fill);
        widget::column::with_children(vec![
            page::column(self.header(), width, top, 0.0).into(),
            crate::interaction::overflow_fade_y(
                crate::interaction::reveal_focus(page),
                design::base,
            ),
        ])
        .height(Length::Fill)
        .into()
    }

    /// The page's name and what to do with it, which stay over the bots
    /// however many there are.
    fn header(&self) -> Element<'_, Message> {
        let to_add = self.to_add().len();
        let import = if to_add == 0 {
            "Import".to_owned()
        } else {
            format!("Import {}", bots(to_add))
        };
        let obstacle = self.obstacle();
        let mut import = button::primary(if self.importing() {
            "Importing…".to_owned()
        } else {
            import
        })
        .on_press_maybe((!self.importing() && obstacle.is_none()).then_some(Message::Import));
        if let Some(obstacle) = obstacle.filter(|_| !self.importing()) {
            import = import.disabled_reason(obstacle);
        }
        let leave = if self.bots.iter().any(|bot| bot.saved) {
            "Close"
        } else {
            "Cancel"
        };
        let mut leave =
            button::secondary(leave).on_press_maybe((!self.importing()).then_some(Message::Close));
        if self.choosable().is_empty() {
            leave = leave.id(focus_id());
        }
        let title = widget::column::with_children(vec![
            design::display(format!("{} in this file", bots(self.bots.len()))).into(),
            design::description("Each is added paused.").into(),
        ])
        .spacing(design::rhythm::TITLE_TO_DESCRIPTION);
        ui_controls::labeled_controls(title, [leave.into(), import.into()])
            .min_label(page::NAME_MIN_WIDTH)
            .label_gap(space::M)
            .spacing(space::S)
            .into()
    }

    fn card<'a>(&'a self, index: usize, bot: &'a Bot, calendar: &Calendar) -> Element<'a, Message> {
        let free = !self.importing() && !bot.saved;
        let homeless = bot.shared.project.is_some() && self.places.is_empty();
        let detail = if bot.saved {
            "Imported, paused"
        } else if homeless {
            "Open a project to import it into"
        } else if bot.named_before {
            "You already have a bot of this name"
        } else {
            ""
        };
        let mut choose = ui_controls::field::checkbox(bot.chosen)
            .label(revealed_line(&bot.shared.name))
            .break_words()
            .width(Length::Fill)
            .on_toggle_maybe(
                (free && !homeless).then_some(move |chosen| Message::Choose(index, chosen)),
            );
        if self.choosable() == [index] {
            choose = choose.id(focus_id());
        }
        let mut rows: Vec<Setting<'a, Message>> = vec![
            field("", detail, choose.into())
                .label_in_control()
                .error(bot.failure.as_deref()),
        ];
        // What was added is a bot like any other now, with a page of its own.
        if !bot.saved {
            let definition = self.definition(bot);
            let facts = facts(bot, &definition, calendar).into_iter();
            rows.extend(facts.map(|fact| fact_row(fact, Vec::new())));
            if let Some(project) = &bot.shared.project
                && !homeless
            {
                let options: Vec<_> = self.places.iter().map(|it| it.label.clone()).collect();
                let detail = match bot.place {
                    Some(_) => String::new(),
                    None => format!("It was in {}", project_in_full(project)),
                };
                let select = ui_controls::field::select(options, bot.place, move |place| {
                    Message::Place(index, place)
                })
                .name("Project")
                .placeholder("Choose a project");
                rows.push(field("Project", detail, select.into()));
            }
            let open = bot.instructions_open;
            let mut instructions = widget::column::with_capacity(2).spacing(space::XS).push(
                button::disclosure("Show instructions", "Hide instructions", open)
                    .outdent()
                    .on_press(Message::Instructions(index)),
            );
            if open {
                instructions = instructions.push(
                    design::body(
                        reveal(&bot.shared.instructions)
                            .map_or(Cow::Borrowed(bot.shared.instructions.as_str()), Cow::Owned),
                    )
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill),
                );
            }
            rows.push(field("", "", instructions.into()).label_in_control());
        }
        group("", "", rows)
            .view("", "")
            .expect("nothing is searched for")
    }
}

/// What starts `bot`, all it would run, and what it may do.
fn facts(bot: &Bot, definition: &Definition, calendar: &Calendar) -> Vec<Fact> {
    let agent = &definition.agent;
    // Each trigger has a place of its own, so that no line of a command can
    // pass for another.
    let mut facts: Vec<_> = definition
        .all_triggers()
        .enumerate()
        .map(|(at, when)| {
            let name = if at == 0 { "Trigger" } else { "Also" };
            let zone = when
                .schedule()
                .and_then(|schedule| jiff::tz::db().get(&schedule.timezone).ok());
            trigger_fact(name, when, zone.as_ref(), calendar)
        })
        .collect();
    let everywhere = definition
        .all_triggers()
        .any(|when| when.scope() == Some(PromptScope::Everywhere));
    if everywhere {
        facts.push(Fact::new("Starts for", "Every project", ""));
    }
    // Its answers let other agents go on, which the trigger alone doesn't say.
    if definition.all_triggers().any(|when| when.answers_prompts()) {
        facts.push(Fact::new("Answers for you", "Permission prompts", ""));
    }
    facts.extend(first_runs_fact(definition));
    let mut runs_on = provider_index(agent.provider)
        .map_or(agent.provider.label(), |index| {
            AUTOMATION_PROVIDERS[index].label()
        })
        .to_owned();
    if agent.surface == Surface::Terminal {
        runs_on.push_str(", in a terminal");
    }
    for chosen in [&agent.model, &agent.reasoning_effort]
        .into_iter()
        .flatten()
    {
        runs_on.push_str(" · ");
        runs_on.push_str(&revealed_line(chosen));
    }
    facts.push(Fact::new("Agent", runs_on, ""));
    facts.push(permissions_fact(definition));
    facts.push(Fact::new("Each run", definition.each_run(), ""));
    if let Some(command) = &bot.shared.command {
        let name = revealed_line(&command.name);
        facts.push(Fact::new(
            "Command",
            name.clone(),
            match &bot.command {
                SavedCommand::Followed(_) => "It follows your saved command of this name.",
                SavedCommand::Different => {
                    "Yours says something else, so it keeps the instructions below."
                }
                SavedCommand::Missing => "You have none, so it keeps the instructions below.",
            },
        ));
        facts.extend(
            command
                .input
                .as_ref()
                .map(|input| Fact::new("Its input", revealed_line(input), "")),
        );
    }
    if hides_something(bot, definition) {
        facts.push(Fact::new("Note", hidden_text::NOTE, "").written());
    }
    facts
}

/// Whether anything shown of `bot` had to be written out.
fn hides_something(bot: &Bot, definition: &Definition) -> bool {
    let shared = &bot.shared;
    let agent = &definition.agent;
    let (command, project) = (shared.command.as_ref(), shared.project.as_ref());
    let lines = [
        Some(&shared.name),
        agent.model.as_ref(),
        agent.reasoning_effort.as_ref(),
        agent.permission_mode.as_ref(),
        command.map(|command| &command.name),
        command.and_then(|command| command.input.as_ref()),
        project.map(|project| &project.name),
        project.and_then(|project| project.remote.as_ref()),
    ]
    .into_iter();
    lines.flatten().any(|line| reveal_line(line).is_some()) || hides_text(definition)
}

fn revealed_line(text: &str) -> Cow<'_, str> {
    reveal_line(text).map_or(Cow::Borrowed(text), Cow::Owned)
}

fn project_in_full(project: &Project) -> String {
    let name = revealed_line(&project.name);
    match &project.remote {
        Some(remote) => format!("{name}, {}", revealed_line(remote)),
        None => name.into_owned(),
    }
}

fn bots(count: usize) -> String {
    match count {
        1 => "1 bot".into(),
        _ => format!("{count} bots"),
    }
}

#[cfg(test)]
mod tests;
