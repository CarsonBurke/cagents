//! What an automation would do, as a person reads it before allowing it.
//! Someone else wrote most of it, so what could redraw the terminal is written
//! out rather than dropped, and no line of it wraps to where a fact begins.
use super::super::budget::folded;
use super::*;
use cagents::{
    agent_execution::{Spec, Surface},
    automations::{
        PromptScope, When, cadence,
        difference::{Difference, Text},
    },
    chat::permission_mode,
    hidden_text::{NOTE, reveal, reveal_command, reveal_line},
};

const DEFAULT: &str = "The agent's default";

/// The most text that is compared line by line.
const COMPARED: usize = 256 * 1024;

pub(super) struct Facts {
    lines: Vec<String>,
    /// How many columns the reader has.
    width: usize,
    /// Whether something in it had to be written out.
    written_out: bool,
}

impl Facts {
    /// Under `heading`, which is the CLI's own.
    pub(super) fn new(heading: String, width: usize) -> Self {
        Self {
            lines: vec![heading],
            width,
            written_out: false,
        }
    }

    /// A line of the CLI's own.
    pub(super) fn say(&mut self, line: String) {
        self.lines.push(line);
    }

    pub(super) fn fact(&mut self, label: &str, value: &str) {
        let shown = reveal_line(value);
        self.written_out |= shown.is_some();
        let value = shown.as_deref().unwrap_or(value);
        self.lines
            .push(folded(&format!("{label}: {value}"), self.width));
    }

    fn quote(&mut self, heading: String, text: &str, shown: Option<String>) {
        self.lines.push(heading);
        self.written_out |= shown.is_some();
        let text = shown.as_deref().unwrap_or(text);
        let width = self.width;
        self.lines
            .extend(text.lines().map(|line| folded(&format!("  {line}"), width)));
    }

    /// What starts `definition`, and how each run goes on.
    pub(super) fn starts(&mut self, definition: &Definition) {
        for when in definition.all_triggers() {
            let mut runs = when_human(when);
            if when.scope() == Some(PromptScope::Everywhere) {
                runs.push_str(", in every project");
            }
            if when.answers_prompts() {
                runs.push_str(", and answers for you");
            }
            self.fact("Runs", &runs);
        }
        self.fact("Each run", &definition.each_run());
    }

    pub(super) fn agent(&mut self, agent: &Spec) {
        let surface = match agent.surface {
            Surface::Chat => "a chat",
            Surface::Terminal => "a terminal",
        };
        self.fact(
            "Agent",
            &format!("{}, in {surface}", agent.provider.label()),
        );
    }

    pub(super) fn settings(&mut self, agent: &Spec) {
        self.fact("Model", agent.model.as_deref().unwrap_or(DEFAULT));
        self.fact(
            "Reasoning effort",
            agent.reasoning_effort.as_deref().unwrap_or(DEFAULT),
        );
        self.permissions(agent);
    }

    pub(super) fn permissions(&mut self, agent: &Spec) {
        let permissions = agent.permission_mode.as_deref().map_or_else(
            || DEFAULT.to_owned(),
            |mode| {
                format!(
                    "{} ({})",
                    permission_mode::spec_label(agent.provider, mode),
                    permission_mode::spec_description(agent.provider, mode)
                )
            },
        );
        self.fact("Permissions", &permissions);
    }

    /// Every command `definition` runs and what it tells its agent. The
    /// instructions are last: their free text could pass for a command.
    pub(super) fn runs(&mut self, definition: &Definition) {
        for when in definition.all_triggers() {
            if let When::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            } = when
            {
                self.quote(
                    format!(
                        "Command that starts it, run every {interval_seconds} seconds \
                         (up to {timeout_seconds} seconds):"
                    ),
                    command,
                    reveal_command(command),
                );
            }
        }
        if let Some(precheck) = &definition.precheck {
            self.quote(
                format!(
                    "Command to run first (up to {} seconds):",
                    precheck.timeout_seconds
                ),
                &precheck.command,
                reveal_command(&precheck.command),
            );
        }
        self.quote(
            "Instructions:".into(),
            &definition.prompt,
            reveal(&definition.prompt),
        );
    }

    /// What a setting was and is to be, its lines as `diff -u` compares them.
    pub(super) fn change(&mut self, change: &Difference) {
        let setting = change.setting;
        let (heading, only) = match (&change.was, &change.is) {
            (Some(was), Some(is)) if change.text == Text::Words => {
                self.fact(setting, is);
                self.fact("  was", was);
                return;
            }
            (Some(was), Some(is)) => {
                let lines = cagents::unified_diff::unified(was, is, "", COMPARED);
                if lines.is_empty() {
                    self.say(format!("{setting}: only the line break at the end changes"));
                } else {
                    let shown = change.reveal(&lines);
                    self.quote(format!("{setting}, what changes:"), &lines, shown);
                }
                return;
            }
            (None, Some(is)) => ("new", is),
            (Some(was), None) => ("taken away", was),
            (None, None) => return,
        };
        if change.text == Text::Words {
            self.fact(&format!("{setting}, {heading}"), only);
        } else {
            self.quote(format!("{setting}, {heading}:"), only, change.reveal(only));
        }
    }

    pub(super) fn finish(mut self) -> String {
        if self.written_out {
            self.lines.insert(1, folded(NOTE, self.width));
        }
        self.lines.join("\n")
    }
}

/// What starts the runs, a schedule with the timezone it is read in.
pub(super) fn when_human(when: &When) -> String {
    match when {
        When::Schedule(schedule) => {
            let zone = &schedule.timezone;
            if matches!(
                schedule.pattern,
                cagents::automations::SchedulePattern::Cron { .. }
            ) {
                let Ok(cron) = schedule.pattern.expression() else {
                    return "Invalid schedule".into();
                };
                return match cadence(&cron) {
                    Some(words) => format!("{words} ({zone}), cron {cron}"),
                    None => format!("Cron {cron} ({zone})"),
                };
            }
            format!("{} ({zone})", schedule.pattern.phrase())
        }
        event => {
            let summary = event.event_summary().unwrap_or_default();
            if let Some(labeled) = event.labeled_external() {
                return format!("{summary}: {labeled}");
            }
            match event.at_once() {
                1 => summary.into(),
                runs => format!("{summary}, up to {runs} at once"),
            }
        }
    }
}
