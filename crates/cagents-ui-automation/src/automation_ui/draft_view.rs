//! Automation draft dialog layout, form sections, and decision rows.

use super::*;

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

/// One decision: what it did to what the prompt asked, then the session and
/// its reason, opening the session it answered.
pub(super) fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    calendar: &Calendar,
) -> Element<'a, Action> {
    let mut caption = session.unwrap_or_else(|| "A chat not open here".into());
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
            .caption(caption);
    if let Some(at) = at {
        row = row.trailing(
            crate::design::caption(calendar.compact(at).text)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
        );
    }
    let row = row.on_press(Action::OpenPromptSession(decision.session));
    let notes = notes.join("\n");
    match (reason, notes.is_empty()) {
        (Some(reason), false) => crate::interaction::tooltip(
            row,
            crate::interaction::RichTip::new(reason.to_owned()).note(notes),
        ),
        (Some(tip), true) => crate::interaction::tooltip(row, tip.to_owned()),
        (None, false) => crate::interaction::tooltip(row, notes),
        (None, true) => row.into(),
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

    pub(super) fn view<'a>(
        &'a self,
        models: &'a Models,
        commands: &'a [commands::Summary],
        turned_off: &BTreeSet<Provider>,
        steward_queue: bool,
        calendar: &Calendar,
    ) -> Element<'a, Action> {
        // One saved on it still shows what starts it without the queue.
        let triggers = if steward_queue || self.stewards() {
            TRIGGERS.len()
        } else {
            STEWARD_QUEUE
        };
        let mut schedule = widget::column::with_children(vec![form_row(
            "Trigger",
            crate::ui_controls::field::select(
                TRIGGERS[..triggers].to_vec(),
                Some(self.trigger),
                Action::Trigger,
            )
            .name("Trigger"),
        )])
        .spacing(space::S)
        .width(Length::Fill);
        if self.runs_on_merges() {
            schedule = schedule.push(crate::design::caption(
                "Only pull requests from one of your worktrees count. The agent is told which one merged.",
            ));
        } else if self.stewards() {
            schedule = schedule
                .push(form_row(
                    "At once",
                    crate::ui_controls::field::select(
                        (1..=MAX_AT_ONCE)
                            .map(|count| count.to_string())
                            .collect::<Vec<_>>(),
                        (1..=MAX_AT_ONCE).position(|count| count == self.at_once),
                        Action::AtOnce,
                    )
                    .name("At once"),
                ))
                .push(self.placeholders());
        } else if self.is_external() {
            schedule = schedule
                .push(row_input(
                    "Trigger label",
                    "Optional, e.g. deploy script",
                    &self.trigger_label,
                    Field::TriggerLabel,
                    ROW_FIELD_WIDTH,
                ))
                .push(crate::design::caption(match self.base {
                    Some((id, _)) => format!(
                        "Start it with `cagents bot trigger {id}`. Add `--input` or `--stdin` to give the agent text."
                    ),
                    None => "Start it with `cagents bot trigger ID`. Add `--input` or `--stdin` to give the agent text.".to_owned(),
                }));
        } else if self.is_shell_command() {
            schedule = schedule
                .push(row_input(
                    "Trigger command",
                    "e.g. ./check-inbox --unread",
                    &self.trigger_command,
                    Field::TriggerCommand,
                    ROW_FIELD_WIDTH,
                ))
                .push(row_input(
                    "Check every (seconds)",
                    "60",
                    &self.trigger_interval,
                    Field::TriggerInterval,
                    SHORT_FIELD_WIDTH,
                ))
                .push(row_input(
                    "Timeout (seconds)",
                    "30",
                    &self.trigger_timeout,
                    Field::TriggerTimeout,
                    SHORT_FIELD_WIDTH,
                ))
                .push(crate::design::caption(
                    "The command runs as you, outside the agent's permissions. When it exits with 0, a run starts and is given its output. The same output again starts another only after 5 minutes.",
                ));
        } else {
            schedule = schedule.push(form_row(
                "Repeats",
                crate::ui_controls::field::select(
                    SCHEDULES.to_vec(),
                    Some(self.schedule),
                    Action::Schedule,
                )
                .name("Repeats"),
            ));
            if self.schedule == 3 {
                schedule = schedule.push(form_row(
                    "Day",
                    crate::ui_controls::field::select(
                        WEEKDAYS.to_vec(),
                        Some(self.weekday),
                        Action::Weekday,
                    )
                    .name("Day"),
                ));
            }
            schedule = schedule.push(match self.schedule {
                0 => row_input(
                    "Minutes past the hour",
                    "0",
                    &self.minute,
                    Field::Minute,
                    SHORT_FIELD_WIDTH,
                ),
                4 => row_input(
                    "Cron",
                    "0 9 * * 1-5",
                    &self.cron,
                    Field::Cron,
                    ROW_FIELD_WIDTH,
                ),
                _ => row_input("Time", "9:30", &self.time, Field::Time, SHORT_FIELD_WIDTH),
            });
            schedule = schedule.push(self.timezone_picker()).push(self.next_run());
        }
        if self.is_shell_command() {
            schedule = schedule.push_maybe(written_out(crate::hidden_text::reveal_command(
                &self.trigger_command,
            )));
        }
        if !self.extra_triggers.is_empty() {
            schedule = if self.answers_prompts() || self.stewards() {
                schedule.push(crate::design::caption(
                    "This trigger can't be combined with others. Saving removes them.",
                ))
            } else {
                schedule.extend(
                    self.extra_triggers
                        .iter()
                        .map(|when| whole(format!("Also: {}", trigger_in_full(when, calendar)))),
                )
            };
        }
        let mut fields = widget::column::with_capacity(12)
            .spacing(space::M)
            .width(Length::Fill);
        // A saved automation is often edited to rename it; a new one is
        // named from its instructions.
        if self.base.is_some() {
            fields = fields.push(self.name_field());
        }
        fields = fields.extend([
            widget::column::with_children(vec![
                crate::design::heading("What the agent should do").into(),
                self.instructions(commands),
            ])
            .spacing(space::S)
            .into(),
            schedule.into(),
            crate::design::horizontal_rule(),
            self.place_fields(),
        ]);
        fields = fields.push(self.permissions()).push(
            crate::ui_controls::button::disclosure(
                "Show more settings",
                "Hide more settings",
                self.advanced,
            )
            .on_press(Action::ToggleAdvanced),
        );
        if self.advanced {
            fields = fields
                .push(self.agent_settings(models, turned_off))
                .push(crate::design::horizontal_rule())
                .push(self.run_settings());
        } else {
            fields = fields.push(crate::design::caption(self.hidden_settings()));
        }
        widget::container(fields)
            .max_width(FORM_WIDTH)
            .width(Length::Fill)
            .into()
    }
}

