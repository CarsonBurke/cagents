//! One run, read from the top as an account of it: how it ended and when, why
//! it stopped or never started, what it was asked, the work its chat did, and
//! what its agent said.

use super::rows::started_by;
use super::*;
use crate::automations::{FiringState, Trigger};

/// What the run's agent said, as a person reads it: up to 0.2.24 one that
/// answers prompts replied in JSON, of which only its reasons are theirs.
pub(super) fn said(detail: &RunDetail) -> std::borrow::Cow<'_, str> {
    let text = detail.run.as_ref().map_or("", |run| &run.result.text);
    if matches!(
        detail.firing.trigger,
        crate::automations::Trigger::PermissionPrompts { .. }
    ) && let Some(reasons) = crate::automations::prompts::reasons(text)
    {
        return reasons.into();
    }
    text.into()
}

impl State {
    /// `run`'s page, beneath the way back from it.
    pub(super) fn run_page<'a>(
        &'a self,
        run: &'a RunDetail,
        calendar: &Calendar,
        busy: bool,
    ) -> Vec<Element<'a, Action>> {
        let firing = &run.firing;
        let mut page = vec![
            crate::design::title(format!(
                "{} · {}",
                crate::hidden_text::shown_line(&run.definition.name),
                firing_state_label(firing, calendar)
            ))
            .into(),
            crate::design::caption(self.run_facts(run, calendar)).into(),
            run_actions(run, busy),
        ];
        if firing.state.is_active() && run.chat_detached {
            page.push(crate::design::caption("This chat is now managed from its own pane.").into());
        }
        if let Err(Some(reason)) = run_agent_for_open(run) {
            page.push(crate::design::caption(reason).into());
        }
        // One that moved to another account says so among its reasons.
        if firing
            .account
            .as_ref()
            .is_some_and(|on| on.instead_of.is_none())
            && let Some(on) = firing.describe_account(|id| self.account_name(id))
        {
            page.push(said_of_account(firing, crate::design::caption(on).into()));
            page.extend(
                firing
                    .unlisted()
                    .map(|note| crate::design::caption(note).into()),
            );
        }
        page.extend(self.run_reasons(run, busy));
        page.extend(self.run_prompt(run));
        page.extend(self.run_work(run));
        page.extend(self.run_answer(run));
        page
    }

    /// What started the run, when it ran and for how long, and where.
    fn run_facts(&self, run: &RunDetail, calendar: &Calendar) -> String {
        let firing = &run.firing;
        let mut facts = vec![run_origin(firing, calendar)];
        facts.extend(
            firing
                .command
                .as_ref()
                .map(|command| format!("Command: {command}")),
        );
        if let Some(started) = firing.started_ms {
            facts.push(format!("Started {}", moment(calendar, started)));
            if let Some(finished) = firing.finished_ms {
                // One that was cut off or cancelled is dated by when cagents
                // learned of it, which says nothing of how long it worked.
                facts.push(match firing.state {
                    FiringState::Succeeded | FiringState::Failed => format!(
                        "Finished {} after {}",
                        moment(calendar, finished),
                        crate::automations::took(finished.saturating_sub(started))
                    ),
                    _ => format!("Ended {}", moment(calendar, finished)),
                });
            }
        } else if firing.awaits_start() {
            facts.push(format!(
                "Waiting since {}",
                moment(calendar, firing.created_ms)
            ));
        } else {
            // One on a schedule is known by the time it was due.
            if !matches!(firing.trigger, Trigger::Scheduled { .. }) {
                facts.push(format!("Requested {}", moment(calendar, firing.created_ms)));
            }
            facts.extend(
                firing
                    .finished_ms
                    .filter(|_| firing.state != FiringState::Skipped)
                    .map(|finished| format!("Ended {}", moment(calendar, finished))),
            );
        }
        // An item of the steward queue is worked on in its own worktree.
        let target = run
            .agent
            .as_ref()
            .map_or(&run.definition.agent.target, |agent| &agent.spec.target);
        facts.push(crate::ui_controls::display_path(&target.directory).into_owned());
        facts.join(" · ")
    }

    /// Why the run stopped, waits or never started, and what to do about it.
    fn run_reasons<'a>(&'a self, run: &'a RunDetail, busy: bool) -> Vec<Element<'a, Action>> {
        let firing = &run.firing;
        let failed = matches!(firing.state, FiringState::Failed | FiringState::Interrupted);
        let reason = |text: &'a str| -> Element<'a, Action> {
            if failed {
                crate::design::failure(text)
            } else {
                crate::design::body(text).into()
            }
        };
        let mut reasons = Vec::new();
        if let Some(skip) = firing
            .skip
            .as_ref()
            .filter(|_| firing.state == FiringState::Skipped && firing.skipped_as().is_none())
        {
            reasons.push(crate::design::body(skip.why()).into());
        }
        let precheck_timeout = (firing.state == FiringState::Failed && firing.run.is_none())
            .then(|| {
                firing.diagnostic.as_deref().and_then(|diagnostic| {
                    let seconds = run
                        .definition
                        .precheck
                        .as_ref()
                        .map_or(crate::automations::DEFAULT_PRECHECK_SECONDS, |precheck| {
                            precheck.timeout_seconds
                        });
                    precheck_timeout_diagnostic(diagnostic, seconds)
                })
            })
            .flatten();
        if let Some(note) = precheck_timeout {
            reasons.push(crate::design::failure(note));
            if let Some(form) = self.time_limit_form.as_ref().filter(|form| {
                form.bot == firing.automation && form.target == TimeLimitTarget::Precheck
            }) {
                reasons.push(time_limit_editor(form, busy));
            } else if let Some(seconds) = self.current_precheck_timeout(run) {
                if let Some(snapshot) = run.definition.precheck.as_ref()
                    && snapshot.timeout_seconds != seconds
                {
                    reasons.push(
                        crate::design::caption(format!(
                            "The time limit is now {}.",
                            lasting(seconds)
                        ))
                        .into(),
                    );
                }
                reasons.push(
                    crate::ui_controls::button::secondary("Change time limit")
                        .id(time_limit_opener_id(TimeLimitTarget::Precheck))
                        .on_press_maybe((!busy).then_some(Action::OpenTimeLimit {
                            bot: firing.automation,
                            target: TimeLimitTarget::Precheck,
                            seconds,
                        }))
                        .into(),
                );
            }
        } else {
            reasons.extend(firing.note().map(&reason));
        }
        // What else its agent's process reported.
        reasons.extend(
            run.run
                .as_ref()
                .and_then(|run| firing.also_reported(&run.result))
                .map(&reason),
        );
        if firing.release_pending {
            // Where that got stuck, what to do about it.
            let stuck = self
                .selected
                .as_ref()
                .filter(|selected| blocking_run(selected) == Some(firing.id))
                .and_then(|selected| selected.blocked.as_deref());
            // A run cut off holds its automation, unless that carries on
            // without it or the chat is the person's now.
            let cut_off = firing.state == FiringState::Interrupted
                && !run.chat_detached
                && !firing.trigger.outlives_interruption();
            let note = stuck.or(if cut_off {
                Some("Its bot was turned off because this run was cut off. Check what its chat got done, end that chat, then turn the bot on again.")
            } else if firing.awaits_subagents() {
                // Its own note says what keeps it open.
                None
            } else {
                Some("Its session hasn't closed yet, and the bot counts it as running until it has. Subagents that are still working keep it open.")
            });
            if let Some(note) = note {
                reasons.push(crate::design::body(note).into());
            }
        }
        if firing
            .account
            .as_ref()
            .is_some_and(|on| on.instead_of.is_some())
            && let Some(on) = firing.describe_account(|id| self.account_name(id))
        {
            reasons.push(said_of_account(firing, crate::design::body(on).into()));
            reasons.extend(
                firing
                    .unlisted()
                    .map(|note| crate::design::caption(note).into()),
            );
        }
        if firing.waits_for().is_some()
            && !firing.trigger.follows_enabled()
            && self.is_paused(firing.automation)
        {
            reasons.push(
                crate::design::body(
                    "The bot is off, but this run was started by hand, so it still goes on.",
                )
                .into(),
            );
        }
        reasons
    }

    /// What its agent was asked, folded until it is wanted: the automation's
    /// own instructions, which the reader mostly knows, with whatever this
    /// run was about filled in.
    fn run_prompt<'a>(&'a self, run: &'a RunDetail) -> Option<Element<'a, Action>> {
        let prompt = run.prompt.as_deref().filter(|prompt| !prompt.is_empty())?;
        let open = self.run_prompt_open == Some(run.firing.id);
        let mut part = widget::column::with_capacity(2).spacing(space::XS).push(
            crate::ui_controls::button::disclosure("Show prompt", "Hide prompt", open)
                .outdent()
                .on_press(Action::ToggleRunPrompt),
        );
        if open {
            part = part.push(crate::design::body(prompt));
        }
        Some(part.into())
    }

    /// What the run's agent said last, once it is the last: until then the
    /// reasons say what it waits for.
    fn run_answer<'a>(&'a self, run: &'a RunDetail) -> Vec<Element<'a, Action>> {
        if run.firing.awaits_subagents() {
            return Vec::new();
        }
        let Some(result) = run.run.as_ref().map(|run| &run.result) else {
            return Vec::new();
        };
        let over = !run.firing.state.is_active();
        if result.text.is_empty() {
            // A terminal's run keeps nothing its agent said, and one that
            // didn't finish says why instead.
            let silent = run.firing.state == FiringState::Succeeded
                && run
                    .agent
                    .as_ref()
                    .is_some_and(|agent| agent.spec.surface == Surface::Chat);
            return silent
                .then(|| {
                    crate::design::caption("The agent finished without a final message.").into()
                })
                .into_iter()
                .collect();
        }
        let mut answer = Vec::new();
        if over && run.firing.state != FiringState::Succeeded {
            answer.push(crate::design::caption("The last thing its agent said:").into());
        }
        answer.push(self.run_result.view());
        if result.truncated {
            answer.push(crate::design::caption("Only the start of this result was kept.").into());
        }
        answer
    }
}

