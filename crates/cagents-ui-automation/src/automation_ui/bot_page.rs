//! A bot's page: what starts it and what it does, as the rows of Settings its
//! form edits, then its instructions and its runs.

use super::*;
use crate::settings_widgets::{Setting, card, field, list_card, titled};
use crate::ui_controls::{CommonAction, Icon};
use cosmic::iced::widget::text::Wrapping;

/// Something to know of a bot: a row of its card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fact {
    pub(crate) name: &'static str,
    value: String,
    detail: String,
    /// What a change replaces, said before the value.
    was: Option<String>,
    shape: Shape,
    /// The agent whose icon the value stands beside.
    pub(super) provider: Option<Provider>,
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
    pub(crate) fn new(
        name: &'static str,
        value: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name,
            value: value.into(),
            detail: detail.into(),
            was: None,
            shape: Shape::Line,
            provider: None,
        }
    }

    pub(crate) fn written(mut self) -> Self {
        self.shape = Shape::Text;
        self
    }

    pub(super) fn command(mut self) -> Self {
        self.shape = Shape::Command;
        self
    }

    /// Puts the icon of `provider` before the value.
    pub(crate) fn by(mut self, provider: Provider) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Says that it takes the place of `was`. [`Self::write_out`] decides where.
    pub(crate) fn in_place_of(mut self, was: String) -> Self {
        self.was = Some(was);
        self
    }

    /// Says `detail` beneath its name, after how it changed where that is
    /// there.
    pub(crate) fn explain(&mut self, detail: impl Into<String>) {
        let said = std::mem::take(&mut self.detail);
        self.detail = one_after_another(said, detail.into());
    }

    /// Writes out what doesn't show in its lines, and returns whether anything
    /// didn't. A command is made with that written out. As written, what it
    /// replaces stays before the value where one line has room for both, and
    /// goes beneath the name where not, so that neither squeezes the other.
    pub(crate) fn write_out(&mut self) -> bool {
        use crate::hidden_text::{reveal, reveal_line};
        let value = match self.shape {
            Shape::Line => reveal_line(&self.value),
            Shape::Text => reveal(&self.value),
            Shape::Command => None,
        };
        // What an explanation says of several lines can have as many.
        let detail = match self.shape {
            Shape::Text => reveal(&self.detail),
            Shape::Line | Shape::Command => reveal_line(&self.detail),
        };
        let was = self.was.as_deref().and_then(|was| match self.shape {
            Shape::Text => reveal(was),
            Shape::Line | Shape::Command => reveal_line(was),
        });
        let hid = value.is_some() || detail.is_some() || was.is_some();
        if was.is_some() {
            self.was = was;
        }
        if let Some(value) = value {
            self.value = value;
        }
        if let Some(detail) = detail {
            self.detail = detail;
        }
        if let Some(was) = self.was.take() {
            if self.shape == Shape::Line && columns(&was) + columns(&self.value) <= CHANGE_ON_A_LINE
            {
                self.was = Some(was);
            } else {
                let said = std::mem::take(&mut self.detail);
                self.detail = one_after_another(format!("Was {was}"), said);
            }
        }
        hid
    }

    /// All it says, as a line of text.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn line(&self) -> String {
        let Self {
            name,
            value,
            detail,
            was,
            ..
        } = self;
        let was = was
            .as_ref()
            .map_or_else(String::new, |was| format!("{was} → "));
        if detail.is_empty() {
            format!("{name}: {was}{value}")
        } else {
            format!("{name}: {was}{value} ({detail})")
        }
    }
}

/// The most columns of what was and what is that share a line.
const CHANGE_ON_A_LINE: usize = 48;

/// How many columns `text` takes at most, where a Latin letter takes one.
fn columns(text: &str) -> usize {
    text.chars()
        .map(|character| if character.is_ascii() { 1 } else { 2 })
        .sum()
}

/// `first`, then `second` as a sentence of its own, where both say anything.
fn one_after_another(first: String, second: String) -> String {
    match (first.is_empty(), second.is_empty()) {
        (true, _) => second,
        (_, true) => first,
        _ => format!("{first}. {second}"),
    }
}

/// `facts` on a card, as Settings has its rows.
pub(crate) fn facts_card<'a, Message: Clone + 'static>(facts: Vec<Fact>) -> Element<'a, Message> {
    rows_card(facts.into_iter().map(fact_row).collect())
}

/// `rows` on a card without a title.
pub(super) fn rows_card<'a, Message: Clone + 'static>(
    rows: Vec<Setting<'a, Message>>,
) -> Element<'a, Message> {
    crate::settings_widgets::group("", "", rows)
        .view("", "")
        .unwrap_or_else(|| widget::Space::new().into())
}

