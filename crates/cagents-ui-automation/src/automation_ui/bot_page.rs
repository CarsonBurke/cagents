//! A bot's page: what it does, as the rows of Settings its form edits, then
//! its instructions and its runs. The bot inspector draws the same facts from
//! [`State::facts`] with [`facts_card`].

use super::*;
use crate::settings_widgets::{Setting, card, field, list_card, titled};
use cosmic::iced::widget::text::Wrapping;

/// Something to know of a bot: a row of its card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    name: &'static str,
    value: String,
    detail: String,
    /// Which of its triggers it is about, in their order.
    trigger: Option<usize>,
    shape: Shape,
    /// The agent whose icon the value stands beside.
    provider: Option<Provider>,
}

/// How the value of a [`Fact`] is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// At the end of its row.
    Line,
    /// Across the card, for one of several lines.
    Text,
    /// The same, in the font commands have, which tells each character from
    /// the others.
    Command,
}

impl Fact {
    pub(super) fn new(
        name: &'static str,
        value: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name,
            value: value.into(),
            detail: detail.into(),
            trigger: None,
            shape: Shape::Line,
            provider: None,
        }
    }

    pub(super) fn written(mut self) -> Self {
        self.shape = Shape::Text;
        self
    }

    pub(super) fn command(mut self) -> Self {
        self.shape = Shape::Command;
        self
    }

    /// Puts the icon of `provider` before the value.
    pub(super) fn by(mut self, provider: Provider) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Which of the bot's triggers it is about, if one.
    pub fn trigger(&self) -> Option<usize> {
        self.trigger
    }
}

/// `facts` on a card, as Settings has its rows, each ending in what `controls`
/// gives for it.
pub fn facts_card<'a, Message: Clone + 'static>(
    facts: Vec<Fact>,
    mut controls: impl FnMut(&Fact) -> Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let rows = facts
        .into_iter()
        .map(|fact| {
            let controls = controls(&fact);
            fact_row(fact, controls)
        })
        .collect();
    crate::settings_widgets::group("", "", rows)
        .view("", "")
        .unwrap_or_else(|| widget::Space::new().into())
}

/// `fact` as a row of a card, ending in `controls`.
pub(super) fn fact_row<'a, Message: Clone + 'static>(
    fact: Fact,
    controls: Vec<Element<'a, Message>>,
) -> Setting<'a, Message> {
    row_of(
        fact.name,
        fact.value.into(),
        fact.detail.into(),
        fact.shape,
        fact.provider,
        controls,
    )
}

/// `fact` as a row of a card, for a page that keeps what it says.
pub(super) fn kept_fact_row<Message: Clone + 'static>(fact: &Fact) -> Setting<'_, Message> {
    row_of(
        fact.name,
        fact.value.as_str().into(),
        fact.detail.as_str().into(),
        fact.shape,
        fact.provider,
        Vec::new(),
    )
}

fn row_of<'a, Message: Clone + 'static>(
    name: &'static str,
    value: Cow<'a, str>,
    detail: Cow<'a, str>,
    shape: Shape,
    provider: Option<Provider>,
    controls: Vec<Element<'a, Message>>,
) -> Setting<'a, Message> {
    // A command can go on without a place to break, and nothing of it may run
    // past the edge.
    let value = crate::design::body(value).wrapping(Wrapping::WordOrGlyph);
    let value: Element<'a, Message> = match shape {
        Shape::Line => value.into(),
        Shape::Text => value.width(Length::Fill).into(),
        Shape::Command => value
            .font(cosmic::iced::Font::MONOSPACE)
            .width(Length::Fill)
            .into(),
    };
    let value = match provider {
        Some(provider) => beside_provider(provider, value),
        None => value,
    };
    let value = if controls.is_empty() {
        value
    } else {
        widget::row::with_children(std::iter::once(value).chain(controls))
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into()
    };
    let row = field(name, detail, value);
    if shape == Shape::Line {
        row
    } else {
        row.stacked()
    }
}

/// The command `definition` runs before each run, all of it.
pub(super) fn first_runs_fact(definition: &Definition) -> Option<Fact> {
    let precheck = definition.precheck.as_ref()?;
    Some(
        Fact::new(
            "First runs",
            command_in_full(&precheck.command),
            format!("For up to {}", lasting(precheck.timeout_seconds)),
        )
        .command(),
    )
}

