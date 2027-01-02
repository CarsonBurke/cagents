//! Automation draft dialog layout, form sections, and decision rows.

use super::*;
use crate::ui_controls::CommonAction;

/// What a decision's prompt asked, as its row says it: without the marks for
/// what the record leaves out, and with only the end of a file's path. The
/// row's tip has the recorded line.
pub(super) fn asked(line: &str) -> String {
    let (said, ending) = line
        .strip_suffix(')')
        .and_then(|line| line.rsplit_once(" ("))
        .unwrap_or((line, ""));
    let ending = match ending {
        "" => String::new(),
        "asks for more" => String::new(),
        ending => format!(
            " ({})",
            ending.strip_suffix(", asks for more").unwrap_or(ending)
        ),
    };
    let said = said.trim_end_matches(['\u{2026}', ' ']);
    let said = match said.split_once(' ') {
        // A command's paths are left as they are run.
        Some((verb @ ("Add" | "Delete" | "Edit" | "Move" | "Write"), files)) => {
            let files: Vec<_> = files.split(" \u{2192} ").map(path_end).collect();
            format!("{verb} {}", files.join(" \u{2192} "))
        }
        _ => said.to_owned(),
    };
    format!("{said}{ending}")
}

/// The last two parts of an absolute `path`, which tell it from others.
fn path_end(path: &str) -> &str {
    path.strip_prefix('/')
        .and_then(|_| path.rmatch_indices('/').nth(1))
        .map_or(path, |(at, _)| &path[at + 1..])
}

/// Semantic icon and colour for a permission reviewer decision, matching
/// [`rows::state_icon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecisionTone {
    Muted,
    Warning,
    Destructive,
}

pub(super) fn decision_icon_kind(outcome: Outcome) -> (crate::ui_controls::Icon, DecisionTone) {
    use crate::ui_controls::Icon;
    match outcome {
        Outcome::Approved | Outcome::Answered => (Icon::Check, DecisionTone::Muted),
        Outcome::Failed | Outcome::TimedOut => (Icon::Error, DecisionTone::Destructive),
        Outcome::Deferred => (Icon::Question, DecisionTone::Warning),
        Outcome::Denied | Outcome::Superseded | Outcome::Withdrawn => {
            (Icon::Cancel, DecisionTone::Muted)
        }
    }
}

fn decision_icon(outcome: Outcome) -> Element<'static, Action> {
    let (icon, tone) = decision_icon_kind(outcome);
    let colour: fn(&cosmic::Theme) -> cosmic::iced::Color = match tone {
        DecisionTone::Muted => crate::design::muted_icon_color,
        DecisionTone::Warning => crate::design::warning_color,
        DecisionTone::Destructive => crate::design::destructive_color,
    };
    widget::icon(icon.handle())
        .size(crate::design::ROW_ICON_SIZE)
        .class(cosmic::theme::Svg::custom(move |theme| {
            cosmic::iced::widget::svg::Style {
                color: Some(colour(theme)),
            }
        }))
        .into()
}

/// One decision: what it did to what the prompt asked, then the session and
/// its reason, opening the session it answered. One on a linked device names
/// the device instead: its session is there, whatever ID it goes by.
pub(super) fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    calendar: &Calendar,
) -> Element<'a, Action> {
    let mut caption = match &decision.device {
        Some(device) => format!("On {}", crate::hidden_text::shown_line(device)),
        None => session.unwrap_or_else(|| "A chat not open here".into()),
    };
    let reason = (!decision.reason.is_empty() && decision.outcome != Outcome::Superseded)
        .then_some(decision.reason.as_str());
    if let Some(reason) = reason {
        caption.push_str(" · ");
        caption.push_str(reason);
    }
    let at = crate::ui_controls::recorded_ms(decision.at_ms);
    let asked = asked(decision.asked());
    // The row's lines are cut to its width and leave some of it out; all of
    // it is a hover away, with the full time of the decision.
    let mut notes: Vec<String> = Vec::with_capacity(2);
    if asked != decision.asked() {
        notes.push(decision.asked().to_owned());
    }
    notes.extend(at.map(|at| calendar.full(at)));
    let mut row =
        crate::ui_controls::list_row(None, format!("{} · {asked}", decision.outcome.label()))
            .icon_element(decision_icon(decision.outcome))
            .caption(caption);
    if let Some(at) = at {
        row = row.trailing(
            crate::design::caption(calendar.compact(at).text)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
        );
    }
    let row = if decision.device.is_some() {
        row.as_text()
    } else {
        row.on_press(Action::OpenPromptSession(decision.session))
            .into()
    };
    let notes = notes.join("\n");
    match (reason, notes.is_empty()) {
        (Some(reason), false) => crate::interaction::tooltip(
            row,
            crate::interaction::RichTip::new(reason.to_owned()).note(notes),
        ),
        (Some(tip), true) => crate::interaction::tooltip(row, tip.to_owned()),
        (None, false) => crate::interaction::tooltip(row, notes),
        (None, true) => row,
    }
}

