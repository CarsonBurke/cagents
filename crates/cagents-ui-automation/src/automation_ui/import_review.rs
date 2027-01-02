//! The review of a file that holds several bots, where the person says which
//! of them to add.
//!
//! Whoever wrote the file may mean harm, so the page shows all that a bot
//! would run and may do before it is added, and every one is added paused:
//! nothing here can turn one on. Turning it on asks as it does for any bot.

use super::{
    AUTOMATION_PROVIDERS,
    bot_page::{Fact, first_runs_fact, hides_text, kept_fact_row, permissions_fact},
    formatting::provider_index,
    images::{Pictures, numbered, picture_row},
    page,
    triggers::{TriggerRow, trigger_rows},
};
use crate::{
    agent_execution::{Surface, Target},
    automations::{
        CommandChoice, Definition, REMOVED_SINCE, SAVED_OTHERWISE,
        share::{OpenProject, Project, Shared},
    },
    chat::ImageReference,
    design::{self, space},
    hidden_text::{self, reveal, reveal_line, shown_line},
    moment::Calendar,
    settings_widgets::{Setting, field, group},
    ui_controls::{self, CheckState, button},
};
use cosmic::{Element, iced::Length, widget};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};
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
    /// Those of its images that could be read, by [`Shared::unkept_images`].
    pub pictures: Pictures,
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
    /// Shows an image of a bot's, both by their order, on its own.
    OpenImage(usize, usize),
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
    /// Save this under the ID, with the images of `shared` once they are
    /// kept, and answer with [`Message::Saved`] and the same ID.
    Save {
        id: Uuid,
        definition: Box<Definition>,
        shared: Box<Shared>,
    },
    /// Show what these hold on their own, beginning at the one `at`.
    OpenImages { images: Vec<Arc<[u8]>>, at: usize },
    /// Everything chosen was added, the `first` of the `count` the page added
    /// being the one to go on with.
    Done { first: Uuid, count: usize },
}

/// What the page says of a bot, made once: a file may hold megabytes of it.
struct Said {
    name: String,
    /// Beneath its name.
    named: &'static str,
    triggers: Vec<TriggerRow>,
    facts: Vec<Fact>,
    /// Beneath the choice of its project, until one is chosen.
    asks_project: String,
    /// Its instructions, if anything hidden in them is written out or they
    /// have images, which are numbered as a person counts.
    instructions: Option<String>,
    /// Those images, in that order.
    images: Vec<ImageReference>,
}

struct Bot {
    shared: Shared,
    command: SavedCommand,
    pictures: Pictures,
    /// It is made under this, so that asking again adds nothing twice.
    id: Uuid,
    chosen: bool,
    place: Option<usize>,
    said: Said,
    instructions_open: bool,
    failure: Option<String>,
    saved: bool,
    /// It was saved, though its answer was lost, and is no longer what this
    /// page would add.
    changed_since: bool,
}

/// The height a bot takes before one was laid out.
const CARD_ESTIMATE: f32 = 360.0;

pub struct ImportReview {
    bots: Vec<Bot>,
    places: Vec<Place>,
    /// Those still to add, the one asked for now first.
    queue: Vec<usize>,
    /// The person chose something here, or began to import.
    touched: bool,
}

