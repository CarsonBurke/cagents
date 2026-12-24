//! Automation draft dialog layout, form sections, and decision rows.

use super::*;

/// One decision: what it did to what the prompt asked, then the session and
/// its reason, opening the session it answered.
pub(super) fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    calendar: &Calendar,
) -> Element<'a, Action> {
    let mut caption = session.unwrap_or_else(|| "A chat not open here".into());
    let reason = (!decision.reason.is_empty() && decision.outcome != Outcome::Superseded)
        .then(|| decision.reason.clone());
    if let Some(reason) = &reason {
        caption.push_str(" — ");
        caption.push_str(reason);
    }
    let at = crate::ui_controls::recorded_ms(decision.at_ms);
    let mut row = crate::ui_controls::list_row(
        None,
        format!("{} · {}", decision.outcome.label(), decision.asked()),
    )
    .caption(caption);
    if let Some(at) = at {
        row = row.trailing(
            crate::design::caption(calendar.compact(at).text)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
        );
    }
    let row = row.on_press(Action::OpenPromptSession(decision.session));
    // The caption is cut to one line; the whole reason is a hover away,
    // with the full time of the decision.
    match (reason, at.map(|at| calendar.full(at))) {
        (Some(reason), Some(full)) => {
            crate::interaction::tooltip(row, crate::interaction::RichTip::new(reason).note(full))
        }
        (Some(tip), None) | (None, Some(tip)) => crate::interaction::tooltip(row, tip),
        (None, None) => row.into(),
    }
}

impl Draft {
    pub(super) fn view<'a>(
        &'a self,
        busy: bool,
        models: &'a Models,
        turned_off: &BTreeSet<Provider>,
        steward_queue: bool,
        error: Option<&'a str>,
        width: f32,
    ) -> Element<'a, Action> {
        let what = crate::ui_controls::field::editor("What the agent should do", &self.prompt)
            .id(draft_editor_focus_id())
            .on_action(Action::Prompt)
            .on_cursor(Action::PromptCursor)
            .height(120)
            .into();
        // One saved on it still shows what starts it without the queue.
        let triggers = if steward_queue || self.stewards() {
            TRIGGERS.len()
        } else {
            STEWARD_QUEUE
        };
        let mut schedule = widget::column::with_children(vec![
            crate::design::caption("Starts").into(),
            crate::ui_controls::field::select(
                TRIGGERS[..triggers].to_vec(),
                Some(self.trigger),
                Action::Trigger,
            )
            .name("Starts")
            .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if self.runs_on_merges() {
            schedule = schedule
                .push(crate::design::caption("Which merges"))
                .push(
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which merges"),
                )
                .push(crate::design::caption(
                    "Runs once for each merged pull request that came from a worktree, unless its branch has moved since. The agent is told which pull request and worktree. With no window open, a run can start up to ten minutes after the merge.",
                ));
        } else if self.stewards() {
            schedule = schedule
                .push(crate::design::caption("Which items"))
                .push(
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which items"),
                )
                .push(crate::design::caption("At once"))
                .push(
                    crate::ui_controls::field::select(
                        (1..=MAX_AT_ONCE)
                            .map(|count| count.to_string())
                            .collect::<Vec<_>>(),
                        (1..=MAX_AT_ONCE).position(|count| count == self.at_once),
                        Action::AtOnce,
                    )
                    .name("At once"),
                )
                .push(self.placeholders());
        } else if self.answers_prompts() {
            schedule = schedule
                .push(crate::design::caption("Which requests"))
                .push(
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which requests"),
                )
                .push(crate::design::caption(
                    "Each run is given the permission requests that are waiting. It answers each as you would, or leaves it for you, and you can always answer first. An automation for one project goes before one for every project.",
                ));
        } else {
            schedule = schedule.push(crate::design::caption("Repeats")).push(
                crate::ui_controls::field::select(
                    SCHEDULES.to_vec(),
                    Some(self.schedule),
                    Action::Schedule,
                )
                .name("Repeats"),
            );
            if self.schedule == 3 {
                schedule = schedule.push(crate::design::caption("Day")).push(
                    crate::ui_controls::field::select(
                        WEEKDAYS.to_vec(),
                        Some(self.weekday),
                        Action::Weekday,
                    )
                    .name("Day"),
                );
            }
            schedule = schedule.push(match self.schedule {
                0 => input("Minutes past the hour", "0", &self.minute, Field::Minute),
                4 => input("Cron", "0 9 * * 1-5", &self.cron, Field::Cron),
                _ => input("Time", "9:30", &self.time, Field::Time),
            });
            schedule = schedule.push(self.timezone_picker()).push(self.next_run());
        }
        let place = self.place();
        let mut heading = vec![
            crate::design::heading(if self.base.is_some() {
                "Edit automation"
            } else {
                "New automation"
            })
            .into(),
        ];
        if let Some(reference) = &self.builtin {
            heading.push(
                crate::design::caption(format!(
                    "Built-in: {}. Your edits are kept when cagents updates its default.",
                    builtin::name(&reference.key).unwrap_or(&reference.key)
                ))
                .class(cosmic::theme::Text::Custom(crate::design::muted_text))
                .into(),
            );
        }
        let mut fields = widget::column::with_children(vec![
            widget::column::with_children(heading)
                .spacing(space::XXS)
                .into(),
        ])
        .spacing(space::L)
        .width(Length::Fill);
        // A saved automation is often edited to rename it; a new one is
        // named from its instructions.
        if self.base.is_some() {
            fields = fields.push(self.name_field());
        }
        let when = form_section("When", "", schedule.into());
        let permissions = form_section("Permissions", "", self.permissions());
        let place = form_section("Where", "", place);
        let place = widget::column::with_children(vec![place, permissions]).spacing(space::L);
        // Side by side, all of it fits a pane without scrolling to save.
        let when_and_where: Element<'a, Action> = if width >= 820.0 {
            widget::row::with_children(vec![
                widget::container(when).width(Length::FillPortion(3)).into(),
                widget::container(place)
                    .width(Length::FillPortion(2))
                    .into(),
            ])
            .spacing(space::L)
            .into()
        } else {
            widget::column::with_children(vec![when, place.into()])
                .spacing(space::L)
                .into()
        };
        fields = fields.extend([
            form_section("What the agent should do", "", what),
            when_and_where,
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
                .push(form_section(
                    "Agent",
                    "",
                    self.agent_settings(models, turned_off),
                ))
                .push(form_section("Runs", "", self.run_settings()));
        }
        let saving = if self.base.is_some() {
            "Changing what starts it or how it runs pauses it until you enable it again."
        } else {
            "It's saved paused. Enable it to start its runs."
        };
        let overlap = if self.answers_prompts() {
            "Requests made during a run wait for the next."
        } else if self.runs_on_merges() {
            "A merge during a run waits for it to finish."
        } else if self.stewards() {
            "Items wait in the queue until it has room for them."
        } else {
            "A run is skipped if the one before is still going, or if it's missed by more than 15 minutes."
        };
        fields = fields.push(crate::design::caption(format!("{saving} {overlap}")));
        if self.replaces {
            fields = fields.push(crate::design::failure(CHANGED_ELSEWHERE));
        }
        if let Some(error) = error {
            fields = fields.push(crate::design::failure(error));
        }
        let fields = fields.push(
            widget::row::with_children(vec![
                button("Cancel", Action::CancelEdit, !busy),
                crate::ui_controls::button::primary("Save automation")
                    .on_press_maybe((!busy).then_some(Action::Save))
                    .into(),
            ])
            .spacing(space::S)
            .wrap(),
        );
        widget::container(fields)
            .max_width(1040)
            .width(Length::Fill)
            .into()
    }
}