/// What the agent of `definition` may do, and what becomes of a run that asks.
pub(super) fn permissions_fact(definition: &Definition) -> Fact {
    let provider = definition.agent.provider;
    let mode = definition.agent.permission_mode.as_deref();
    Fact::new(
        "Permissions",
        crate::hidden_text::shown_line(permission_label(provider, mode)),
        if definition.when.answers_prompts() {
            "It can read files but change nothing.".to_owned()
        } else {
            permission_effect(
                provider,
                mode,
                while_asking(
                    definition.when.stewards(),
                    matches!(definition.when, When::PullRequestMerged { .. }),
                ),
            )
        },
    )
}

/// What starts runs, for where a person agrees to it: with all of a command,
/// and what another program's trigger is called.
pub(super) fn trigger_fact(
    name: &'static str,
    when: &When,
    zone: Option<&jiff::tz::TimeZone>,
    calendar: &Calendar,
) -> Fact {
    match when {
        When::Schedule(schedule) => {
            Fact::new(name, schedule_description(schedule, zone, calendar), "")
        }
        When::ShellCommand {
            command,
            interval_seconds,
            timeout_seconds,
        } => Fact::new(
            name,
            command_in_full(command),
            tried(*interval_seconds, *timeout_seconds),
        )
        .command(),
        When::StewardQueue { at_once, .. } => Fact::new(
            name,
            when_description(when, calendar),
            format!("Up to {at_once} at once"),
        ),
        _ => Fact::new(
            name,
            labeled_external(when).unwrap_or_else(|| {
                crate::hidden_text::shown_line(&when_description(when, calendar)).into_owned()
            }),
            "",
        ),
    }
}

impl State {
    /// What there is to know of `automation`, but its instructions and runs.
    pub fn facts(&self, automation: &Automation, calendar: &Calendar) -> Vec<Fact> {
        let definition = &automation.definition;
        let zone = |when: &When| {
            let timezone = &when.schedule()?.timezone;
            jiff::tz::db().get(timezone).ok()
        };
        let mut facts = Vec::with_capacity(8);
        // Each has a place of its own, so that no line of a command can pass
        // for another trigger.
        for (index, when) in definition.all_triggers().enumerate() {
            let name = if index == 0 { "Trigger" } else { "Also" };
            let zone = zone(when);
            let mut fact = trigger_fact(name, when, zone.as_ref(), calendar);
            fact.trigger = Some(index);
            let next = automation.next.as_ref().filter(|_| index == 0);
            // What turning it on would do, said until it is on.
            let paused = !automation.enabled;
            let notes = [
                (paused && index == 0)
                    .then(|| enabling_note(definition))
                    .flatten(),
                // Said at the first of its kind.
                (paused
                    && definition.all_triggers().take(index).all(|earlier| {
                        std::mem::discriminant(earlier) != std::mem::discriminant(when)
                    }))
                .then(|| enabling_effect(when))
                .flatten()
                .map(str::to_owned),
                next.map(|next| format!("Next: {}", next_moment(calendar, next, zone.as_ref()))),
                automation
                    .trigger_notes
                    .iter()
                    .find(|note| note.index == index)
                    .map(|note| note.said.clone()),
            ];
            for note in notes.into_iter().flatten() {
                if !fact.detail.is_empty() {
                    fact.detail.push('\n');
                }
                fact.detail.push_str(&note);
            }
            facts.push(fact);
        }
        facts.push(self.place_fact(definition));
        facts.extend(self.agent_facts(definition));
        if definition.session_mode == SessionMode::Reuse {
            facts.push(Fact::new(
                "Chat",
                "Runs continue in the same agent",
                match definition.reuse_minutes {
                    None => String::new(),
                    Some(minutes) => format!(
                        "A new one starts after {} idle.",
                        reuse_time_label(Some(minutes))
                    ),
                },
            ));
        }
        facts.extend(first_runs_fact(definition));
        if let Some(command) = &definition.command {
            facts.push(Fact::new(
                "Command",
                format!(
                    "{}{}",
                    command.name,
                    command
                        .input
                        .as_ref()
                        .map(|input| format!(" · {input}"))
                        .unwrap_or_default()
                ),
                "A run follows its instructions as they are when it starts. They now read as below.",
            ));
        }
        if hides_text(definition) {
            facts.push(Fact::new("Note", crate::hidden_text::NOTE, "").written());
        }
        facts
    }