impl ImportReview {
    /// The review of what a file holds, `taken` being the names of the bots
    /// there are.
    pub fn new(found: Vec<Found>, places: Vec<Place>, taken: &[String]) -> Self {
        let calendar = Calendar::now();
        let taken: HashSet<_> = taken.iter().map(String::as_str).collect();
        let mut named: HashMap<_, usize> = HashMap::new();
        for bot in &found {
            *named.entry(bot.shared.name.clone()).or_default() += 1;
        }
        let open: Vec<_> = places.iter().map(|place| place.open.clone()).collect();
        let bots = found
            .into_iter()
            .map(
                |Found {
                     shared,
                     command,
                     pictures,
                 }| Bot {
                    id: Uuid::new_v4(),
                    place: shared
                        .project
                        .as_ref()
                        .and_then(|project| project.find(&open)),
                    said: Said::new(
                        &shared,
                        &command,
                        if taken.contains(shared.name.as_str()) {
                            "You already have a bot of this name"
                        } else if named[&shared.name] > 1 {
                            "Another bot in this file has this name"
                        } else {
                            ""
                        },
                        places.is_empty(),
                        &calendar,
                    ),
                    chosen: shared.project.is_none() || !places.is_empty(),
                    shared,
                    command,
                    pictures,
                    instructions_open: false,
                    failure: None,
                    saved: false,
                    changed_since: false,
                },
            )
            .collect();
        Self {
            bots,
            places,
            queue: Vec::new(),
            touched: false,
        }
    }

    /// Whether the person chose something here, which leaving would lose. Once
    /// some were imported and no other is ticked, the page has done its work.
    pub fn touched(&self) -> bool {
        let done = self.bots.iter().any(|bot| bot.saved) && self.to_add().is_empty();
        self.touched && !done
    }