/// `fact` as a row of a card.
pub(super) fn fact_row<'a, Message: Clone + 'static>(fact: Fact) -> Setting<'a, Message> {
    row_of(
        fact.name,
        fact.was.map(Cow::Owned),
        fact.value.into(),
        fact.detail.into(),
        fact.shape,
        fact.provider,
    )
}

/// `fact` as a row of a card, for a page that keeps what it says.
pub(super) fn kept_fact_row<Message: Clone + 'static>(fact: &Fact) -> Setting<'_, Message> {
    row_of(
        fact.name,
        fact.was.as_deref().map(Cow::Borrowed),
        fact.value.as_str().into(),
        fact.detail.as_str().into(),
        fact.shape,
        fact.provider,
    )
}

/// A command as it runs, to read or to copy and look into. It can go on without
/// a place to break, and nothing of it may run past the edge.
pub(super) fn command_text<'a, Message: Clone + 'static>(
    command: Cow<'a, str>,
) -> Element<'a, Message> {
    widget::selectable_text(command)
        .size(crate::design::text_body())
        .font(cosmic::iced::Font::MONOSPACE)
        .wrapping(Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

fn row_of<'a, Message: Clone + 'static>(
    name: &'static str,
    was: Option<Cow<'a, str>>,
    value: Cow<'a, str>,
    detail: Cow<'a, str>,
    shape: Shape,
    provider: Option<Provider>,
) -> Setting<'a, Message> {
    let written = |value| crate::design::body(value).wrapping(Wrapping::WordOrGlyph);
    let value: Element<'a, Message> = match shape {
        Shape::Line => written(value).into(),
        Shape::Text => written(value).width(Length::Fill).into(),
        Shape::Command => command_text(value),
    };
    let value = match provider {
        Some(provider) => beside_provider(provider, value),
        None => value,
    };
    let value = match was {
        Some(was) => {
            let was = crate::design::body(format!("{was} →"))
                .wrapping(Wrapping::WordOrGlyph)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text));
            widget::row::with_children(vec![was.into(), value])
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into()
        }
        None => value,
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
            "Before each run",
            command_in_full(&precheck.command),
            format!(
                "Runs this on {}, for up to {}.",
                super::devices_row::host().unwrap_or("your computer"),
                lasting(precheck.timeout_seconds)
            ),
        )
        .command(),
    )
}

/// An agent of `provider` and what it is set to beyond its own defaults, on a
/// line.
pub(crate) fn agent_line(
    provider: Provider,
    model: Option<&str>,
    effort: Option<&str>,
    models: &Models,
) -> String {
    let mut line = provider.label().to_owned();
    if let Some(model) = model {
        line.push_str(" · ");
        line.push_str(&models.label(provider, model));
    }
    if let Some(effort) = effort {
        line.push_str(" · ");
        line.push_str(&crate::launch_form::effort_label(effort));
        line.push_str(" effort");
    }
    line
}

/// What the agent of `definition` may do.
pub(super) fn permissions_fact(definition: &Definition) -> Fact {
    let agent = &definition.agent;
    let label = permission_label(agent.provider, agent.permission_mode.as_deref());
    Fact::new("Permissions", crate::hidden_text::shown_line(label), "")
}

/// Where the runs of `definition` work, in the project whose main checkout is
/// `checkout`. Whose events start them is said of each trigger.
pub(super) fn place_fact(definition: &Definition, checkout: &std::path::Path) -> Option<Fact> {
    let target = &definition.agent.target;
    let directory = crate::ui_controls::display_path(&target.directory);
    let placed = !target.directory.as_os_str().is_empty();
    let everywhere = definition.answers_everywhere();
    // The folder of one without a project says nothing: it is its own.
    if definition.bot.project_agnostic {
        let project = if everywhere {
            "Every project"
        } else {
            "No project"
        };
        return Some(Fact::new("Project", project, ""));
    }
    if everywhere {
        return placed.then(|| Fact::new("Runs in", directory, ""));
    }
    Some(if checkout == target.directory {
        // The path alone names it.
        Fact::new("Project", directory, "")
    } else {
        Fact::new("Project", folder_name(checkout), directory)
    })
}