    /// Whose events start its runs and where those work.
    fn place_fact(&self, definition: &Definition) -> Fact {
        let target = &definition.agent.target;
        let checkout = self.main_checkout(&target.repository);
        let directory = crate::ui_controls::display_path(&target.directory);
        let place = if checkout == target.directory || definition.bot.project_agnostic {
            directory
        } else {
            format!("{directory}, a worktree of {}", folder_name(checkout)).into()
        };
        let everywhere = definition.when.scope() == Some(PromptScope::Everywhere);
        let value = if everywhere {
            "Every project".to_owned()
        } else if definition.bot.project_agnostic {
            "No project".to_owned()
        } else if checkout == target.directory && !definition.when.stewards() {
            // The path alone names it.
            return Fact::new("Project", place, "");
        } else {
            folder_name(checkout)
        };
        let detail = if definition.when.stewards() {
            format!(
                "Runs in each item's worktree. One without a worktree runs in {place}{}",
                if everywhere {
                    ", or in its own project's folder"
                } else {
                    ""
                }
            )
        } else if target.directory.as_os_str().is_empty() {
            String::new()
        } else if everywhere || definition.bot.project_agnostic {
            format!("Runs in {place}")
        } else {
            place.into_owned()
        };
        Fact::new("Project", value, detail)
    }

    fn agent_facts(&self, definition: &Definition) -> Vec<Fact> {
        let agent = &definition.agent;
        let account = agent.account.as_ref().map_or(AUTO, |saved| {
            self.accounts
                .iter()
                .chain(&self.archived_accounts)
                .find(|account| account.id == *saved)
                .map_or("Saved account is unavailable", |account| {
                    account.label.as_str()
                })
        });
        let mut facts = vec![Fact::new("Account", account, "").by(agent.provider)];
        // Its own defaults go without saying.
        facts.extend(
            agent
                .model
                .as_deref()
                .map(|model| Fact::new("Model", model, "")),
        );
        facts.extend(
            agent
                .reasoning_effort
                .as_deref()
                .map(|effort| Fact::new("Effort", crate::launch_form::effort_label(effort), "")),
        );
        facts.push(permissions_fact(definition));
        facts
    }