impl Draft {
    /// Why it wasn't saved, for the place under the Save that was pressed.
    /// The form scrolls beneath it, so the reason is seen from anywhere in it.
    pub(super) fn refusal<'a>(&self, error: Option<&'a str>) -> Option<Element<'a, Action>> {
        let reasons = [self.replaces.then_some(CHANGED_ELSEWHERE), error]
            .into_iter()
            .flatten()
            .map(crate::design::failure)
            .collect::<Vec<_>>();
        (!reasons.is_empty()).then(|| {
            widget::column::with_children(reasons)
                .spacing(space::S)
                .width(Length::Fill)
                .into()
        })
    }

    /// The form's title: the name it will be saved with.
    pub(super) fn title(&self) -> String {
        let name = self.effective_name();
        if name.trim().is_empty() {
            "New bot".to_owned()
        } else {
            crate::hidden_text::shown_line(&name).into_owned()
        }
    }

    pub(super) fn view<'a>(
        &'a self,
        models: &'a Models,
        commands: &'a [commands::Summary],
        accounts: &[AccountChoice],
        turned_off: &BTreeSet<Provider>,
        steward_queue: bool,
        calendar: &Calendar,
        pictures: &images::Pictures,
    ) -> Element<'a, Action> {
        let mut rows = vec![typed_row(
            "Name",
            "",
            self.suggested_name(),
            &self.name,
            Field::Name,
            NAME_WIDTH,
        )];
        rows.extend(self.trigger_rows(steward_queue));
        rows.extend(self.place_rows());
        widget::column::with_children(
            [
                self.allows()
                    .map(|allows| crate::design::body(allows).into()),
                group("", "", rows).view("", ""),
                self.other_triggers(calendar),
                Some(self.instructions(commands, pictures)),
                group(
                    "How it runs",
                    "",
                    self.agent_rows(models, accounts, turned_off),
                )
                .view("", ""),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        )
        .spacing(crate::design::rhythm::SECTION_TO_SECTION)
        .width(Length::Fill)
        .into()
    }

    /// What starts its runs.
    fn trigger_rows(&self, steward_queue: bool) -> Vec<Setting<'_, Action>> {
        // One saved on it still shows what starts it without the queue.
        let offered = if steward_queue || self.stewards() {
            KINDS.len()
        } else {
            STEWARD_QUEUE
        };
        // Where it still answers prompts, its projects say this.
        let drops_devices = self.drops_devices().filter(|_| !self.answers_prompts());
        let detail = if self.drops_triggers() {
            ["Saving removes its other triggers."]
                .into_iter()
                .chain(drops_devices)
                .collect::<Vec<_>>()
                .join(" ")
        } else if let Some(drops) = drops_devices {
            drops.to_owned()
        } else if self.runs_on_merges() {
            "Counts only pull requests from your worktrees.".to_owned()
        } else if self.is_external() {
            match self.base {
                Some((id, _)) => format!("Start it with `cagents bot trigger {id}`."),
                None => "Start it with `cagents bot trigger ID`.".to_owned(),
            }
        } else {
            String::new()
        };
        let kinds = KINDS[..offered].iter().map(|(_, name)| *name).collect();
        let mut rows = vec![
            select_row(
                "Trigger",
                detail,
                kinds,
                Some(self.trigger),
                Action::Trigger,
            )
            .error(self.repeats_trigger().then_some(REPEATS_TRIGGER)),
        ];
        if self.stewards() {
            rows.push(select_row(
                "At once",
                "",
                (1..=MAX_AT_ONCE)
                    .map(|count| count.to_string())
                    .collect::<Vec<_>>(),
                (1..=MAX_AT_ONCE).position(|count| count == self.at_once),
                Action::AtOnce,
            ));
        } else if self.is_external() {
            rows.push(typed_row(
                "Trigger label",
                "",
                "Optional, e.g. deploy script",
                &self.trigger_label,
                Field::TriggerLabel,
                TEXT_INPUT_WIDTH,
            ));
        } else if self.is_shell_command() {
            rows.push(field(
                "Trigger command",
                "Each time it exits with 0, a run starts and is given its output.",
                crate::ui_controls::field::text(
                    "e.g. ./check-inbox --unread",
                    &self.trigger_command,
                )
                .name("Trigger command")
                .keeps_lines()
                .on_input(|value| Action::Field(Field::TriggerCommand, value))
                .width(Length::Fixed(TEXT_INPUT_WIDTH))
                .into(),
            ));
            rows.extend(written_out(crate::hidden_text::reveal_command(
                &self.trigger_command,
            )));
            rows.push(seconds_row(
                "Check every",
                "60",
                &self.trigger_interval,
                Field::TriggerInterval,
            ));
            rows.push(seconds_row(
                "Stop it after",
                "30",
                &self.trigger_timeout,
                Field::TriggerTimeout,
            ));
        } else if !self.answers_prompts() && !self.runs_on_merges() {
            rows.extend(self.schedule_rows());
        }
        rows
    }

    /// What having it on lets it do, as its page says that.
    fn allows(&self) -> Option<String> {
        let own = match self.trigger {
            PERMISSION_PROMPT => Some(When::PermissionPrompt { scope: self.scope }),
            STEWARD_QUEUE => Some(When::StewardQueue {
                scope: self.scope,
                at_once: self.at_once,
            }),
            SHELL_COMMAND_TRIGGER => Some(When::ShellCommand {
                command: String::new(),
                interval_seconds: 0,
                timeout_seconds: 0,
            }),
            _ => None,
        };
        let project = self
            .target
            .and_then(|index| self.targets.get(index))
            .map_or("its project", |target| target.project.as_str());
        let prompt = if self.takes_items() {
            self.prompt.text()
        } else {
            String::new()
        };
        triggers::allows(
            own.iter().chain(&self.extra_triggers),
            project,
            self.precheck,
            &prompt,
            self.answered_on(),
        )
    }

    /// What else starts it, which this form keeps as it is.
    fn other_triggers<'a>(&self, calendar: &Calendar) -> Option<Element<'a, Action>> {
        let others: Vec<_> = self
            .extra_triggers
            .iter()
            .map(|when| TriggerRow::new(when, calendar))
            .collect();
        (!others.is_empty()).then(|| triggers_card("Other triggers", others, |_| Vec::new(), None))
    }

    /// When a schedule starts it.
    fn schedule_rows(&self) -> Vec<Setting<'_, Action>> {
        let mut repeats = select_row(
            "Repeats",
            self.next_run(),
            SCHEDULES.to_vec(),
            Some(self.schedule),
            Action::Schedule,
        );
        if self.schedule == 3 {
            repeats = repeats.beside(
                crate::ui_controls::field::select(
                    WEEKDAYS.to_vec(),
                    Some(self.weekday),
                    Action::Weekday,
                )
                .name("Day")
                .into(),
            );
        }
        let at = match self.schedule {
            0 => widget::row::with_children([
                crate::design::body("at minute").into(),
                typed_input("Minutes past the hour", "0", &self.minute, Field::Minute)
                    .width(Length::Fixed(AMOUNT_INPUT_WIDTH))
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
            4 => typed_input("Cron", "0 9 * * 1-5", &self.cron, Field::Cron)
                .width(Length::Fixed(TEXT_INPUT_WIDTH))
                .into(),
            _ => typed_input("Time", "9:30", &self.time, Field::Time)
                .width(Length::Fixed(TIME_INPUT_WIDTH))
                .into(),
        };
        let mut rows = vec![repeats.beside(at)];
        rows.extend(self.timezone_row());
        rows
    }

    /// Whose clock the schedule goes by, where that isn't this computer's, and
    /// the way back to it.
    fn timezone_row(&self) -> Option<Setting<'_, Action>> {
        let zones = self.timezone_choices();
        if zones.len() == 1 {
            return None;
        }
        let chosen = zones
            .iter()
            .position(|zone| *zone == self.timezone)
            .or(Some(0));
        let names = zones
            .iter()
            .enumerate()
            .map(|(index, zone)| match index {
                0 => format!("This computer’s ({zone})"),
                _ => zone.clone(),
            })
            .collect();
        Some(
            select_row("Timezone", "", names, chosen, move |choice| {
                Action::Field(Field::Timezone, zones[choice].clone())
            })
            .error((!self.knows_timezone()).then_some(UNKNOWN_TIMEZONE)),
        )
    }
}