impl Draft {
    /// What its agent is told: written here, or a saved command's own
    /// instructions.
    fn instructions<'a>(&'a self, commands: &'a [commands::Summary]) -> Element<'a, Action> {
        let chosen = self.runs_command();
        let mut part = widget::column::with_capacity(3)
            .spacing(space::S)
            .width(Length::Fill)
            .push_maybe(self.command_picker(commands));
        let Some(id) = chosen else {
            return part
                .push(
                    crate::ui_controls::field::editor("What the agent should do", &self.prompt)
                        .id(draft_editor_focus_id())
                        .on_action(Action::Prompt)
                        .on_cursor(Action::PromptCursor)
                        .height(120),
                )
                .push_maybe(written_out(crate::hidden_text::reveal(&self.prompt.text())))
                .into();
        };
        let listed = commands.iter().find(|command| command.id == id);
        if let Some(label) = listed.and_then(|command| command.input_label.as_deref()) {
            part = part.push(form_row(
                label,
                widget::container(
                    crate::ui_controls::field::text("", self.command_answer(label))
                        .name(label)
                        .on_input(Action::CommandInput),
                )
                .width(ROW_FIELD_WIDTH),
            ));
        }
        part = match self.command_text(commands) {
            Some(Ok(command)) => {
                let text = self.filled_in(&command.definition);
                let revealed = crate::hidden_text::reveal(&text);
                let hides = revealed.is_some();
                part.push(
                    widget::container(
                        widget::scrollable(whole(revealed.unwrap_or(text))).width(Length::Fill),
                    )
                    .max_height(COMMAND_TEXT_HEIGHT),
                )
                .push_maybe(hides.then(|| crate::design::caption(crate::hidden_text::NOTE)))
            }
            Some(Err(why)) => part.push(crate::design::failure(why)).push_maybe(
                self.command_read
                    .is_some()
                    .then(|| button("Try again", Action::ReadCommand, true)),
            ),
            None => part.push(crate::design::caption("Reading what it says…")),
        };
        part.push(crate::design::caption(
            "Later changes to the command count here too. Its agent, account and permissions don't: those are set here.",
        ))
        .into()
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

    /// What is chosen under "Show more settings", while that is closed.
    fn hidden_settings(&self) -> String {
        let mut said = vec![
            AUTOMATION_PROVIDERS[self.provider].label().to_owned(),
            match self.account {
                DraftAccount::Auto => "any account".to_owned(),
                DraftAccount::Listed(index) => self.accounts[index].label.clone(),
                DraftAccount::Gone => "an account no longer listed".to_owned(),
            },
        ];
        said.extend(optional(&self.launch.model));
        said.extend(self.launch.effort.clone());
        if self.reuses() {
            said.push("continues in the same agent".into());
        }
        if self.precheck && self.takes_precheck() {
            said.push("runs a command first".into());
        }
        said.join(" · ")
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
        Some(form_row(
            "Instructions",
            crate::ui_controls::field::select(names, selected, move |index| {
                Action::Command(ids.get(index).copied().flatten())
            })
            .name("Instructions"),
        ))
    }
}

use crate::launch_form::{ROW_FIELD_WIDTH, row as form_row};

/// The tallest a saved command's text shows before it scrolls.
const COMMAND_TEXT_HEIGHT: f32 = 200.0;

/// Text to be read in full: it breaks anywhere rather than run past the edge.
fn whole<'a>(text: String) -> Element<'a, Action> {
    crate::design::body(text)
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// What a field holds with its hidden characters written out, where it has
/// any: the field itself can't show them.
fn written_out<'a>(revealed: Option<String>) -> Option<Element<'a, Action>> {
    revealed.map(|text| {
        widget::column::with_children(vec![
            crate::design::caption(crate::hidden_text::NOTE).into(),
            whole(text),
        ])
        .spacing(space::XS)
        .into()
    })
}

/// The widest the form is, so that a choice stays near its name.
const FORM_WIDTH: f32 = 600.0;

/// A short value typed at the end of its row.
fn row_input<'a>(
    label: &'static str,
    example: &'static str,
    value: &'a str,
    field: Field,
    width: f32,
) -> Element<'a, Action> {
    form_row(
        label,
        widget::container(
            crate::ui_controls::field::text(example, value)
                .name(label)
                .on_input(move |value| Action::Field(field, value)),
        )
        .width(width),
    )
}