    /// `selected`'s name, and what can be done with it.
    pub(super) fn bot_heading<'a>(
        &'a self,
        selected: &'a Automation,
        busy: bool,
    ) -> Element<'a, Action> {
        // Its runs may still be read beneath what it is.
        let busy = (busy && !self.fills_page()) || self.selected_unconfirmed();
        let shown = Seen::of(selected);
        let held = self.held(selected);
        let blocked = held.filter(|_| selected.blocked.is_some());
        let mut controls: Vec<Element<'_, Action>> = Vec::with_capacity(6);
        controls.extend(self.header_progress(busy).map(progress_indicator));
        if self.history.iter().any(|run| run.agent.is_some()) {
            controls.push(button("Open chat", Action::OpenChat(selected.id), !busy));
        }
        let paused_by = self.system_pause().map(|pause| pause.cause);
        if let Some(runs) = run_by_hand(selected, paused_by) {
            let refused = runs.err();
            let run = crate::ui_controls::button::secondary(BotAction::Run.label())
                .id(run_button_id())
                .on_press_maybe((!busy && refused.is_none()).then_some(Action::RunNow(shown)));
            // Asking again for the prompts that wait is no retry.
            let run = if selected.definition.when.answers_prompts() {
                run
            } else {
                run.instead(
                    "Retry run",
                    self.manual_requests
                        .get(&selected.id)
                        .is_some_and(|(revision, _)| *revision == selected.execution_revision),
                )
            };
            controls.push(self.pressed_once(explained(run, refused)));
        }
        controls.push(button(BotAction::Edit.label(), Action::Edit, !busy));
        // Either keeps the room of both, so the one after it stays put.
        let (pause, enable) = (BotAction::Pause.label(), BotAction::Enable.label());
        controls.push(
            self.pressed_once(explained(
                if selected.enabled {
                    crate::ui_controls::button::secondary(pause)
                        .keep_room_for([enable])
                        .on_press_maybe((!busy).then_some(Action::Pause(selected.id)))
                } else {
                    crate::ui_controls::button::primary(enable)
                        .keep_room_for([pause])
                        .on_press_maybe(
                            (!busy && blocked.is_none()).then_some(Action::Enable(shown)),
                        )
                }
                .id(enable_button_id()),
                blocked,
            )),
        );
        controls.push(self.more_control(selected, held, busy));
        page::title_row(
            crate::hidden_text::shown_line(&selected.definition.name),
            controls,
        )
    }

    /// Why `selected` can't be run by hand or removed yet.
    fn held(&self, selected: &Automation) -> Option<&'static str> {
        held_reason(
            selected.blocked.is_some(),
            selected.active_firing.is_some(),
            self.system_pause().map(|pause| pause.cause),
        )
    }

    /// `selected`'s page, beneath its name.
    pub(super) fn bot_page<'a>(
        &'a self,
        selected: &'a Automation,
        calendar: &Calendar,
        busy: bool,
    ) -> Vec<Element<'a, Action>> {
        let waits = (busy && !self.fills_page()) || self.selected_unconfirmed();
        let mut page = Vec::with_capacity(6);
        page.extend(self.standing(selected, waits));
        page.push(facts_card(self.facts(selected, calendar), |_| Vec::new()));
        page.push(self.instructions(selected));
        if let Some(decisions) = self
            .decisions
            .as_ref()
            .filter(|decisions| selected.id == decisions.automation)
        {
            page.push(self.decisions_view(decisions, calendar, busy));
        }
        page.extend(self.runs_section(selected, calendar, busy));
        page.push(self.changes(selected, calendar, busy));
        page
    }

    /// What isn't among its settings: what it is for, and why it is held up.
    fn standing<'a>(&'a self, selected: &'a Automation, busy: bool) -> Option<Element<'a, Action>> {
        let mut said: Vec<Element<'_, Action>> = Vec::with_capacity(4);
        let builtin = selected.definition.builtin.as_ref();
        said.extend(
            builtin
                .and_then(|it| builtin::description(&it.key))
                .map(|purpose| crate::design::body(purpose).into()),
        );
        if builtin.is_some_and(|it| {
            !builtin::unedited(&selected.definition)
                && builtin::latest(&it.key).is_some_and(|latest| latest > it.version)
        }) {
            said.push(
                crate::design::caption(
                    "cagents has a newer version of this bot. Restore the default to use it.",
                )
                .class(cosmic::theme::Text::Custom(crate::design::muted_text))
                .into(),
            );
        }
        let pause = self.system_pause();
        let folder = self.folder_press();
        // The folder's button is the one thing to do about it.
        said.extend(
            paused_reason(selected, pause)
                .filter(|why| folder.is_none() || !StartProblem::blames_folder(why))
                .map(|why| crate::design::body(why).into()),
        );
        if let Some(press) = folder {
            // A refusal above already says what happened.
            if self.refused_folder().is_none() {
                said.push(crate::design::body(press.doubt.why_paused()).into());
            }
            let held = self.held(selected);
            said.push(explained(
                crate::ui_controls::button::primary(if press.resumes && !selected.enabled {
                    "Use this folder and resume"
                } else {
                    "Use this folder"
                })
                .on_press_maybe((!busy && held.is_none()).then_some(Action::UseFolder(press))),
                held,
            ));
        }
        // It may be far down the history.
        if let Some(run) = blocking_run(selected).filter(|_| {
            pause.map(|pause| pause.cause)
                != Some(crate::automations::LifecycleCause::PrecheckInterrupted)
        }) {
            said.push(button("See the run", Action::Run(run), !busy));
        }
        (!said.is_empty()).then(|| {
            widget::column::with_children(said)
                .spacing(space::S)
                .width(Length::Fill)
                .into()
        })
    }

    /// What its agent is told. All of it shows where a press would start it
    /// for the first time, or anew as a command may read by now; otherwise a
    /// long one is cut short until it is wanted.
    fn instructions<'a>(&'a self, selected: &'a Automation) -> Element<'a, Action> {
        let definition = &selected.definition;
        // An agent may have written them.
        let shown = crate::hidden_text::reveal(&definition.prompt)
            .map_or(Cow::Borrowed(definition.prompt.as_str()), Cow::Owned);
        let start = first_part(&shown).map(str::to_owned);
        let folds = start.is_some() && selected.enabled && definition.command.is_none();
        let open = self.instructions_open == Some(selected.id);
        let text = match start.filter(|_| folds && !open) {
            Some(start) => Cow::Owned(format!("{}…", start.trim_end())),
            None => shown,
        };
        let mut content = widget::column::with_capacity(2)
            .spacing(space::S)
            .width(Length::Fill)
            .push(
                crate::design::body(text)
                    .wrapping(Wrapping::WordOrGlyph)
                    .width(Length::Fill),
            );
        if folds {
            content = content.push(
                crate::ui_controls::button::disclosure("Show all", "Show less", open)
                    .outdent()
                    .on_press(Action::ToggleInstructions),
            );
        }
        titled("Instructions", card(vec![content.into()]))
    }

    /// The runs of the open bot. Those that decided prompts are listed by their
    /// decisions, so only the others need a list of their own.
    fn runs_section<'a>(
        &'a self,
        selected: &'a Automation,
        calendar: &Calendar,
        busy: bool,
    ) -> Option<Element<'a, Action>> {
        let rows = self.run_rows(calendar);
        if self.lists_decisions()
            && rows.is_empty()
            && !matches!(self.history_status, HistoryStatus::Failed(_))
        {
            return None;
        }
        let mut content = widget::column::with_capacity(3)
            .spacing(space::S)
            .width(Length::Fill);
        content = match &self.history_status {
            HistoryStatus::Failed(error) if self.history.is_empty() => content.push(card(vec![
                field(
                    "Couldn't load its runs",
                    crate::design::failure_cause(error),
                    button("Retry", Action::History, !busy),
                )
                .shown(),
            ])),
            HistoryStatus::Failed(_) => content.push(crate::design::caption(STALE_RUNS)),
            HistoryStatus::Loaded if self.history.is_empty() => content.push(card(vec![
                widget::column::with_children([
                    crate::design::heading("No runs yet").into(),
                    crate::design::description(first_run(&selected.definition.when)).into(),
                ])
                .spacing(crate::design::rhythm::LABEL_TO_DESCRIPTION)
                .width(Length::Fill)
                .into(),
            ])),
            HistoryStatus::Loading | HistoryStatus::Unrequested if self.history.is_empty() => {
                content.push(crate::design::caption("Loading runs…"))
            }
            _ => content,
        };
        if !rows.is_empty() {
            content = content.push(list_card(rows::runs(rows, busy)));
        }
        content = content.push_maybe(
            self.history_next
                .is_some()
                .then(|| button("Older runs", Action::MoreHistory, !busy)),
        );
        Some(titled(
            if self.lists_decisions() {
                "Unfinished runs"
            } else {
                "Runs"
            },
            content,
        ))
    }

    /// Who and what changed it, on request.
    fn changes<'a>(
        &'a self,
        selected: &'a Automation,
        calendar: &Calendar,
        busy: bool,
    ) -> Element<'a, Action> {
        let open = self.lifecycle_open == Some(selected.id);
        let mut content = widget::column::with_capacity(3)
            .spacing(space::S)
            .width(Length::Fill)
            .push(
                crate::ui_controls::button::disclosure("Show changes", "Hide changes", open)
                    .outdent()
                    .on_press_maybe((!busy || open).then_some(Action::Lifecycle)),
            );
        if !open {
            return content.into();
        }
        let Some(page) = &self.lifecycle else {
            return content
                .push(crate::design::caption("Reading changes…"))
                .into();
        };
        if page.events.is_empty() {
            content = content.push(crate::design::body("No recorded changes."));
        } else {
            let rows = page.events.iter().map(|event| {
                let occurred = moment(calendar, event.occurred_ms);
                let run = event.firing.map(|firing| {
                    crate::ui_controls::button::secondary("See the run")
                        .name(format!("See the run of {occurred}"))
                        .on_press_maybe((!busy).then_some(Action::Run(firing)))
                        .into()
                });
                field(
                    event.cause.label(),
                    "",
                    widget::row::with_children(
                        std::iter::once(crate::design::body(occurred).into()).chain(run),
                    )
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
                )
                .shown()
            });
            content = content.push(card(rows.collect()));
        }
        // Past the last page, or the button below it leads there.
        if page.earlier_events_unavailable && page.next.is_none() {
            content = content.push(crate::design::body("Earlier changes aren't available."));
        }
        if page.next.is_some() && page.events.len() < crate::automations::MAX_LIFECYCLE_EVENTS {
            content = content.push(button("Older changes", Action::MoreLifecycle, !busy));
        }
        content.into()
    }

    /// Every bot's runs, or what stands in for them, which fills the pane.
    pub(super) fn history_page(
        &self,
        calendar: &Calendar,
        busy: bool,
    ) -> Result<Vec<Element<'_, Action>>, Element<'_, Action>> {
        let rows = self.run_rows(calendar);
        if rows.is_empty() {
            return Err(match &self.history_status {
                HistoryStatus::Failed(error) => {
                    crate::ui_controls::placeholder("Couldn't load run history")
                        .icon(crate::ui_controls::Icon::Warning.handle())
                        .detail(crate::design::failure_cause(error))
                        .action(
                            crate::ui_controls::button::secondary("Retry")
                                .on_press_maybe((!busy).then_some(Action::Refresh)),
                        )
                        .into()
                }
                HistoryStatus::Loaded => crate::ui_controls::placeholder("No runs yet")
                    .icon(crate::ui_controls::Icon::History.handle())
                    .detail("Runs of every bot appear here, newest first.")
                    .into(),
                HistoryStatus::Loading | HistoryStatus::Unrequested => {
                    crate::ui_controls::placeholder("Loading run history…").into()
                }
            });
        }
        let mut page = Vec::with_capacity(3);
        if matches!(self.history_status, HistoryStatus::Failed(_)) {
            page.push(crate::design::caption(STALE_RUNS).into());
        }
        page.push(list_card(rows::runs(rows, busy)));
        if self.history_next.is_some() {
            page.push(button("Older runs", Action::MoreHistory, !busy));
        }
        Ok(page)
    }
}

