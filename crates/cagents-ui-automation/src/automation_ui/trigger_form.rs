//! The short form that gives the open bot another trigger, in place of the last
//! row of its page's list of them.

use super::*;
use crate::automations::{
    MAX_COMMAND_TRIGGER_INTERVAL_SECONDS, MIN_COMMAND_TRIGGER_INTERVAL_SECONDS,
};
use crate::ui_controls::{button, field as inputs};

/// The kinds it offers, as they are among [`KINDS`].
const OFFERED: [usize; 3] = [0, SHELL_COMMAND_TRIGGER, EXTERNAL_TRIGGER];

/// The trigger being written for a bot.
#[derive(Debug, Clone)]
pub(super) struct TriggerForm {
    pub(super) bot: Uuid,
    /// One of [`OFFERED`].
    kind: usize,
    command: String,
    interval: String,
    timeout: String,
    label: String,
    cron: String,
    pub(super) error: Option<String>,
}

/// What is typed or chosen in it.
#[derive(Debug, Clone)]
pub enum TriggerEdit {
    /// One of the kinds it offers, by its place among them.
    Kind(usize),
    Command(String),
    Interval(String),
    Timeout(String),
    Label(String),
    Cron(String),
}

/// The button that opens the form, which the keyboard goes back to.
pub(super) fn opener_id() -> widget::Id {
    widget::Id::new("automation.trigger.add")
}

/// The first field of the form for a trigger of `kind`.
fn first_id(kind: usize) -> widget::Id {
    widget::Id::new(match kind {
        SHELL_COMMAND_TRIGGER => "automation.trigger.command",
        EXTERNAL_TRIGGER => "automation.trigger.label",
        _ => "automation.trigger.cron",
    })
}

impl TriggerForm {
    pub(super) fn new(bot: Uuid) -> Self {
        Self {
            bot,
            kind: OFFERED[0],
            command: String::new(),
            interval: "60".into(),
            timeout: "30".into(),
            label: String::new(),
            cron: "0 9 * * 1-5".into(),
            error: None,
        }
    }

    /// Where the keyboard goes as it opens, and where what is written in it
    /// couldn't be saved.
    pub(super) fn focus_id(&self) -> widget::Id {
        first_id(self.kind)
    }

    pub(super) fn edit(&mut self, edit: TriggerEdit) {
        match edit {
            TriggerEdit::Kind(place) => {
                if let Some(kind) = OFFERED.get(place) {
                    self.kind = *kind;
                }
            }
            TriggerEdit::Command(value) => self.command = value,
            TriggerEdit::Interval(value) => self.interval = value,
            TriggerEdit::Timeout(value) => self.timeout = value,
            TriggerEdit::Label(value) => self.label = value,
            TriggerEdit::Cron(value) => self.cron = value,
        }
        self.error = None;
    }

    pub(super) fn when(&self) -> Result<When, String> {
        match self.kind {
            SHELL_COMMAND_TRIGGER => {
                let command = self.command.trim();
                if command.is_empty() {
                    return Err("Enter a shell command to run as the trigger.".into());
                }
                let seconds = |typed: &str, allowed: std::ops::RangeInclusive<u32>| {
                    let typed = typed.trim().parse::<u32>().ok();
                    typed.filter(|seconds| allowed.contains(seconds))
                };
                let interval_seconds = seconds(
                    &self.interval,
                    MIN_COMMAND_TRIGGER_INTERVAL_SECONDS..=MAX_COMMAND_TRIGGER_INTERVAL_SECONDS,
                )
                .ok_or_else(|| {
                    format!(
                        "Interval must be between {MIN_COMMAND_TRIGGER_INTERVAL_SECONDS} and {MAX_COMMAND_TRIGGER_INTERVAL_SECONDS} seconds."
                    )
                })?;
                Ok(When::ShellCommand {
                    command: command.to_owned(),
                    interval_seconds,
                    timeout_seconds: seconds(&self.timeout, 1..=300)
                        .ok_or("Timeout must be between 1 and 300 seconds.")?,
                })
            }
            EXTERNAL_TRIGGER => Ok(When::External {
                label: optional(&self.label),
            }),
            _ => {
                let pattern = SchedulePattern::Cron {
                    expression: self.cron.trim().to_owned(),
                };
                pattern.expression()?;
                let timezone =
                    crate::automations::schedule::system_timezone().unwrap_or_else(|| "UTC".into());
                Ok(When::Schedule(Schedule { pattern, timezone }))
            }
        }
    }