impl Draft {
    /// What its agent is told: written here, or a saved command's own
    /// instructions.
    fn instructions<'a>(
        &'a self,
        commands: &'a [commands::Summary],
        pictures: &images::Pictures,
    ) -> Element<'a, Action> {
        let title = crate::design::title("Instructions");
        let attach = self.takes_images().then(|| {
            crate::ui_controls::icon_button(crate::ui_controls::Icon::Attachment, "Attach images")
                .on_press(Action::AttachImages)
                .into()
        });
        let controls: Vec<_> = (self.command_picker(commands).into_iter())
            .chain(attach)
            .collect();
        let heading: Element<'a, Action> = if controls.is_empty() {
            title.width(Length::Fill).into()
        } else {
            crate::ui_controls::labeled_controls(title, controls)
                .label_gap(space::S)
                .into()
        };
        let mut section = widget::column::with_capacity(5)
            .spacing(space::S)
            .width(Length::Fill)
            .push(heading);
        if let Some(id) = self.runs_command() {
            section =
                section.push_maybe(group("", "", self.command_rows(id, commands)).view("", ""));
        } else {
            section = section
                .push(
                    crate::ui_controls::field::editor_card("Instructions", &self.prompt)
                        .id(draft_editor_focus_id())
                        .on_action(Action::Prompt)
                        .on_cursor(Action::PromptCursor)
                        .key_binding(|press| {
                            use text_editor::Binding;
                            Some(match Binding::from_key_press(press)? {
                                Binding::Paste => Binding::Custom(Action::PasteInstructions),
                                copy @ (Binding::Copy | Binding::Cut) => Binding::Sequence(vec![
                                    Binding::Custom(Action::CopyInstructions),
                                    copy,
                                ]),
                                binding => binding,
                            })
                        })
                        .inline_chips(self.image_chips(pictures))
                        .min_height(INSTRUCTIONS_HEIGHT)
                        .max_height(INSTRUCTIONS_MAX_HEIGHT),
                )
                .push_maybe(self.image_rows(pictures))
                .push_maybe(
                    group(
                        "",
                        "",
                        written_out(crate::hidden_text::reveal(&self.prompt.text()))
                            .into_iter()
                            .collect(),
                    )
                    .view("", ""),
                );
        }
        if self.takes_items() {
            section = section.push(self.placeholders());
        }
        crate::file_drop::target(
            section,
            ("bot-instructions", self.new_id),
            self.takes_images(),
            Action::DropInstructions,
        )
    }

    /// What a saved command asks for, and what it says.
    fn command_rows<'a>(
        &'a self,
        id: Uuid,
        commands: &'a [commands::Summary],
    ) -> Vec<Setting<'a, Action>> {
        let listed = commands.iter().find(|command| command.id == id);
        let mut rows = Vec::with_capacity(2);
        if let Some(label) = listed.and_then(|command| command.input_label.as_deref()) {
            rows.push(field(
                label,
                "",
                crate::ui_controls::field::text("", self.command_answer(label))
                    .name(label)
                    .keeps_lines()
                    .on_input(Action::CommandInput)
                    .width(Length::Fixed(TEXT_INPUT_WIDTH))
                    .into(),
            ));
        }
        let says: Element<'a, Action> = match self.command_text(commands) {
            Some(Ok(command)) => {
                let text = self.filled_in(&command.definition);
                let revealed = crate::hidden_text::reveal(&text);
                let hides = revealed.is_some();
                widget::column::with_capacity(2)
                    .spacing(space::S)
                    .push(
                        widget::container(crate::design::scrolled(whole(revealed.unwrap_or(text))))
                            .max_height(INSTRUCTIONS_MAX_HEIGHT),
                    )
                    .push_maybe(hides.then(|| crate::design::description(crate::hidden_text::NOTE)))
                    .into()
            }
            Some(Err(why)) => widget::column::with_capacity(2)
                .spacing(space::S)
                .push(crate::design::failure(why))
                .push_maybe(
                    self.command_read
                        .is_some()
                        .then(|| button(CommonAction::TryAgain.label(), Action::ReadCommand, true)),
                )
                .into(),
            None => crate::design::description("Reading what it says…").into(),
        };
        rows.push(field("What it says", "", says).label_in_control().stacked());
        rows
    }

    /// What a saved command tells the agent, with what is typed here in its
    /// place once that is enough for a run.
    fn filled_in(&self, command: &commands::Definition) -> String {
        let question = command.input_label.as_deref();
        let answer = question
            .map(|question| self.command_answer(question))
            .filter(|answer| !answer.trim().is_empty());
        self.working_target()
            .and_then(|index| {
                command
                    .render_unattended(&self.targets[index].target.directory, answer, question)
                    .ok()
            })
            .unwrap_or_else(|| command.prompt.clone())
    }

    /// Chooses between instructions written here and the saved commands that
    /// can run by themselves; nothing while there are none.
    fn command_picker<'a>(
        &'a self,
        commands: &'a [commands::Summary],
    ) -> Option<Element<'a, Action>> {
        if !self.takes_command() {
            return None;
        }
        let mut names = vec!["Written here".to_owned()];
        let mut ids = vec![None];
        for command in commands {
            if command.accepts == Accepts::Nothing {
                names.push(command.name.clone());
                ids.push(Some(command.id));
            }
        }
        // The one it has stays listed, to be seen and changed.
        if let Some(id) = self.command.filter(|id| !ids.contains(&Some(*id))) {
            let listed = commands.iter().find(|command| command.id == id);
            names.push(match listed {
                Some(command) => format!("{} (can't run by itself now)", command.name),
                // Not read yet.
                None if commands.is_empty() => self.command_name.clone(),
                None => format!("{} (removed)", self.command_name),
            });
            ids.push(Some(id));
        }
        if ids.len() == 1 {
            return None;
        }
        let selected = ids.iter().position(|id| *id == self.command);
        Some(
            crate::ui_controls::field::select(names, selected, move |index| {
                Action::Command(ids.get(index).copied().flatten())
            })
            .name("Instructions")
            .into(),
        )
    }
}