use crate::launch_form::section as form_section;

const CHANGED_ELSEWHERE: &str = "This automation was changed elsewhere since you opened it. Save again to replace those changes with yours, or cancel to see them.";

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
                "Each run works on one item you marked, in its worktree if it has one. Your instructions are sent as written, with these filled in for the item:",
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

    /// The project it runs in, then which of the project's checkouts.
    fn place(&self) -> Element<'_, Action> {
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
        let mut column = widget::column::with_children(vec![
            crate::design::caption("Project").into(),
            crate::ui_controls::field::select(names, chosen, move |choice| {
                Action::Project(projects[choice])
            })
            .name("Project")
            .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if checkouts.len() > 1 {
            let labels = checkouts
                .iter()
                .map(|index| self.targets[*index].label.clone())
                .collect::<Vec<_>>();
            let chosen = checkouts
                .iter()
                .position(|index| Some(*index) == self.target);
            column = column.push(crate::design::caption("Worktree")).push(
                crate::ui_controls::field::select(labels, chosen, move |choice| {
                    Action::Target(checkouts[choice])
                })
                .name("Worktree"),
            );
        }
        if let Some(target) = self.target.and_then(|index| self.targets.get(index)) {
            column = column.push(
                crate::design::caption(crate::ui_controls::display_path(&target.target.directory))
                    .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
            );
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
                    Some(mode) => format!(
                        "It runs in {}'s {mode} mode. It reads what other agents wrote, so it can't change files or ask for more.",
                        provider.label()
                    ),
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
            column = column.push(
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
            );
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
            crate::design::caption("Agent").into(),
            crate::ui_controls::field::select(
                offered
                    .iter()
                    .map(|index| AUTOMATION_PROVIDERS[*index].label())
                    .collect::<Vec<_>>(),
                offered.iter().position(|index| *index == self.provider),
                move |choice| Action::Provider(offered[choice]),
            )
            .name("Agent")
            .into(),
            crate::design::caption("Account").into(),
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
            .name("Account")
            .into(),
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
            runs = runs
                .push(crate::design::caption("Start over when idle for"))
                .push(
                    crate::ui_controls::field::select(
                        times.into_iter().map(reuse_time_label).collect::<Vec<_>>(),
                        chosen,
                        Action::ReuseTime,
                    )
                    .name("Start over when idle for"),
                );
        }
        runs = runs
            .push(
                crate::ui_controls::field::checkbox(self.visibility == Visibility::Headfull)
                    .label("Show each run in the window")
                    .on_toggle(Action::ShowAgent),
            )
            .push(crate::design::caption(
                "When off, you can still open its runs from Run history.",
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
        let mut column = widget::column::with_children(vec![
            crate::design::body("Timezone").into(),
            crate::ui_controls::field::search("Search timezones, e.g. Vancouver", &self.timezone)
                .on_input(|value| Action::Field(Field::Timezone, value))
                .into(),
        ])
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