    pub(super) fn view(&self, busy: bool, selected: &Automation) -> Element<'_, Action> {
        let revision = selected.revision;
        let mut form = widget::column::with_capacity(6)
            .spacing(space::S)
            .width(Length::Fill)
            .push(
                inputs::select(
                    OFFERED.map(|kind| KINDS[kind].1).to_vec(),
                    OFFERED.iter().position(|kind| *kind == self.kind),
                    |place| Action::TriggerForm(TriggerEdit::Kind(place)),
                )
                .name("What starts it"),
            );
        let typed = |name: &'static str,
                     placeholder: &'static str,
                     value: &str,
                     id: widget::Id,
                     edit: fn(String) -> TriggerEdit|
         -> Element<'_, Action> {
            let mut typed = inputs::text(placeholder, value.to_owned())
                .name(name)
                .id(id)
                .on_input_maybe((!busy).then_some(move |value| Action::TriggerForm(edit(value))));
            if !busy {
                typed = typed.on_submit(move |_| Action::AddTrigger { revision });
            }
            widget::column::with_children([crate::design::caption(name).into(), typed.into()])
                .spacing(space::XXS)
                .width(Length::Fill)
                .into()
        };
        match self.kind {
            SHELL_COMMAND_TRIGGER => {
                if selected.enabled {
                    // Adding it is all it takes; the page says it of one
                    // that is off.
                    form = form.push(crate::design::caption(super::triggers::RUNS_COMMAND));
                }
                form = form
                    .push(typed(
                        "Command",
                        "e.g. ./check-inbox --unread",
                        &self.command,
                        self.focus_id(),
                        TriggerEdit::Command,
                    ))
                    .push(
                        widget::row::with_children([
                            typed(
                                "Check every (seconds)",
                                "60",
                                &self.interval,
                                widget::Id::new("automation.trigger.interval"),
                                TriggerEdit::Interval,
                            ),
                            typed(
                                "Timeout (seconds)",
                                "30",
                                &self.timeout,
                                widget::Id::new("automation.trigger.timeout"),
                                TriggerEdit::Timeout,
                            ),
                        ])
                        .spacing(space::S)
                        .width(Length::Fill),
                    );
            }
            EXTERNAL_TRIGGER => {
                form = form.push(typed(
                    "Label",
                    "Optional, e.g. deploy script",
                    &self.label,
                    self.focus_id(),
                    TriggerEdit::Label,
                ));
            }
            _ => {
                form = form.push(typed(
                    "Cron",
                    "0 9 * * 1-5",
                    &self.cron,
                    self.focus_id(),
                    TriggerEdit::Cron,
                ));
            }
        }
        form = form.push_maybe(self.error.as_deref().map(crate::design::failure));
        // Each is named, so that one that comes or goes above it leaves the
        // keyboard in the control that has it.
        form = form.push(widget::id_container(
            widget::row::with_children([
                button::primary("Add")
                    .on_press_maybe((!busy).then_some(Action::AddTrigger { revision }))
                    .into(),
                button::secondary("Cancel")
                    .on_press_maybe((!busy).then_some(Action::CloseTriggerForm))
                    .into(),
            ])
            .spacing(space::XS),
            widget::Id::new("automation.trigger.actions"),
        ));
        widget::id_container(form, widget::Id::new("automation.trigger.form")).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_checked_before_it_is_sent() {
        let mut form = TriggerForm::new(Uuid::new_v4());
        assert!(matches!(form.when().unwrap(), When::Schedule(_)));
        let place = |kind| OFFERED.iter().position(|it| *it == kind).unwrap();
        form.edit(TriggerEdit::Kind(place(SHELL_COMMAND_TRIGGER)));
        assert!(form.when().is_err(), "it has no command");
        form.edit(TriggerEdit::Command("inbox poll --unread".into()));
        form.edit(TriggerEdit::Interval("5".into()));
        assert!(form.when().is_err(), "that is too often");
        form.edit(TriggerEdit::Interval("30".into()));
        form.edit(TriggerEdit::Timeout("301".into()));
        assert!(form.when().is_err(), "that is too long");
        form.edit(TriggerEdit::Timeout("15".into()));
        assert_eq!(
            form.when().unwrap(),
            When::ShellCommand {
                command: "inbox poll --unread".into(),
                interval_seconds: 30,
                timeout_seconds: 15,
            }
        );
        form.edit(TriggerEdit::Kind(place(EXTERNAL_TRIGGER)));
        form.edit(TriggerEdit::Label(" inbox ".into()));
        assert_eq!(
            form.when().unwrap(),
            When::External {
                label: Some("inbox".into()),
            }
        );
        form.edit(TriggerEdit::Kind(place(0)));
        assert!(matches!(form.when().unwrap(), When::Schedule(_)));
        form.edit(TriggerEdit::Cron("tomorrow".into()));
        assert!(form.when().is_err());
    }
}