use crate::settings_widgets::{
    AMOUNT_INPUT_WIDTH, Setting, TEXT_INPUT_WIDTH, amount, field, group, toggle,
};

/// The least room there is to write the instructions in, and the most they
/// take before they scroll.
const INSTRUCTIONS_HEIGHT: f32 = 130.0;
const INSTRUCTIONS_MAX_HEIGHT: f32 = 360.0;

/// Room for a bot's name.
const NAME_WIDTH: f32 = 280.0;

/// Room for a time of day, such as "9:30 a.m.".
const TIME_INPUT_WIDTH: f32 = 96.0;

/// Text to be read in full: it breaks anywhere rather than run past the edge.
fn whole<'a>(text: String) -> Element<'a, Action> {
    crate::design::body(text)
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// What a field holds with its hidden characters written out, where it has
/// any: the field itself can't show them.
fn written_out<'a>(revealed: Option<String>) -> Option<Setting<'a, Action>> {
    revealed.map(|text| field("Hidden characters", crate::hidden_text::NOTE, whole(text)).stacked())
}

/// A choice among a few values, which stands as plain text at the end of its
/// row until the pointer or the keyboard is on it.
fn select_row<'a, S: AsRef<str> + Clone + 'static>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>>,
    options: Vec<S>,
    selected: Option<usize>,
    choose: impl Fn(usize) -> Action + 'static,
) -> Setting<'a, Action> {
    field(
        label,
        detail,
        crate::ui_controls::field::select(options, selected, choose)
            .name(label)
            .into(),
    )
}