/// Room for a time.
const SHORT_FIELD_WIDTH: f32 = 128.0;

const CHANGED_ELSEWHERE: &str = "This automation was changed elsewhere since you opened it. Save again to replace those changes with yours, or leave without saving to see them.";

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
            crate::design::caption("In the instructions, these stand for the item a run works on:")
                .into(),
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
    /// checkouts.
    fn place_fields(&self) -> Element<'_, Action> {
        let label = if self.watches() {
            "Projects"
        } else {
            "Project"
        };
        let place = self.place();
        let (names, places): (Vec<_>, Vec<_>) = self.places().into_iter().unzip();
        let chosen = places.iter().position(|offered| Some(*offered) == place);
        let mut column = widget::column::with_children(vec![form_row(
            label,
            crate::ui_controls::field::select(names, chosen, move |choice| {
                Action::Place(places[choice])
            })
            .name(label),
        )])
        .spacing(space::S)
        .width(Length::Fill);
        let checkouts = self.project_targets();
        // Which checkout is nothing to choose for an agent that only reads,
        // unless the one it has is gone.
        if matches!(place, Some(Place::Project(_)))
            && checkouts.len() > 1
            && (!self.answers_prompts()
                || self.gone_checkout.is_some() && self.gone_checkout == self.target)
        {
            let labels = checkouts
                .iter()
                .map(|index| self.targets[*index].label.clone())
                .collect::<Vec<_>>();
            let chosen = checkouts
                .iter()
                .position(|index| Some(*index) == self.target);
            column = column.push(form_row(
                "Worktree",
                crate::ui_controls::field::select(labels, chosen, move |choice| {
                    Action::Target(checkouts[choice])
                })
                .name("Worktree"),
            ));
        }
        column
            .push_maybe(self.place_effect().map(crate::design::caption))
            .into()
    }

    /// What the choice of place doesn't say of it.
    fn place_effect(&self) -> Option<&'static str> {
        let place = self.place()?;
        Some(if self.answers_prompts() {
            "Leaves anything it's unsure of to you. You can always answer first."
        } else {
            match (place, self.stewards()) {
                (Place::OwnFolder | Place::KeptCheckout, true) => {
                    "An item without a worktree is worked on in its project's main checkout, uncommitted changes included."
                }
                (Place::Project(_), true) => {
                    "An item without a worktree is worked on in this checkout, uncommitted changes included."
                }
                (Place::OwnFolder, false) => "Runs share a folder of their own.",
                (_, false) => "Runs work in this checkout itself, uncommitted changes included.",
            }
        })
    }

    /// What its agent may do, and what becomes of a run that has to ask.
    fn permissions(&self) -> Element<'_, Action> {
        let provider = provider(self.provider);
        if self.answers_prompts() {
            // Its agent reads conversation anyone could have put words in, so
            // it never writes or stops to ask.
            let effect = if crate::automations::prompts::read_only_mode(provider).is_some() {
                "Its agent can read files but change nothing.".to_owned()
            } else {
                format!(
                    "{} can't answer permission requests, because it has no read-only mode.",
                    provider.label()
                )
            };
            return crate::design::caption(effect).into();
        }
        let choices = self.permission_choices();
        let mut column = widget::column::with_children(Vec::new())
            .spacing(space::S)
            .width(Length::Fill);
        // An agent without permissions to choose has only its default.
        if choices.len() > 1 {
            column = column.push(form_row(
                "Permissions",
                crate::ui_controls::field::select(
                    choices
                        .iter()
                        .map(|mode| {
                            permission_label(provider, optional(mode).as_deref()).to_owned()
                        })
                        .collect::<Vec<_>>(),
                    choices.iter().position(|mode| *mode == self.permission),
                    Action::Permission,
                )
                .name("Permissions"),
            ));
        }
        column
            .push(crate::design::caption(permission_effect(
                provider,
                optional(&self.permission).as_deref(),
                while_asking(self.stewards(), self.runs_on_merges()),
            )))
            .into()
    }

    /// Which agent runs it, and as whom.
    fn agent_settings<'a>(
        &'a self,
        models: &'a Models,
        turned_off: &BTreeSet<Provider>,
    ) -> Element<'a, Action> {
        let offered = self.offered_providers(turned_off);
        let accounts = self.account_choices();
        let account = match self.account {
            DraftAccount::Auto => None,
            DraftAccount::Listed(_) if self.may_leave_account() => Some(
                "Runs may move to another account when this one is out of usage. Choose it again to keep them on it.",
            ),
            DraftAccount::Listed(_) => {
                Some("Runs wait while this account is out of usage or signed out.")
            }
            DraftAccount::Gone => {
                Some("The account it was saved with is no longer listed. Choose another.")
            }
        };
        widget::column::with_children(vec![
            form_row(
                "Agent",
                crate::ui_controls::field::select(
                    offered
                        .iter()
                        .map(|index| AUTOMATION_PROVIDERS[*index].label())
                        .collect::<Vec<_>>(),
                    offered.iter().position(|index| *index == self.provider),
                    move |choice| Action::Provider(offered[choice]),
                )
                .name("Agent"),
            ),
            form_row(
                "Account",
                crate::ui_controls::field::select(
                    accounts
                        .iter()
                        .map(|account| match account {
                            DraftAccount::Listed(index) => self.accounts[*index].label.clone(),
                            DraftAccount::Auto | DraftAccount::Gone => AUTO.to_owned(),
                        })
                        .collect::<Vec<_>>(),
                    accounts.iter().position(|account| *account == self.account),
                    Action::Account,
                )
                .name("Account"),
            ),
        ])
        .push_maybe(account.map(crate::design::caption))
        .push(self.model_picker(models))
        .push_maybe(self.effort_picker(models))
        .spacing(space::S)
        .into()
    }

    fn name_field(&self) -> Element<'_, Action> {
        input("Name", self.suggested_name(), &self.name, Field::Name)
    }

    /// How its runs are started, and a new automation's name.
    fn run_settings(&self) -> Element<'_, Action> {
        let mut runs = widget::column::with_children(Vec::new()).spacing(space::S);
        if self.base.is_none() {
            runs = runs.push(self.name_field());
        }
        if !self.stewards() {
            runs = runs.push(
                crate::ui_controls::field::checkbox(self.reuse)
                    .label(match self.surface {
                        Surface::Chat => "Continue in the same chat",
                        Surface::Terminal => "Continue in the same terminal",
                    })
                    .on_toggle(Action::Reuse),
            );
        }
        if self.reuses() {
            let times = self.reuse_times();
            let chosen = times.iter().position(|time| *time == self.reuse_minutes);
            runs = runs.push(form_row(
                "Start over when idle for",
                crate::ui_controls::field::select(
                    times.into_iter().map(reuse_time_label).collect::<Vec<_>>(),
                    chosen,
                    Action::ReuseTime,
                )
                .name("Start over when idle for"),
            ));
        }
        runs = runs.push(
            crate::ui_controls::field::checkbox(self.pinned)
                .label("Pin in sidebar")
                .on_toggle(Action::Pinned),
        );
        if self.takes_precheck() {
            runs = runs.push(
                crate::ui_controls::field::checkbox(self.precheck)
                    .label("Run a command first")
                    .on_toggle(Action::Precheck),
            );
            if self.precheck {
                runs = runs
                    .push(crate::design::caption(
                        "If it fails, the agent isn't started. It runs as you, outside the agent's permissions.",
                    ))
                    .push(
                        crate::ui_controls::field::editor("Command to run first", &self.shell)
                            .on_action(Action::Shell)
                            .on_cursor(Action::ShellCursor)
                            .height(120),
                    )
                    .push_maybe(written_out(crate::hidden_text::reveal_command(
                        &self.shell.text(),
                    )))
                    .push(input(
                        "Stop the command after this many seconds",
                        "30",
                        &self.timeout,
                        Field::Timeout,
                    ));
            }
        }
        runs.into()
    }

    /// The timezone is typed to search the system's zones; a match fills it.
    pub(super) fn timezone_picker(&self) -> Element<'_, Action> {
        let mut column = widget::column::with_children(vec![form_row(
            "Timezone",
            widget::container(
                crate::ui_controls::field::search(
                    "Search timezones, e.g. Vancouver",
                    &self.timezone,
                )
                .on_input(|value| Action::Field(Field::Timezone, value)),
            )
            .width(ROW_FIELD_WIDTH),
        )])
        .spacing(space::XS);
        if let Some(matches) = &self.timezone_matches {
            if matches.is_empty() && !self.timezone.trim().is_empty() {
                column = column.push(crate::design::caption("No timezone matches this search."));
            }
            for name in matches.iter().copied() {
                column = column.push(
                    widget::button::custom(crate::design::body(name))
                        .class(crate::ui_controls::control_style(false, None))
                        .width(Length::Fill)
                        .on_press(Action::Field(Field::Timezone, name.to_owned())),
                );
            }
        }
        column.into()
    }

    /// When the schedule as entered runs next, or why it cannot run.
    pub(super) fn next_run(&self) -> Element<'_, Action> {
        let calendar = Calendar::now();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        let text = self
            .schedule()
            .and_then(|schedule| {
                let compiled = crate::automations::schedule::Compiled::new(&schedule)?;
                let next = compiled.next_after(now)?;
                Ok(next_moment(&calendar, &next, Some(compiled.timezone())))
            })
            .map_or_else(|error| error, |next| format!("Next run: {next}"));
        crate::design::caption(text).into()
    }

    pub(super) fn model_picker<'a>(&'a self, models: &'a Models) -> Element<'a, Action> {
        self.launch
            .model_picker(self.models(models), Action::Model, |value| {
                Action::Field(Field::Model, value)
            })
    }

    pub(super) fn effort_picker<'a>(&'a self, models: &'a Models) -> Option<Element<'a, Action>> {
        self.launch
            .effort_picker(self.models(models), Action::Effort)
    }
}