    /// What leaving would lose.
    pub fn lost(&self) -> Cow<'static, str> {
        let tried = self
            .bots
            .iter()
            .any(|bot| bot.saved || bot.failure.is_some());
        match self.to_add().len() {
            left if tried && left > 0 => format!("{} won't be imported.", bots(left)).into(),
            _ => "What you chose for its bots will be lost.".into(),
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
                self.touched = true;
            }
            Message::Choose(index, chosen) => {
                if self.choosable().contains(&index) {
                    self.bots[index].chosen = chosen;
                    self.touched = true;
                }
            }
            Message::Place(index, place) => self.put(index, place),
            Message::OpenImage(index, at) => {
                let bot = self.bots.get(index)?;
                // In the order they are shown, which the text gives them.
                let images = bot.said.images.iter().filter_map(|shown| {
                    let mut images = bot.shared.images.iter();
                    images.find(|image| image.number == shown.number)
                });
                return Some(Step::OpenImages {
                    images: images.map(|image| image.data.clone()).collect(),
                    at,
                });
            }
            Message::Instructions(index) => {
                if let Some(bot) = self.bots.get_mut(index) {
                    bot.instructions_open ^= true;
                }
            }
            Message::Import => {
                if self.obstacle().is_none() {
                    self.queue = self.to_add();
                    // Should one fail, only this page can try it again without
                    // adding another.
                    self.touched = true;
                    for index in self.queue.clone() {
                        self.bots[index].failure = None;
                    }
                    return self.next();
                }
            }
            // The pane leaves, asking first where something would be lost.
            Message::Close => {}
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
        self.touched = true;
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
            // It was saved and the answer lost, and since then the bot, or what
            // was chosen for it here, has changed.
            Err(unsaved) if unsaved.why.contains(SAVED_OTHERWISE) => {
                bot.saved = true;
                bot.changed_since = true;
            }
            Err(unsaved) => {
                if unsaved.why.contains(REMOVED_SINCE) {
                    // It was added and removed since: the next is a new one.
                    bot.id = Uuid::new_v4();
                }
                bot.failure = Some(if unsaved.unanswered {
                    unsaved.why
                } else {
                    // That it failed is said over all the bots.
                    design::failure_cause(&unsaved.why).to_owned()
                });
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
            definition: Box::new(self.definition(bot)),
            shared: Box::new(bot.shared.clone()),
        })
    }

    fn definition(&self, bot: &Bot) -> Definition {
        let target = bot
            .place
            .map(|place| self.places[place].target.clone())
            .unwrap_or_else(nowhere);
        definition(&bot.shared, &bot.command, target)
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
        cosmic::iced::widget::responsive(|size| self.view_in(size.width)).into()
    }

    fn view_in(&self, width: f32) -> Element<'_, Message> {
        let top = crate::ui_controls::page_top(width);
        let mut content = widget::column::with_capacity(2).spacing(space::L);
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
        let only = match choosable[..] {
            [index] => Some(index),
            _ => None,
        };
        content = content.push(
            ui_controls::culled_column((0..self.bots.len() as u64).collect(), move |index| {
                self.card(index, only == Some(index))
            })
            .spacing(space::L)
            .estimate(CARD_ESTIMATE),
        );
        let page = widget::scrollable(page::column(content, width, space::L, space::XL))
            .id(widget::Id::new("automations.import"))
            .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Fill)
            .width(Length::Fill);
        widget::column::with_children(vec![
            page::column(self.header(), width, top, 0.0).into(),
            crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
                ui_controls::keep_in_place(page),
                design::base,
            )),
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
        let obstacle = obstacle.filter(|_| !self.importing());
        if let Some(obstacle) = &obstacle {
            import = import.disabled_reason(obstacle.clone());
        }
        let failed = self.which(|bot| bot.failure.is_some()).len();
        // What holds the import up is said where it is read without pointing
        // at the button.
        let says = match obstacle {
            Some(obstacle) => design::body(obstacle),
            None if failed > 0 => design::body(format!("{} couldn't be imported", bots(failed))),
            None => design::description("Each is added turned off."),
        };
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
            says.into(),
        ])
        .spacing(design::rhythm::TITLE_TO_DESCRIPTION);
        ui_controls::labeled_controls(title, [leave.into(), import.into()])
            .min_label(page::NAME_MIN_WIDTH)
            .label_gap(space::M)
            .spacing(space::S)
            .into()
    }

    /// The bot at `index`, the `only` one there is to choose or one of several.
    fn card(&self, index: usize, only: bool) -> Element<'_, Message> {
        let bot = &self.bots[index];
        let free = !self.importing() && !bot.saved;
        let homeless = bot.shared.project.is_some() && self.places.is_empty();
        let detail = if bot.changed_since {
            "Imported, and changed since"
        } else if bot.saved {
            "Imported, off"
        } else if homeless {
            "Open a project to import it into"
        } else {
            bot.said.named
        };
        let mut choose = ui_controls::field::checkbox(bot.chosen)
            .label(bot.said.name.as_str())
            .break_words()
            .width(Length::Fill)
            .on_toggle_maybe(
                (free && !homeless).then_some(move |chosen| Message::Choose(index, chosen)),
            );
        if only {
            choose = choose.id(focus_id());
        }
        let mut rows: Vec<Setting<'_, Message>> = vec![
            field("", detail, choose.into())
                .label_in_control()
                .error(bot.failure.as_deref()),
        ];
        // What was added is a bot like any other now, with a page of its own.
        if !bot.saved {
            rows.extend(bot.said.triggers.iter().map(TriggerRow::kept));
            rows.extend(bot.said.facts.iter().map(kept_fact_row));
            if bot.shared.project.is_some() && !homeless {
                let options: Vec<_> = self.places.iter().map(|it| it.label.clone()).collect();
                let detail = match bot.place {
                    Some(_) => "",
                    None => bot.said.asks_project.as_str(),
                };
                let select = ui_controls::field::select(options, bot.place, move |place| {
                    Message::Place(index, place)
                })
                .name("Project")
                .asks("Choose a project");
                rows.push(field("Project", detail, select.into()));
            }
            let open = bot.instructions_open;
            let toggle = button::disclosure("Show instructions", "Hide instructions", open)
                .outdent()
                .on_press(Message::Instructions(index));
            rows.push(field("", "", toggle.into()).label_in_control());
            if open {
                let instructions = bot
                    .said
                    .instructions
                    .as_ref()
                    .unwrap_or(&bot.shared.instructions);
                // A row of its own, as tall as they are: the button's is one
                // line, whatever is in it.
                let text = design::body(instructions.as_str())
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill);
                let pictures = picture_row(
                    &format!("import-{index}"),
                    &bot.said.images,
                    &bot.pictures,
                    0,
                    |at| Message::OpenImage(index, at),
                    None,
                );
                rows.push(
                    field(
                        "",
                        "",
                        widget::column::with_capacity(2)
                            .spacing(space::M)
                            .width(Length::Fill)
                            .push(text)
                            .push_maybe(pictures)
                            .into(),
                    )
                    .label_in_control()
                    .stacked(),
                );
            }
        }
        group("", "", rows)
            .view("", "")
            .expect("nothing is searched for")
    }
}