/// Who the runs of `definition` are, named as `accounts` and `models` have it.
pub(super) fn agent_facts<'a>(
    definition: &Definition,
    accounts: impl IntoIterator<Item = &'a AccountChoice>,
    models: &Models,
) -> Vec<Fact> {
    let agent = &definition.agent;
    let account = agent.account.as_ref().map_or(AUTO, |saved| {
        accounts
            .into_iter()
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
            .map(|model| Fact::new("Model", models.label(agent.provider, model), "")),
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

/// The zone the times of `when` are in, if it is a schedule.
fn zone(when: &When) -> Option<jiff::tz::TimeZone> {
    jiff::tz::db().get(&when.schedule()?.timezone).ok()
}

impl State {
    /// What starts `automation`, with when it does next.
    fn triggers(&self, automation: &Automation, calendar: &Calendar) -> Vec<TriggerRow> {
        let definition = &automation.definition;
        let mut rows = trigger_rows(definition, calendar);
        let next = automation.next.as_ref().zip(next_trigger(automation));
        if let Some((next, index)) = next {
            let zone = definition.all_triggers().nth(index).and_then(zone);
            let next = next_moment(calendar, next, zone.as_ref());
            rows[index].note(&format!("Next: {next}"));
        }
        for note in &automation.trigger_notes {
            if let Some(row) = rows.get_mut(note.index) {
                row.note(&normalize_command_timeout_note(&note.said));
            }
        }
        rows
    }

    /// What there is to know of `automation`, but its triggers, its
    /// instructions and its runs.
    pub(super) fn facts(&self, automation: &Automation) -> Vec<Fact> {
        let definition = &automation.definition;
        let mut facts = Vec::with_capacity(8);
        let checkout = self.main_checkout(&definition.agent.target.repository);
        facts.extend(place_fact(definition, checkout));
        let accounts = self.accounts.iter().chain(&self.archived_accounts);
        facts.extend(agent_facts(definition, accounts, &self.models));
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
        let mut controls: Vec<Element<'_, Action>> = Vec::with_capacity(5);
        controls.extend(self.header_progress(busy).map(progress_indicator));
        let paused_by = self.system_pause().map(|pause| pause.cause);
        if let Some(runs) = run_by_hand(selected, paused_by) {
            let again = self
                .manual_requests
                .get(&selected.id)
                .is_some_and(|(revision, _)| *revision == selected.execution_revision);
            let label = if again {
                "Retry run"
            } else {
                BotAction::Run.label()
            };
            let mut run = crate::ui_controls::icon_button(BotAction::Run.icon(), label)
                .id(run_button_id())
                .on_press_maybe((!busy && runs.is_ok()).then_some(Action::RunNow(shown)));
            if let Err(reason) = runs {
                run = run.disabled_reason(reason);
            }
            controls.push(self.pressed_once(run.into()));
        }
        controls.push(
            crate::ui_controls::icon_button(BotAction::Edit.icon(), BotAction::Edit.label())
                .on_press_maybe((!busy).then_some(Action::Edit))
                .into(),
        );
        controls.push(self.more_control(selected, held, busy));
        let on = match self.pending {
            Some((_, Pending::Turn { on })) => on,
            _ => self.stays_on(selected),
        };
        let id = selected.id;
        // A press while another request is under way is dropped where every
        // command is, and leaves the keyboard here.
        controls.push(cagents_ui_kit::bot::switch(
            &crate::hidden_text::shown_line(&selected.definition.name),
            on,
            blocked.filter(|_| !selected.enabled),
            enable_button_id(),
            (!self.selected_unconfirmed()).then_some(move |on| {
                if on {
                    Action::Enable(shown)
                } else {
                    Action::Pause(id)
                }
            }),
        ));
        page::title_row(
            crate::hidden_text::shown_line(&selected.definition.name),
            controls,
        )
    }

    /// Whether `selected` is on, or was as the person changed it and is turned on
    /// again right now.
    fn stays_on(&self, selected: &Automation) -> bool {
        selected.enabled
            || matches!(
                self.pending,
                Some((_, Pending::EnableSaved { was_on: true, .. }))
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
        let mut page = Vec::with_capacity(7);
        page.extend(self.standing(selected, waits));
        let triggers = self.triggers(selected, calendar);
        page.push(self.triggers_section(selected, triggers, waits));
        page.push(facts_card(self.facts(selected)));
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

    /// What starts it, each trigger with what can be done about it.
    fn triggers_section<'a>(
        &'a self,
        selected: &'a Automation,
        triggers: Vec<TriggerRow>,
        busy: bool,
    ) -> Element<'a, Action> {
        let definition = &selected.definition;
        let its: Vec<_> = definition.triggers().collect();
        let row_extras = |index: usize| {
            let mut controls: Vec<Element<'_, Action>> = Vec::with_capacity(3);
            let Some((trigger, when)) = its.get(index).copied() else {
                return (controls, None);
            };
            let note = selected
                .trigger_notes
                .iter()
                .find(|note| note.index == index);
            let found = note.and_then(|note| note.holds.clone());
            controls.extend(found.map(|found| {
                button(
                    "Discard what it found",
                    Action::DiscardFound {
                        id: selected.id,
                        found,
                    },
                    !busy,
                )
            }));
            let editing_timeout = self.time_limit_form.as_ref().filter(|form| {
                form.bot == selected.id && form.target == TimeLimitTarget::Trigger(index)
            });
            if let When::ShellCommand {
                timeout_seconds, ..
            } = when
                && note.is_some_and(|note| is_command_timeout_note(&note.said))
                && editing_timeout.is_none()
            {
                let target = TimeLimitTarget::Trigger(index);
                controls.push(
                    crate::ui_controls::button::secondary("Change time limit")
                        .id(time_limit_opener_id(target))
                        .on_press_maybe((!busy).then_some(Action::OpenTimeLimit {
                            bot: selected.id,
                            target,
                            seconds: *timeout_seconds,
                        }))
                        .into(),
                );
            }
            if when.is_external() {
                controls.push(
                    crate::ui_controls::icon_button(Icon::Copy, "Copy the command that starts it")
                        .on_press(Action::CopyTriggerCommand(selected.id))
                        .into(),
                );
            }
            // A bot needs one.
            if its.len() > 1 {
                controls.push(
                    crate::ui_controls::icon_button(Icon::Close, "Remove trigger")
                        .on_press_maybe((!busy).then_some(Action::RemoveTrigger {
                            id: selected.id,
                            revision: selected.revision,
                            trigger,
                        }))
                        .into(),
                );
            }
            let below = editing_timeout.map(|form| time_limit_editor(form, busy));
            (controls, below)
        };
        let form = self
            .trigger_form
            .as_ref()
            .filter(|form| form.bot == selected.id);
        let last = match form {
            Some(form) => Some(form.view(busy, selected)),
            None => (definition.bot.extra_triggers.len() < crate::automations::MAX_EXTRA_TRIGGERS)
                .then(|| {
                    crate::ui_controls::button::quiet("Add trigger")
                        .icon(Icon::Plus)
                        .outdent()
                        .id(trigger_form::opener_id())
                        .on_press(Action::OpenTriggerForm)
                        .into()
                }),
        };
        triggers_card_with("Triggers", triggers, row_extras, last)
    }

    /// What isn't among its settings: what it is for, what turning it on would
    /// let it do, and why it is held up.
    fn standing<'a>(&'a self, selected: &'a Automation, busy: bool) -> Option<Element<'a, Action>> {
        let mut said: Vec<Element<'_, Action>> = Vec::with_capacity(6);
        said.extend(
            self.read_first
                .as_ref()
                .filter(|asks| asks.of(selected))
                .map(|asks| crate::design::body(asks.says()).into()),
        );
        let builtin = selected.definition.builtin.as_ref();
        said.extend(if self.stays_on(selected) {
            triggers::purpose(&selected.definition)
                .map(|purpose| crate::design::body(purpose).into())
        } else {
            self.before_enabling(selected)
                .map(|allows| crate::design::body(allows).into())
        });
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
        let only_decides = selected.definition.only_answers_prompts();
        if self.lists_decisions()
            && rows.is_empty()
            && (only_decides || !self.history.is_empty())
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
                    button(CommonAction::TryAgain.label(), Action::History, !busy),
                )
                .shown(),
            ])),
            HistoryStatus::Failed(_) => content.push(crate::design::caption(STALE_RUNS)),
            HistoryStatus::Loaded if self.history.is_empty() => content.push(card(vec![
                field(
                    "No runs yet",
                    first_run(&selected.definition),
                    widget::Space::new().into(),
                )
                .shown(),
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
        Some(titled("Runs", content))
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
                    change_cause_label(event.cause),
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
            if matches!(self.pending, Some((_, Pending::ViewRun(_)))) {
                return Err(crate::ui_controls::placeholder("Loading run…").into());
            }
            // They came for a run, and the page says why it isn't shown. That
            // stays where it is, with the keyboard on its button, whatever
            // becomes of the history.
            if self.unopened.is_some() {
                return Ok(Vec::new());
            }
            return Err(match &self.history_status {
                HistoryStatus::Failed(error) => {
                    crate::ui_controls::placeholder("Couldn't load run history")
                        .icon(crate::ui_controls::Icon::Warning.handle())
                        .detail(crate::design::failure_cause(error))
                        .action(
                            crate::ui_controls::button::secondary(CommonAction::TryAgain.label())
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

/// Which of its triggers the next run of `automation` is due by, by its place.
fn next_trigger(automation: &Automation) -> Option<usize> {
    use crate::automations::schedule::Compiled;
    let next = automation.next.as_ref()?;
    let mut schedules = automation
        .definition
        .all_triggers()
        .enumerate()
        .filter_map(|(index, when)| Some((index, when.schedule()?)));
    let (first, _) = schedules.clone().next()?;
    if schedules.clone().nth(1).is_none() {
        return Some(first);
    }
    schedules
        .find(|(_, schedule)| {
            Compiled::new(schedule)
                .and_then(|schedule| schedule.next_after(next.due_ms.saturating_sub(1)))
                .is_ok_and(|due| due.due_ms == next.due_ms)
        })
        .map(|(index, _)| index)
}

/// What a person does to give `definition`'s bot its first run, where nothing
/// on its page tells.
fn first_run(definition: &Definition) -> &'static str {
    if definition.has_steward() {
        "Mark work with Steward in Candidates or a worktree's menu."
    } else {
        ""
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
    fn long_instructions_are_cut_where_that_saves_room() {
        assert_eq!(first_part("Review what changed."), None);
        let nearly = "A line\n".repeat(FIRST_LINES + 1);
        assert_eq!(first_part(&nearly), None);
        let long = "A line\n".repeat(40);
        assert_eq!(first_part(&long).unwrap().lines().count(), FIRST_LINES);
        let wide = "é".repeat(3000);
        assert_eq!(first_part(&wide).unwrap().chars().count(), FIRST_CHARACTERS);
    }

    /// When it runs next is said of the schedule it is due by.
    #[test]
    fn a_bots_next_run_is_beside_the_schedule_that_has_it() {
        let at = |bot: &Automation| {
            let triggers = State::default().triggers(bot, &Calendar::now());
            triggers
                .iter()
                .position(|row| format!("{row:?}").contains("Next: "))
        };
        let daily = |hour| {
            When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour, minute: 0 },
                timezone: "UTC".into(),
            })
        };
        let mut bot = super::super::test_support::automation();
        bot.enabled = true;
        bot.definition.when = When::External { label: None };
        bot.definition.bot.extra_triggers = vec![daily(9)];
        bot.next = Some(crate::automations::Occurrence {
            due_ms: 17 * 3_600_000,
            local: "1970-01-01T17:00".into(),
        });
        assert_eq!(at(&bot), Some(1));
        bot.definition.bot.extra_triggers.push(daily(17));
        assert_eq!(at(&bot), Some(2));
    }

    #[test]
    fn bot_page_formats_human_model_and_effort_labels_and_default_permissions() {
        let mut state = State::default();
        state.set_models(Models {
            latest: BTreeMap::from([(
                Provider::Codex,
                vec![crate::chat::Model {
                    id: "gpt-6-luna".into(),
                    label: "GPT-6 Luna".into(),
                    reasoning: vec!["xhigh".into()],
                }],
            )]),
            accounts: BTreeMap::new(),
        });
        let mut bot = super::super::test_support::automation();
        bot.definition.agent.provider = Provider::Codex;
        bot.definition.agent.model = Some("gpt-6-luna".into());
        bot.definition.agent.reasoning_effort = Some("xhigh".into());
        bot.definition.agent.permission_mode = None;
        let facts = state.facts(&bot);
        assert!(
            facts.contains(&Fact::new("Model", "GPT-6 Luna", "")),
            "{facts:?}"
        );
        assert!(
            facts.contains(&Fact::new("Effort", "Extra high", "")),
            "{facts:?}"
        );
        assert!(
            facts.contains(&Fact::new("Permissions", "Default", "")),
            "{facts:?}"
        );
    }

    #[test]
    fn change_cause_label_maps_precheck_to_first_command() {
        use crate::automations::LifecycleCause;
        assert_eq!(
            change_cause_label(LifecycleCause::PrecheckInterrupted),
            "First command interrupted"
        );
        assert_eq!(
            change_cause_label(LifecycleCause::PrecheckRecovered),
            "First command cleanup recovered"
        );
        assert_eq!(
            change_cause_label(LifecycleCause::PrecheckPaused),
            "Paused after first command"
        );
        assert_eq!(change_cause_label(LifecycleCause::Enabled), "Turned on");
    }
}