/// The run's commands, above what it said so that a long answer doesn't put
/// them out of reach.
fn run_actions<'a>(run: &RunDetail, busy: bool) -> Element<'a, Action> {
    let firing = &run.firing;
    let mut actions = vec![
        crate::ui_controls::button::secondary("Open agent")
            .id(open_run_agent_id(firing.id))
            .on_press_maybe(
                (!busy && run_agent_for_open(run).is_ok()).then_some(Action::OpenSession),
            )
            .into(),
    ];
    // It goes with the run, so it is last: nothing moves under the pointer
    // when the run finishes.
    if firing.state.is_active() {
        actions.push(
            crate::ui_controls::button::secondary("Cancel run")
                .id(cancel_run_id(firing.id))
                .on_press_maybe((!busy && can_cancel_run(run)).then_some(Action::CancelRun {
                    automation: firing.automation,
                    firing: firing.id,
                }))
                .into(),
        );
    }
    widget::row::with_children(actions)
        .spacing(space::S)
        .wrap()
        .into()
}

/// What started the run, and for a scheduled one the time it was due.
fn run_origin(firing: &Firing, calendar: &Calendar) -> String {
    match &firing.trigger {
        // A group's state gives its times.
        Trigger::Scheduled { .. } if firing.skipped_occurrences.is_some() => "Scheduled".into(),
        Trigger::Scheduled { occurrence } => {
            format!("Scheduled for {}", moment(calendar, occurrence.due_ms))
        }
        _ => started_by(firing),
    }
}

/// Which account a run is on, after its provider's icon.
fn said_of_account<'a>(firing: &Firing, said: Element<'a, Action>) -> Element<'a, Action> {
    match firing
        .account
        .as_ref()
        .and_then(|on| crate::launch_form::provider_of(&on.account))
    {
        Some(provider) => beside_provider(provider, said),
        None => said,
    }
}
