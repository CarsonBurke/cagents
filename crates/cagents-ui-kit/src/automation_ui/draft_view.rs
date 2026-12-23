//! Automation draft dialog layout, form sections, and decision rows.

use super::*;

/// One decision: what it did to what the prompt asked, then the session and
/// its reason, opening the session it answered.
pub(super) fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    calendar: &Calendar,
) -> Element<'a, Action> {
    let mut caption = session.unwrap_or_else(|| "A session not open here".into());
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
        let mut work = widget::column::with_children(vec![
            crate::ui_controls::field::editor("What the agent should do", &self.prompt)
                .id(draft_editor_focus_id())
                .on_action(Action::Prompt)
                .on_cursor(Action::PromptCursor)
                .height(220)
                .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        let suggested = self.suggested_name();
        let unnamed = self.name.trim().is_empty() && !suggested.is_empty();
        work = work.push(input("Name", suggested, &self.name, Field::Name));
        if unnamed {
            work = work.push(crate::design::caption("Leave empty to use this name."));
        }
        let place = widget::column::with_children(vec![
            crate::design::caption("Project or worktree").into(),
            crate::ui_controls::field::select(self.targets.as_slice(), self.target, Action::Target)
                .name("Project or worktree")
                .into(),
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
                provider_accounts
                    .iter()
                    .map(|(_, account)| account.label.clone())
                    .collect::<Vec<_>>(),
                provider_accounts
                    .iter()
                    .position(|(index, _)| Some(*index) == self.account),
                Action::Account,
            )
            .name("Account")
            .into(),
            self.model_picker(models),
            self.effort_picker(models),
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
            crate::ui_controls::field::select(triggers, Some(self.trigger), Action::Trigger)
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
        } else if self.stewards_candidates() {
            schedule = schedule
                .push(crate::design::caption("Which candidates"))
                .push(
                    crate::ui_controls::field::select(
                        SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                        SCOPES.iter().position(|scope| *scope == self.scope),
                        Action::Scope,
                    )
                    .name("Which candidates"),
                )
                .push(crate::design::caption(
                    "Works through queued candidates one at a time, each in a new chat in the candidate's own worktree, even with every window closed.",
                ));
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
        let mut runs = widget::column::with_capacity(6)
            .spacing(space::S)
            .width(Length::Fill)
            .push(crate::design::horizontal_rule());
        // A steward works in each candidate's own worktree, so it always
        // starts anew.
        if !self.stewards_candidates() {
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
            runs = runs
                .push(
                    crate::ui_controls::field::checkbox(self.reuse)
                        .label(same)
                        .on_toggle(Action::Reuse),
                )
                .push(crate::design::caption(otherwise));
            if self.reuse {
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
        let work = form_section("What", "What the agent should do on each run", work.into());
        let schedule = form_section("When", "What starts a run", schedule.into());
        let place = form_section(
            "Where",
            "Its project, agent and account",
            place.push(runs).into(),
        );
        // What and when read first; where has working choices already.
        let layout: Element<'a, Action> = if width >= 820.0 {
            widget::row::with_children(vec![
                widget::column::with_children(vec![work, schedule])
                    .spacing(space::L)
                    .width(Length::FillPortion(3))
                    .into(),
                widget::container(place)
                    .width(Length::FillPortion(2))
                    .into(),
            ])
            .spacing(space::L)
            .into()
        } else {
            widget::column::with_children(vec![work, schedule, place])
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
                "Show more settings",
                "Hide more settings",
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
                "Permissions",
                "Fixed for an automation that answers permission requests",
                crate::design::caption(
                    match crate::automations::prompts::read_only_mode(provider(self.provider)) {
                        Some(mode) => format!(
                            "It runs in {}'s {mode} mode. It reads what other agents wrote, so it can't change files or ask for more.",
                            provider(self.provider).label()
                        ),
                        None => format!(
                            "{} can't answer permission requests, because it has no mode that only reads.",
                            provider(self.provider).label()
                        ),
                    },
                )
                .into(),
            ));
        } else if self.advanced {
            let mut advanced = widget::column::with_children(vec![
                input(
                    "Permissions",
                    "The agent's default",
                    &self.permission,
                    Field::Permission,
                ),
                crate::design::caption(format!(
                    "The name of one of {}'s permission modes.",
                    provider(self.provider).label()
                ))
                .into(),
            ])
            .spacing(space::S);
            // Git checks a steward's candidates itself.
            if !self.stewards_candidates() {
                advanced = advanced
                    .push(crate::design::horizontal_rule())
                    .push(
                        crate::ui_controls::field::checkbox(self.precheck)
                            .label("Run a command first")
                            .on_toggle(Action::Precheck),
                    )
                    .push(crate::design::caption(
                        "If the command fails, the agent isn't started. It runs in the project or worktree.",
                    ));
                if self.precheck {
                    advanced = advanced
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
            fields = fields.push(form_section(
                "More",
                "Leave these alone unless you need them",
                advanced.into(),
            ));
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
        } else if self.stewards_candidates() {
            "Candidates wait their turn, in order."
        } else {
            "A run is skipped if the one before is still going, or if it's missed by more than 15 minutes."
        };
        fields = fields.push(crate::design::caption(format!("{saving} {overlap}")));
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