/// Said over runs that couldn't be read again.
const STALE_RUNS: &str = "These runs may be out of date. Trying again.";

/// How a bot gets its first run, for one that `when` starts.
fn first_run(when: &When) -> &'static str {
    match when {
        // Its decisions say so instead.
        When::PermissionPrompt { .. } => "",
        When::PullRequestMerged { .. } => {
            "While it's enabled, it runs when a worktree's pull request merges."
        }
        When::StewardQueue { .. } => {
            "While it's enabled, it takes the work you mark with Steward, in Candidates or a worktree's menu."
        }
        When::External { .. } => {
            "While it's enabled, it runs when triggered with cagents bot trigger, or when you choose Run now."
        }
        When::ShellCommand { .. } => {
            "While it's enabled, it runs whenever its trigger command exits 0, or when you choose Run now."
        }
        When::Schedule(_) => {
            "It runs on its schedule while it's enabled, or when you choose Run now."
        }
    }
}

/// Whether anything a person agrees to in `definition` holds characters that
/// don't show, which are written out then.
pub(super) fn hides_text(definition: &Definition) -> bool {
    let hides = |command: &str| crate::hidden_text::reveal_command(command).is_some();
    crate::hidden_text::reveal(&definition.prompt).is_some()
        || definition
            .precheck
            .as_ref()
            .is_some_and(|precheck| hides(&precheck.command))
        || definition
            .all_triggers()
            .any(|when| matches!(when, When::ShellCommand { command, .. } if hides(command)))
}