/// No place at all, as a bot without a project is saved with.
fn nowhere() -> Target {
    Target {
        repository: Default::default(),
        directory: Default::default(),
        placement: None,
    }
}

fn definition(shared: &Shared, command: &SavedCommand, target: Target) -> Definition {
    Definition {
        command: match command {
            SavedCommand::Followed(choice) => Some(choice.clone()),
            SavedCommand::Missing | SavedCommand::Different => None,
        },
        ..shared.definition(target)
    }
}

impl Said {
    /// What is said of `shared`, which nothing here has yet a place for if
    /// `homeless`.
    fn new(
        shared: &Shared,
        command: &SavedCommand,
        named: &'static str,
        homeless: bool,
        calendar: &Calendar,
    ) -> Self {
        let definition = definition(shared, command, nowhere());
        let mut facts = facts(shared, command, &definition);
        let mut asks_project = String::new();
        match &shared.project {
            None => facts.push(Fact::new(
                "Project",
                "No project",
                "Its runs share a folder of their own",
            )),
            Some(project) if homeless => {
                facts.push(Fact::new("Project", project_in_full(project), ""));
            }
            Some(project) => {
                asks_project = format!("It was in {}", project_in_full(project));
            }
        }
        let (text, images) = numbered(&shared.instructions, &shared.unkept_images());
        Self {
            name: revealed_line(&shared.name).into_owned(),
            named,
            triggers: trigger_rows(&definition, calendar),
            facts,
            asks_project,
            instructions: reveal(&text).or_else(|| (!images.is_empty()).then_some(text)),
            images,
        }
    }
}

/// All a bot would run besides its triggers' commands, and what it may do.
fn facts(shared: &Shared, saved: &SavedCommand, definition: &Definition) -> Vec<Fact> {
    let agent = &definition.agent;
    let mut facts = Vec::with_capacity(8);
    // Its answers let other agents go on, which the trigger alone doesn't say.
    if definition.has_permission_prompt() {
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
    facts.push(Fact::new("Agent", runs_on, "").by(agent.provider));
    // Its own defaults go without saying, as on a bot's page.
    facts.extend(
        agent
            .model
            .as_deref()
            .map(|model| Fact::new("Model", revealed_line(model), "")),
    );
    facts.extend(agent.reasoning_effort.as_deref().map(|effort| {
        let effort = crate::launch_form::effort_label(effort);
        Fact::new("Effort", revealed_line(&effort), "")
    }));
    facts.push(permissions_fact(definition));
    facts.push(Fact::new("Each run", definition.each_run(), ""));
    if !shared.images.is_empty() {
        let images = match shared.images.len() {
            1 => "1 image".to_owned(),
            count => format!("{count} images"),
        };
        facts.push(Fact::new("Instructions", format!("With {images}"), ""));
    }
    if let Some(command) = &shared.command {
        let name = revealed_line(&command.name);
        facts.push(Fact::new(
            "Command",
            name.clone(),
            match saved {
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
    if hides_something(shared, definition) {
        facts.push(Fact::new("Note", hidden_text::NOTE, "").written());
    }
    facts
}

/// Whether anything shown of `shared` had to be written out.
fn hides_something(shared: &Shared, definition: &Definition) -> bool {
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