/// A value typed at the end of its row.
fn typed_row<'a>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>>,
    example: impl Into<Cow<'a, str>>,
    value: &'a str,
    typed: Field,
    width: f32,
) -> Setting<'a, Action> {
    field(
        label,
        detail,
        typed_input(label, example, value, typed)
            .width(Length::Fixed(width))
            .into(),
    )
}

fn typed_input<'a>(
    name: &'static str,
    example: impl Into<Cow<'a, str>>,
    value: &'a str,
    typed: Field,
) -> crate::ui_controls::field::TextInput<'a, Action> {
    crate::ui_controls::field::text(example, value)
        .name(name)
        .on_input(move |value| Action::Field(typed, value))
}

/// How many seconds something takes.
fn seconds_row<'a>(
    label: &'static str,
    example: &'static str,
    value: &'a str,
    typed: Field,
) -> Setting<'a, Action> {
    field(
        label,
        "",
        amount(
            crate::ui_controls::field::text(example, value)
                .name(format!("{label}, seconds"))
                .on_input(move |value| Action::Field(typed, value)),
            "seconds",
        ),
    )
}

const UNKNOWN_TIMEZONE: &str = "This computer doesn’t know this timezone. Choose this computer’s.";

const CHANGED_ELSEWHERE: &str = "This bot was changed elsewhere since you opened it. Save again to replace those changes with yours, or leave without saving to see them.";

