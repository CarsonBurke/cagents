//! Automation draft dialog layout, form sections, and decision rows.

use super::*;

/// One decision: what it did to what the prompt asked, then the session and
/// its reason, opening the session it answered.
pub(super) fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    calendar: &Calendar,
) -> Element<'a, Action> {
    let mut caption = match &decision.device {
        Some(device) => format!("A session on {device}"),
        None => session.unwrap_or_else(|| "A session not open here".into()),
    };
    let reason = (!decision.reason.is_empty() && decision.outcome != Outcome::Superseded)
        .then(|| decision.reason.clone());
    if let Some(reason) = &reason {
        caption.push_str(" — ");
        caption.push_str(reason);
    }
    let at = crate::ui_controls::recorded_ms(decision.at_ms);
    let title = format!("{} · {}", decision.outcome.label(), decision.asked());
    let mut row = crate::ui_controls::list_row(None, title.clone()).caption(caption);
    if let Some(at) = at {
        row = row.trailing(
            crate::design::caption(calendar.compact(at).text)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
        );
    }
    let row = if decision.device.is_none() {
        row.on_press(Action::OpenPromptSession(decision.session))
    } else {
        // A session on a device can't be opened from here. The row is a
        // record then, not a control turned off, so its text isn't dimmed.
        row.label(
            crate::ui_controls::fade_text(title)
                .class(cosmic::theme::Text::Custom(|theme| {
                    cosmic::iced::widget::text::Style {
                        color: Some(theme.current_container().on.into()),
                        ..Default::default()
                    }
                }))
                .width(Length::Fill),
        )
    };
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
        error: Option<&'a str>,
        width: f32,
    ) -> Element<'a, Action> {
        let offered = self.offered_providers(turned_off);
        let provider_accounts = self
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, account)| account.provider == provider(self.provider))
            .collect::<Vec<_>>();
        let work = widget::column::with_children(vec![
            input("Name", &self.name, Field::Name),
            crate::design::caption("Project / working directory").into(),
            crate::ui_controls::field::select(
                self.targets
                    .iter()
                    .map(|target| target.label.clone())
                    .collect::<Vec<_>>(),
                self.target,
                Action::Target,
            )
            .into(),
            crate::design::caption("Provider").into(),
            crate::ui_controls::field::select(
                offered
                    .iter()
                    .map(|index| AUTOMATION_PROVIDERS[*index].label())
                    .collect::<Vec<_>>(),
                offered.iter().position(|index| *index == self.provider),
                move |choice| Action::Provider(offered[choice]),
            )
            .into(),
            crate::design::caption("Account").into(),
            crate::ui_controls::field::select(
                provider_accounts
                    .iter()
                    .map(|(_, account)| account.label.clone())
                    .collect::<Vec<_>>(),
                provider_accounts
                    .iter()
                    .position(|(index, _)| Some(*index) == self.account),
                Action::Account,
            )
            .into(),
            self.model_picker(models),
            self.effort_picker(models),
            crate::design::caption("Instructions").into(),
            crate::ui_controls::field::editor("Automation instructions", &self.prompt)
                .on_action(Action::Prompt)
                .on_cursor(Action::PromptCursor)
                .height(220)
                .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        let triggers: Vec<&str> = if self.stewards_candidates() {
            let mut options = TRIGGERS.to_vec();
            options.push("When candidates are queued");
            options
        } else {
            TRIGGERS.to_vec()
        };
        let mut schedule = widget::column::with_children(vec![
            crate::design::caption("Starts").into(),
            crate::ui_controls::field::select(triggers, Some(self.trigger), Action::Trigger).into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if self.runs_on_merges() {
            schedule = schedule
                .push(crate::design::caption("Which merges"))
                .push(crate::ui_controls::field::select(
                    SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                    SCOPES.iter().position(|scope| *scope == self.scope),
                    Action::Scope,
                ))
                .push(crate::design::caption(
                    "Runs once for each pull request that merges while it's on. Only a worktree other than the main checkout counts, and only while its branch hasn't moved since the merge. Each run is told the pull request and worktree after its instructions. With no window open, a run can start up to about ten minutes after the merge.",
                ));
        } else if self.stewards_candidates() {
            schedule = schedule
                .push(crate::design::caption("Stewards candidates from"))
                .push(crate::ui_controls::field::select(
                    SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                    SCOPES.iter().position(|scope| *scope == self.scope),
                    Action::Scope,
                ))
                .push(crate::design::caption(
                    "Runs one queued candidate at a time in each candidate's verified checkout with a fresh session, even with every window closed.",
                ));
        } else if self.answers_prompts() {
            schedule = schedule
                .push(crate::design::caption("Answers prompts from"))
                .push(crate::ui_controls::field::select(
                    SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                    SCOPES.iter().position(|scope| *scope == self.scope),
                    Action::Scope,
                ))
                .push(crate::design::caption(
                    "Each run is shown the prompts waiting, after its instructions, and answers each as you would or leaves it for you. One answering this project's prompts comes before one answering every project's. You can answer any prompt first.",
                ));
        } else {
            schedule = schedule.push(crate::design::caption("Repeat")).push(
                crate::ui_controls::field::select(
                    SCHEDULES.to_vec(),
                    Some(self.schedule),
                    Action::Schedule,
                ),
            );
            if self.schedule == 4 {
                schedule = schedule.push(input("Five-field cron", &self.cron, Field::Cron));
            } else {
                let mut time = Vec::new();
                if self.schedule != 0 {
                    time.push(input("Hour (0–23)", &self.hour, Field::Hour));
                }
                time.push(input("Minute (0–59)", &self.minute, Field::Minute));
                schedule = schedule.push(widget::row::with_children(time).spacing(space::S));
                if self.schedule == 3 {
                    schedule = schedule.push(crate::ui_controls::field::select(
                        WEEKDAYS.to_vec(),
                        Some(self.weekday),
                        Action::Weekday,
                    ));
                }
            }
            schedule = schedule.push(self.timezone_picker()).push(self.next_run());
        }
        if !self.stewards_candidates() {
            schedule = schedule
                .push(crate::design::horizontal_rule())
                .push(
                    crate::ui_controls::field::checkbox(self.reuse)
                        .label("Continue in the same agent")
                        .on_toggle(Action::Reuse),
                )
                .push(crate::design::caption(match self.surface {
                    Surface::Chat => {
                        "Otherwise, each run starts a fresh chat. If you take over a chat, the next run starts a new one."
                    }
                    Surface::Terminal => {
                        "Otherwise, each run starts a fresh session. Taking over the agent pauses reuse."
                    }
                }));
            if self.reuse {
                let times = self.reuse_times();
                let chosen = times.iter().position(|time| *time == self.reuse_minutes);
                schedule = schedule
                    .push(crate::design::caption("Start over when idle for"))
                    .push(crate::ui_controls::field::select(
                        times.into_iter().map(reuse_time_label).collect::<Vec<_>>(),
                        chosen,
                        Action::ReuseTime,
                    ));
            }
        } else {
            schedule = schedule
                .push(crate::design::horizontal_rule())
                .push(crate::design::caption(
                    "Each queued candidate runs in a fresh session inside its own verified checkout.",
                ));
        }
        schedule = schedule
            .push(
                crate::ui_controls::field::checkbox(self.visibility == Visibility::Headfull)
                    .label("Show the agent in the workspace")
                    .on_toggle(Action::ShowAgent),
            )
            .push(crate::design::caption(
                "When off, open saved conversations from run history.",
            ));
        let work = form_section("Work", "What the agent should do", work.into());
        let schedule = form_section("When", "What starts its runs", schedule.into());
        let layout: Element<'a, Action> = if width >= 820.0 {
            widget::row::with_children(vec![
                widget::container(work).width(Length::FillPortion(2)).into(),
                widget::container(schedule)
                    .width(Length::FillPortion(1))
                    .into(),
            ])
            .spacing(space::L)
            .into()
        } else {
            widget::column::with_children(vec![work, schedule])
                .spacing(space::L)
                .into()
        };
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
            layout,
            crate::ui_controls::button::disclosure(
                "Show advanced settings",
                "Hide advanced settings",
                self.advanced,
            )
            .on_press(Action::ToggleAdvanced)
            .into(),
        ])
        .spacing(space::L)
        .width(Length::Fill);
        if self.advanced && self.answers_prompts() {
            // Its agent reads conversation anyone could have put words in, so
            // it never writes or stops to ask, and a precheck would only keep
            // the prompt waiting.
            fields = fields.push(form_section(
                "Execution",
                "Fixed for an automation that answers prompts",
                crate::design::caption(
                    match crate::automations::prompts::read_only_mode(provider(self.provider)) {
                        Some(mode) => format!(
                            "Runs in {}'s {mode} mode, without a precheck: it reads what agents wrote, so it can't change files or stop to ask.",
                            provider(self.provider).label()
                        ),
                        None => format!(
                            "{} can't answer permission prompts: only a provider that can run read-only can.",
                            provider(self.provider).label()
                        ),
                    },
                )
                .into(),
            ));
        } else if self.advanced && self.stewards_candidates() {
            let advanced = widget::column::with_children(vec![
                input("Permission mode", &self.permission, Field::Permission),
                crate::design::caption(
                    "Leave blank to use the provider default. Candidate steward automations run without a shell precheck; Git verification runs directly.",
                )
                .into(),
            ])
            .spacing(space::S);
            fields = fields.push(form_section(
                "Execution",
                "Optional permissions (precheck disabled for stewarding)",
                advanced.into(),
            ));
        } else if self.advanced {
            let mut advanced = widget::column::with_children(vec![
                input("Permission mode", &self.permission, Field::Permission),
                crate::design::caption("Leave blank to use the provider default.").into(),
                crate::ui_controls::field::checkbox(self.precheck)
                    .label("Run a shell precheck")
                    .on_toggle(Action::Precheck)
                    .into(),
            ])
            .spacing(space::S);
            if self.precheck {
                advanced = advanced
                    .push(crate::design::caption(
                        "Runs in the selected directory. A non-zero exit skips the agent.",
                    ))
                    .push(
                        crate::ui_controls::field::editor("Precheck shell command", &self.shell)
                            .on_action(Action::Shell)
                            .on_cursor(Action::ShellCursor)
                            .height(120),
                    )
                    .push(input(
                        "Timeout in seconds (1–300)",
                        &self.timeout,
                        Field::Timeout,
                    ));
            }
            fields = fields.push(form_section(
                "Execution",
                "Optional permissions and precheck",
                advanced.into(),
            ));
        }
        fields = fields.push(crate::design::caption(if self.answers_prompts() {
            "New automations start paused. Changes to what starts it or how it runs pause existing automations. Runs never overlap; prompts that arrive during a run wait for the next."
        } else if self.runs_on_merges() {
            "New automations start paused. Changes to what starts it or how it runs pause existing automations. Runs never overlap; a merge during a run waits for it to finish."
        } else if self.stewards_candidates() {
            "New automations start paused. Changes to what starts it or how it runs pause existing automations. Runs never overlap; queued candidates wait their turn in order."
        } else {
            "New automations start paused. Changes to schedule or execution settings pause existing automations. Runs never overlap; missed runs older than 15 minutes are skipped."
        }));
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

impl Draft {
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
            .model_picker(provider(self.provider), models, Action::Model, |value| {
                Action::Field(Field::Model, value)
            })
    }

    pub(super) fn effort_picker<'a>(&'a self, models: &'a Models) -> Element<'a, Action> {
        self.launch
            .effort_picker(provider(self.provider), models, Action::Effort)
    }
}
