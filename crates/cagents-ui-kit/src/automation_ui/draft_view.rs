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
            schedule = schedule
                .push(form_row(
                    "Which merges",
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which merges"),
                ))
                .push(crate::design::caption(
                    "Runs once for each merged pull request that came from a worktree, unless its branch has moved since. The agent is told which pull request and worktree. With no window open, a run can start up to ten minutes after the merge.",
                ));
        } else if self.stewards() {
            schedule = schedule
                .push(form_row(
                    "Which items",
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which items"),
                ))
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
        } else if self.answers_prompts() {
            schedule = schedule
                .push(form_row(
                    "Which requests",
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which requests"),
                ))
                .push(crate::design::caption(
                    "Each run is given the permission requests that are waiting. It answers each as you would, or leaves it for you, and you can always answer first. An automation for one project goes before one for every project.",
                ));
        } else if self.is_external() {
            schedule = schedule
                .push(row_input(
                    "Trigger label",
                    "e.g. wacli-ai, cron-bridge, script",
                    &self.trigger_label,
                    Field::TriggerLabel,
                    ROW_FIELD_WIDTH,
                ))
                .push(crate::design::caption(
                    "Starts whenever an external tool runs `cagents bot trigger <id>` (with optional `--input` or `--stdin`).",
                ));
        } else if self.is_shell_command() {
            schedule = schedule
                .push(row_input(
                    "Trigger command",
                    "e.g. wacli-ai poll --unread",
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
                    "Runs the command on this interval. Exit 0 wakes the bot and passes stdout as trigger context; non-zero stays idle.",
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
        let place = self.place();
        let mut fields = widget::column::with_capacity(12)
            .spacing(space::M)
            .width(Length::Fill);
        if let Some(reference) = &self.builtin {
            fields = fields.push(crate::design::caption(format!(
                "Built-in: {}. Your edits are kept when cagents updates its default.",
                builtin::name(&reference.key).unwrap_or(&reference.key)
            )));
        }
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
            place,
            self.permissions(),
            crate::ui_controls::button::disclosure(
                "Show more settings",
                "Hide more settings",
                self.advanced,
            )
            .on_press(Action::ToggleAdvanced)
            .into(),
        ]);
        if self.advanced {
            fields = fields
                .push(self.agent_settings(models, turned_off))
                .push(crate::design::horizontal_rule())
                .push(self.run_settings());
        }
        let saving = if self.base.is_some() {
            "Changing its instructions, what starts it or how it runs pauses it until you enable it again."
        } else {
            "It's saved paused. Enable it to start its runs."
        };
        let overlap = if self.answers_prompts() {
            "Requests made during a run wait for the next."
        } else if self.runs_on_merges() {
            "A merge during a run waits for it to finish."
        } else if self.stewards() {
            "Items wait in the queue until it has room for them."
        } else if self.is_external() {
            "External triggers run while enabled; a trigger while busy waits or is reported."
        } else if self.is_shell_command() {
            "The trigger command pauses while a run is already active."
        } else {
            "A run is skipped if the one before is still going, or if it's missed by more than 15 minutes."
        };
        fields = fields.push(crate::design::caption(format!("{saving} {overlap}")));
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
        part.push(crate::design::caption(
            "Each run follows the command's instructions as they are when it starts. Its agent, account and permissions are the ones chosen here, not the command's.",
        ))
        .into()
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
            "So far it names no item, so for one without a worktree, the agent can’t tell which is meant.",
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
            crate::design::caption(
                "Each run works on one item you marked, in its worktree if it has one. Your instructions are sent as written, with these filled in for the item. The names of its folder and branch follow them, marked as data:",
            )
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

    /// The project it runs in (or a project-agnostic bot workspace), then which
    /// of the project's checkouts.
    fn place(&self) -> Element<'_, Action> {
        let mut column = widget::column::with_children(vec![
            crate::ui_controls::field::checkbox(self.project_agnostic)
                .label("Project-agnostic bot (runs without an open project)")
                .on_toggle(Action::ProjectAgnostic)
                .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if self.project_agnostic {
            column = column.push(crate::design::caption(
                "Runs in its own persistent bot workspace and keeps running even when no project folders are open.",
            ));
            return column.into();
        }
        let projects = self.projects();
        let checkouts = self.project_targets();
        let names = projects
            .iter()
            .map(|index| {
                let name = &self.targets[*index].project;
                let same = projects
                    .iter()
                    .filter(|other| self.targets[**other].project == *name)
                    .count();
                if same > 1 {
                    format!(
                        "{name} ({})",
                        crate::ui_controls::display_path(crate::workspace_model::primary_checkout(
                            &self.targets[*index].target.repository
                        ))
                    )
                } else {
                    name.clone()
                }
            })
            .collect::<Vec<_>>();
        let chosen = projects
            .iter()
            .position(|index| checkouts.first() == Some(index));
        column = column.push(form_row(
            "Project",
            crate::ui_controls::field::select(names, chosen, move |choice| {
                Action::Project(projects[choice])
            })
            .name("Project"),
        ));
        if checkouts.len() > 1 {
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
        // Runs from the steward queue have their item's worktree where there
        // is one, and those that answer requests only read.
        if !self.stewards() && !self.answers_prompts() {
            column = column.push(crate::design::caption(
                "Runs work directly in the project or worktree chosen here, as it is when they start, including any uncommitted changes.",
            ));
        }
        column.into()
    }

    /// What its agent may do, and what becomes of a run that has to ask.
    fn permissions(&self) -> Element<'_, Action> {
        let provider = provider(self.provider);
        if self.answers_prompts() {
            // Its agent reads conversation anyone could have put words in, so
            // it never writes or stops to ask.
            return crate::design::caption(
                match crate::automations::prompts::read_only_mode(provider) {
                    Some(_) => "It reads what other agents wrote, so it runs read-only: it can't change files or ask for more.".to_owned(),
                    None => format!(
                        "{} can't answer permission requests, because it has no mode that only reads.",
                        provider.label()
                    ),
                },
            )
            .into();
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
        widget::column::with_children(vec![
            form_row("Agent", crate::ui_controls::field::select(
                offered
                    .iter()
                    .map(|index| AUTOMATION_PROVIDERS[*index].label())
                    .collect::<Vec<_>>(),
                offered.iter().position(|index| *index == self.provider),
                move |choice| Action::Provider(offered[choice]),
            )
            .name("Agent")),
            form_row("Account", crate::ui_controls::field::select(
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
            .name("Account")),
            crate::design::caption(match self.account {
                DraftAccount::Auto => {
                    "cagents picks each run's account by the usage each has left. Your default account, if you set one, comes first while it has usage. New chats always use an account set for the project; a chat that continues keeps its own."
                }
                DraftAccount::Listed(_) if self.may_leave_account() => {
                    "Runs may move to another account when this one is out of usage. Choose it again to keep them on it."
                }
                DraftAccount::Listed(_) => {
                    "Every run stays on this account, and waits while it is out or signed out."
                }
                DraftAccount::Gone => "The account it was saved with is no longer listed.",
            })
            .into(),
            self.model_picker(models),
            self.effort_picker(models),
        ])
        .spacing(space::S)
        .into()
    }

    fn name_field(&self) -> Element<'_, Action> {
        let suggested = self.suggested_name();
        let unnamed = self.name.trim().is_empty() && !suggested.is_empty();
        let mut name =
            widget::column::with_children(vec![input("Name", suggested, &self.name, Field::Name)])
                .spacing(space::S);
        if unnamed {
            name = name.push(crate::design::caption("Leave empty to use this name."));
        }
        name.into()
    }

    /// How its runs are started and shown, and a new automation's name.
    fn run_settings(&self) -> Element<'_, Action> {
        let mut runs = widget::column::with_children(Vec::new()).spacing(space::S);
        if self.base.is_none() {
            runs = runs.push(self.name_field());
        }
        let (same, otherwise) = match self.surface {
            Surface::Chat => (
                "Continue in the same chat",
                "Otherwise each run starts a new chat. If you take over the chat, the next run starts a new one too.",
            ),
            Surface::Terminal => (
                "Continue in the same terminal",
                "Otherwise each run starts a new terminal. Runs don't continue in an agent you have taken over.",
            ),
        };
        if !self.stewards() {
            runs = runs
                .push(
                    crate::ui_controls::field::checkbox(self.reuse)
                        .label(same)
                        .on_toggle(Action::Reuse),
                )
                .push(crate::design::caption(otherwise));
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
        runs = runs
            .push(
                crate::ui_controls::field::checkbox(self.pinned)
                    .label("Pin in sidebar")
                    .on_toggle(Action::Pinned),
            )
            .push(
                crate::ui_controls::field::checkbox(self.visibility == Visibility::Headfull)
                    .label("Show each run in the window")
                    .on_toggle(Action::ShowAgent),
            )
            .push(crate::design::caption(
                "When off, a run appears only if it stops to ask you something. Find the others in Run history.",
            ));
        if self.takes_precheck() {
            runs = runs
                .push(
                    crate::ui_controls::field::checkbox(self.precheck)
                        .label("Run a command first")
                        .on_toggle(Action::Precheck),
                )
                .push(crate::design::caption(
                    "If the command fails, the agent isn't started. It runs in the project or worktree.",
                ));
            if self.precheck {
                runs = runs
                    .push(
                        crate::ui_controls::field::editor("Command to run first", &self.shell)
                            .on_action(Action::Shell)
                            .on_cursor(Action::ShellCursor)
                            .height(120),
                    )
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
            if matches.is_empty() {
                column = column.push(crate::design::caption(if self.timezone.trim().is_empty() {
                    "Type a city or region to find its timezone."
                } else {
                    "No timezone matches this search."
                }));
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

    pub(super) fn effort_picker<'a>(&'a self, models: &'a Models) -> Element<'a, Action> {
        self.launch
            .effort_picker(self.models(models), Action::Effort)
    }
}