/// Whether the cursor stands right after a word, a sentence or another
/// placeholder.
pub(super) fn ends_a_word(prompt: &text_editor::Content<cosmic::Renderer>) -> bool {
    let cursor = prompt.cursor().position;
    prompt
        .line(cursor.line)
        .and_then(|line| {
            line.text
                .get(..cursor.column)
                .and_then(|before| before.chars().next_back())
        })
        .is_some_and(|last| last.is_alphanumeric() || ".,;:!?)}".contains(last))
}

/// What the prompt of an automation on the steward queue still lacks to say
/// which item it works on, or how far to take it.
pub(super) fn steward_lack(prompt: &str) -> Option<&'static str> {
    let has = |name: &str| prompt.contains(name);
    if !["{worktree}", "{branch}", "{pull_request}"]
        .into_iter()
        .any(has)
    {
        Some(
            "Without {pull_request}, {branch} or {worktree}, the agent can’t always tell which item it’s for.",
        )
    } else if !has("{mode}") {
        Some("Without {mode}, the agent can’t tell which items you marked to be merged.")
    } else {
        None
    }
}

impl Draft {
    /// What its prompt can hold for each item, each written into it by a
    /// press.
    fn placeholders(&self) -> Element<'_, Action> {
        let names = crate::candidates::steward::PLACEHOLDERS
            .iter()
            .enumerate()
            .map(|(index, (name, stands_for))| {
                crate::interaction::tooltip(
                    crate::ui_controls::button::secondary(*name)
                        .description(format!("Adds {stands_for}"))
                        .on_press(Action::Placeholder(index)),
                    format!("Adds {stands_for}"),
                )
            })
            .collect::<Vec<_>>();
        let mut column = widget::column::with_children(vec![
            crate::design::description("Each of these stands for the item a run works on.").into(),
            widget::row::with_children(names)
                .spacing(space::XS)
                .wrap()
                .into(),
        ])
        .spacing(space::S);
        if let Some(lack) = steward_lack(&self.prompt.text()) {
            column = column.push(crate::design::caption(lack));
        }
        column.into()
    }

    /// Whose events start it and where it runs, then which of the project's
    /// checkouts where that isn't the main one.
    fn place_rows(&self) -> Vec<Setting<'_, Action>> {
        let label = if self.watches() {
            "Projects"
        } else {
            "Project"
        };
        let place = self.place();
        let (names, places): (Vec<_>, Vec<_>) = self.places().into_iter().unzip();
        let chosen = places.iter().position(|offered| Some(*offered) == place);
        let checkouts = self.checkout_choices();
        // Which checkout is nothing to choose for an agent with no work there,
        // unless the one it has is gone.
        let chooses_checkout = matches!(place, Some(Place::Project(_)))
            && checkouts.len() > 1
            && (!self.only_answers_prompts()
                || self.gone_checkout.is_some() && self.gone_checkout == self.target);
        let effect = self.place_effect(chooses_checkout);
        let drops_devices = self.drops_devices().filter(|_| self.answers_prompts());
        let mut rows = vec![select_row(
            label,
            if let Some(drops) = drops_devices {
                drops
            } else if chooses_checkout {
                ""
            } else {
                effect
            },
            names,
            chosen,
            move |choice| Action::Place(places[choice]),
        )];
        rows.extend(self.devices_setting());
        if chooses_checkout {
            let labels = checkouts
                .iter()
                .map(|index| self.targets[*index].label.clone())
                .collect::<Vec<_>>();
            let chosen = checkouts
                .iter()
                .position(|index| Some(*index) == self.target);
            rows.push(select_row(
                "Worktree",
                effect,
                labels,
                chosen,
                move |choice| Action::Target(checkouts[choice]),
            ));
        }
        rows
    }

    /// What the choice of place doesn't say of it: that its runs change files
    /// the person may be working on. It stands by the choice of a checkout
    /// where the form is `choosing` one, and by the project otherwise.
    fn place_effect(&self, choosing: bool) -> &'static str {
        if self.only_answers_prompts() {
            return "";
        }
        let stewards = self.stewards();
        match self.place() {
            None => "",
            Some(Place::Project(_)) => {
                let Some(checkout) = self
                    .target
                    .filter(|_| self.target != self.gone_checkout)
                    .and_then(|index| self.targets.get(index))
                else {
                    return "";
                };
                let named = choosing || !checkout.main;
                match (stewards, named) {
                    (true, true) => {
                        "An item without a worktree is worked on in this checkout, uncommitted changes included."
                    }
                    (true, false) => {
                        "An item without a worktree is worked on in its main checkout, uncommitted changes included."
                    }
                    (false, true) => {
                        "Runs work in this checkout itself, uncommitted changes included."
                    }
                    // A plain folder has no checkouts to tell apart.
                    (false, false) if checkout.target.repository == checkout.target.directory => "",
                    (false, false) => {
                        "Runs work in its main checkout, uncommitted changes included."
                    }
                }
            }
            Some(_) if stewards => {
                "An item without a worktree is worked on in its project’s main checkout, uncommitted changes included."
            }
            Some(Place::OwnFolder) => "",
            Some(Place::KeptCheckout) => {
                "Runs work in this checkout itself, uncommitted changes included."
            }
        }
    }

    /// Which agent runs it, as whom, what it may do, and how its runs follow
    /// one another.
    fn agent_rows<'a>(
        &'a self,
        models: &'a Models,
        accounts: &[AccountChoice],
        turned_off: &BTreeSet<Provider>,
    ) -> Vec<Setting<'a, Action>> {
        let provider = provider(self.provider);
        let known = models;
        let models = self.models(known);
        let mut rows = vec![self.agent_row(turned_off)];
        rows.extend(self.account_row(accounts));
        rows.push(field(
            "Model",
            "",
            self.launch
                .model_select(models, |id| known.label(provider, id), Action::Model)
                .into(),
        ));
        if self.launch.custom {
            rows.push(typed_row(
                "Model ID",
                "",
                "",
                &self.launch.model,
                Field::Model,
                TEXT_INPUT_WIDTH,
            ));
        }
        if let Some(select) = self.launch.effort_select(models, Action::Effort) {
            rows.push(field("Reasoning effort", "", select.into()));
        }
        let choices = self.permission_choices();
        rows.push(select_row(
            "Permissions",
            permission_effect(
                provider,
                optional(&self.permission).as_deref(),
                self.while_asking(),
            ),
            choices
                .iter()
                .map(|mode| permission_label(provider, optional(mode).as_deref()).to_owned())
                .collect(),
            choices.iter().position(|mode| *mode == self.permission),
            Action::Permission,
        ));
        if !self.takes_items() {
            let times = self.reuse_times();
            rows.push(select_row(
                match self.surface {
                    Surface::Chat => "Keep the same chat for",
                    Surface::Terminal => "Keep the same terminal for",
                },
                "",
                std::iter::once("One run".to_owned())
                    .chain(times.iter().map(|time| match time {
                        Some(_) => reuse_time_label(*time),
                        None => "Every run".to_owned(),
                    }))
                    .collect(),
                if self.reuse {
                    times
                        .iter()
                        .position(|time| *time == self.reuse_minutes)
                        .map(|index| index + 1)
                } else {
                    Some(0)
                },
                Action::Keep,
            ));
        }
        if self.takes_precheck() {
            rows.push(toggle(
                "Run a command first",
                "If it fails, the agent isn’t started.",
                self.precheck,
                Action::Precheck,
            ));
            if self.precheck {
                rows.push(
                    field(
                        "Command to run first",
                        "",
                        crate::ui_controls::field::editor("Command to run first", &self.shell)
                            .on_surface(crate::design::raised)
                            .on_action(Action::Shell)
                            .on_cursor(Action::ShellCursor)
                            .height(120)
                            .into(),
                    )
                    .stacked(),
                );
                rows.extend(written_out(crate::hidden_text::reveal_command(
                    &self.shell.text(),
                )));
                rows.push(seconds_row(
                    "Stop it after",
                    "30",
                    &self.timeout,
                    Field::Timeout,
                ));
            }
        }
        rows
    }

    /// The agent its runs use.
    fn agent_row(&self, turned_off: &BTreeSet<Provider>) -> Setting<'_, Action> {
        let choices = self.offered_providers(turned_off);
        let agents: Vec<_> = choices.iter().map(|index| provider(*index)).collect();
        let select = crate::ui_controls::field::select(
            agents.iter().map(|agent| agent.label()).collect::<Vec<_>>(),
            choices.iter().position(|index| *index == self.provider),
            move |choice| Action::Agent(choices[choice]),
        )
        .providers(agents)
        .name("Agent");
        field("Agent", "", select.into())
    }

    /// What each of the accounts `choices` is called, and what it has left as
    /// `listed` now.
    pub(super) fn account_options(
        &self,
        choices: &[DraftAccount],
        listed: &[AccountChoice],
    ) -> (Vec<String>, Vec<String>) {
        choices
            .iter()
            .map(|choice| {
                let DraftAccount::Listed(index) = choice else {
                    return (AUTO.to_owned(), String::new());
                };
                let account = &self.accounts[*index];
                let now = listed.iter().find(|listed| listed.id == account.id);
                (
                    account.label.clone(),
                    now.and_then(|now| now.left.clone()).unwrap_or_default(),
                )
            })
            .unzip()
    }

    /// Which of that agent's accounts they use, where there is a choice.
    fn account_row(&self, listed: &[AccountChoice]) -> Option<Setting<'_, Action>> {
        let choices = self.account_choices()?;
        let (names, left) = self.account_options(&choices, listed);
        let chosen = choices.iter().position(|choice| *choice == self.account);
        let detail: Cow<'_, str> = if self.may_leave_account() {
            "Runs may move to another account when this one is out of usage. Choose it again to keep them on it.".into()
        } else if self.account == DraftAccount::Auto {
            self.auto_account().unwrap_or_default().into()
        } else {
            "".into()
        };
        let error = if self.account == DraftAccount::Gone {
            Some("The account it was saved with is no longer listed. Choose another.")
        } else {
            None
        };
        let select = crate::ui_controls::field::select(names, chosen, move |index| {
            Action::Account(choices[index])
        })
        .notes(left)
        .name("Account");
        Some(field("Account", detail, select.into()).error(error))
    }

    fn knows_timezone(&self) -> bool {
        jiff::tz::db().get(self.timezone.trim()).is_ok()
    }

    /// When the schedule as entered runs next, or why it cannot run, unless
    /// that is its timezone, whose own row says so.
    pub(super) fn next_run(&self) -> String {
        if !self.knows_timezone() {
            return self.pattern().err().unwrap_or_default();
        }
        let calendar = Calendar::now();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        self.schedule()
            .and_then(|schedule| {
                let compiled = crate::automations::schedule::Compiled::new(&schedule)?;
                let next = compiled.next_after(now)?;
                Ok(next_moment(&calendar, &next, Some(compiled.timezone())))
            })
            .map_or_else(|error| error, |next| format!("Next run: {next}"))
    }
}