/// The most of its instructions a page starts with, in lines and in characters,
/// so that its runs stay in reach beneath them.
const FIRST_LINES: usize = 8;
const FIRST_CHARACTERS: usize = 700;

/// The start of a `text` too long to show whole, or nothing for one that isn't.
fn first_part(text: &str) -> Option<&str> {
    let lines = text.match_indices('\n').nth(FIRST_LINES - 1);
    let characters = text.char_indices().nth(FIRST_CHARACTERS);
    let end = match (lines, characters) {
        (Some((line, _)), Some((at, _))) => line.min(at),
        (line, at) => line.or(at.map(|(at, _)| (at, ""))).map(|(at, _)| at)?,
    };
    // Little more than this would be hidden for nothing.
    let rest = &text[end..];
    (rest.trim().chars().count() > FIRST_CHARACTERS / 4 || rest.trim().lines().count() > 2)
        .then(|| &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_tried_at_the_pace_a_person_would_say() {
        assert_eq!(tried(300, 30), "Every 5 minutes, for up to 30 seconds");
        assert_eq!(tried(60, 60), "Every minute, for up to 1 minute");
        assert_eq!(tried(3600, 90), "Every hour, for up to 90 seconds");
        assert_eq!(tried(7200, 1), "Every 2 hours, for up to 1 second");
    }

    #[test]
    fn long_instructions_are_cut_where_that_saves_room() {
        assert_eq!(first_part("Review what changed."), None);
        let nearly = "A line\n".repeat(FIRST_LINES + 1);
        assert_eq!(first_part(&nearly), None);
        let long = "A line\n".repeat(40);
        assert_eq!(first_part(&long).unwrap().lines().count(), FIRST_LINES);
        let wide = "é".repeat(3000);
        assert_eq!(first_part(&wide).unwrap().chars().count(), FIRST_CHARACTERS);
    }
}
