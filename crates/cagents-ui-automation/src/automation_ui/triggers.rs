//! A bot's triggers as the rows its page, its form and an import list them in:
//! what each is, and at the end only what sets it apart. The inspector has them
//! at a glance.
//!
//! A command can be a script of any length, so its row has the start of a long
//! one, and the rest when it is asked for.

use super::*;
use crate::settings_widgets::{Setting, field, group};
use crate::ui_controls::{Icon, button, labeled_controls, leading, on_label_column, passive_icon};
use cosmic::iced::widget::text::Wrapping;

/// What can start a bot's runs, as the editor offers it.
pub(super) const KINDS: [(Icon, &str); 6] = [
    (Icon::Alarm, "On a schedule"),
    (Icon::Permission, "An agent asks for permission"),
    (Icon::MergedPullRequest, "A pull request merges"),
    (Icon::Open, "A script or the CLI starts it"),
    (Icon::Terminal, "A command succeeds"),
    (Icon::List, "The steward queue has items"),
];

/// Which of [`KINDS`] `when` is.
pub(super) fn kind(when: &When) -> usize {
    match when {
        When::Schedule(_) => 0,
        When::PermissionPrompt { .. } => PERMISSION_PROMPT,
        When::PullRequestMerged { .. } => PULL_REQUEST_MERGED,
        When::External { .. } => EXTERNAL_TRIGGER,
        When::ShellCommand { .. } => SHELL_COMMAND_TRIGGER,
        When::StewardQueue { .. } => STEWARD_QUEUE,
    }
}

/// The most lines of a command a row has before the rest is asked for.
const COMMAND_LINES: usize = 3;

/// How many lines of `command` its row leaves out at first, if any.
fn more_lines(command: &str) -> Option<usize> {
    let more = command.lines().count().checked_sub(COMMAND_LINES)?;
    (more > 0).then_some(more)
}

/// How many of `definition`'s triggers run a command too long for its row.
pub fn long_commands(definition: &Definition) -> usize {
    definition
        .all_triggers()
        .filter(|when| {
            matches!(when, When::ShellCommand { command, .. } if more_lines(command).is_some())
        })
        .count()
}

/// Whether all of a long command shows, and what the press that changes it
/// sends. A row without one has no such control.
pub struct Fold<Message> {
    pub open: bool,
    pub toggle: Message,
    /// For a control that is given the keyboard by name.
    pub id: Option<widget::Id>,
}

/// One trigger, as its row has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerRow {
    kind: usize,
    /// What tells it from another of its kind.
    apart: String,
    /// All of the command it runs, with nothing hidden.
    command: Option<String>,
    /// What there is to know of it now, a line each.
    notes: String,
}

impl TriggerRow {
    pub(super) fn new(when: &When, calendar: &Calendar) -> Self {
        let everywhere = when.scope() == Some(PromptScope::Everywhere);
        let mut apart: Vec<String> = Vec::with_capacity(2);
        apart.extend(everywhere.then(|| "Every project".into()));
        let mut command = None;
        match when {
            When::Schedule(_) => apart.push(
                crate::hidden_text::shown_line(&when_description(when, calendar)).into_owned(),
            ),
            When::External { label } => apart.extend(
                label
                    .as_deref()
                    .map(|label| crate::hidden_text::shown_line(label).into_owned()),
            ),
            When::ShellCommand {
                command: runs,
                interval_seconds,
                ..
            } => {
                apart.push(every(*interval_seconds));
                command = Some(command_in_full(runs).into_owned());
            }
            When::StewardQueue { at_once, .. } if *at_once > 1 => {
                apart.push(format!("{at_once} at once"));
            }
            When::PermissionPrompt { .. }
            | When::PullRequestMerged { .. }
            | When::StewardQueue { .. } => {}
        }
        Self {
            kind: kind(when),
            apart: apart.join(" · "),
            command,
            notes: String::new(),
        }
    }

    /// Writes out the padding in what tells it apart too, for a person who
    /// decides on it.
    pub(super) fn write_out(&mut self) {
        if let Some(apart) = crate::hidden_text::reveal_line(&self.apart) {
            self.apart = apart;
        }
    }

    /// Adds a line beneath it.
    pub(super) fn note(&mut self, said: &str) {
        if !self.notes.is_empty() {
            self.notes.push('\n');
        }
        self.notes.push_str(said);
    }

    /// Whether its command is too long to show whole at first.
    pub(super) fn is_long(&self) -> bool {
        self.command.as_deref().and_then(more_lines).is_some()
    }

    /// Its row, for a page that keeps what it says.
    pub(super) fn kept<Message: Clone + 'static>(
        &self,
        fold: Fold<Message>,
    ) -> Setting<'_, Message> {
        row(
            self.kind,
            self.apart.as_str().into(),
            self.command.as_deref().map(Cow::Borrowed),
            fold,
            self.notes.as_str().into(),
            Vec::new(),
        )
    }

    /// Its row, ending in `controls`.
    pub(super) fn with<'a, Message: Clone + 'static>(
        self,
        controls: Vec<Element<'a, Message>>,
        fold: Fold<Message>,
    ) -> Setting<'a, Message> {
        row(
            self.kind,
            self.apart.into(),
            self.command.map(Cow::Owned),
            fold,
            self.notes.into(),
            controls,
        )
    }
}

/// Every trigger of `definition`, in their order.
pub(super) fn trigger_rows(definition: &Definition, calendar: &Calendar) -> Vec<TriggerRow> {
    definition
        .all_triggers()
        .map(|when| TriggerRow::new(when, calendar))
        .collect()
}

/// `triggers` on a card under `title`, each ending in what `controls` gives for
/// its place and with its command as `fold` has it, over a row of `last`.
pub(super) fn triggers_card<'a, Message: Clone + 'static>(
    title: &'static str,
    triggers: Vec<TriggerRow>,
    mut controls: impl FnMut(usize) -> Vec<Element<'a, Message>>,
    fold: impl Fn(usize) -> Fold<Message>,
    last: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let rows = triggers
        .into_iter()
        .enumerate()
        .map(|(index, trigger)| trigger.with(controls(index), fold(index)))
        .chain(last.map(|last| field("Add trigger", "", last).label_in_control().stacked()))
        .collect();
    group(title, "", rows)
        .view("", "")
        .unwrap_or_else(|| widget::Space::new().into())
}

fn row<'a, Message: Clone + 'static>(
    kind: usize,
    apart: Cow<'a, str>,
    command: Option<Cow<'a, str>>,
    fold: Fold<Message>,
    notes: Cow<'a, str>,
    controls: Vec<Element<'a, Message>>,
) -> Setting<'a, Message> {
    let (icon, name) = KINDS[kind];
    let named = leading(
        Some(passive_icon(icon, crate::design::LEADING_ICON_SIZE)),
        crate::design::heading(name).width(Length::Fill),
    );
    let apart = (!apart.is_empty()).then(|| {
        crate::design::body(apart)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    });
    let mut lines = widget::column::with_capacity(3)
        .spacing(crate::design::rhythm::LABEL_TO_DESCRIPTION)
        .width(Length::Fill)
        .push(
            labeled_controls(named, apart.into_iter().chain(controls))
                .min_label(NAME_MIN_WIDTH)
                .label_gap(space::S)
                .spacing(space::XS),
        );
    if let Some(command) = command {
        lines = lines.push(on_label_column(command_lines(command, fold)));
    }
    if !notes.is_empty() {
        lines = lines.push(on_label_column(crate::design::description(notes)));
    }
    // As tall as its lines, which a narrow pane has more of.
    field(name, "", lines.into()).label_in_control().stacked()
}

/// The most columns a line of a command cut short is set in.
const INDENT: usize = 8;

/// `line` as it stands in the start of a long command. Blanks in a row count as
/// one: they fade into nothing at the edge, so what stands after many of them
/// would be out of sight without a sign that the line goes on.
fn line_start(line: &str) -> String {
    let text = line.trim_start();
    let indent = line[..line.len() - text.len()].replace('\t', "    ");
    let mut start: String = indent.chars().take(INDENT).collect();
    start.push_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    // An empty line is as tall as another.
    if start.is_empty() {
        start.push(' ');
    }
    start
}

/// `command`, or the start of a long one over what shows the rest. Each line of
/// that start is one line here too, which ends at the edge.
fn command_lines<'a, Message: Clone + 'static>(
    command: Cow<'a, str>,
    fold: Fold<Message>,
) -> Element<'a, Message> {
    let Some(more) = more_lines(&command) else {
        return super::bot_page::command_text(command);
    };
    let rest = if more == 1 {
        "1 more line".to_owned()
    } else {
        format!("{more} more lines")
    };
    let mut toggle = button::disclosure(rest.clone(), "Show less", fold.open)
        .name(if fold.open {
            "Show less of the command".to_owned()
        } else {
            format!("{rest} of the command")
        })
        .outdent()
        .on_press(fold.toggle);
    if let Some(id) = fold.id {
        toggle = toggle.id(id);
    }
    let shown: Element<'a, Message> = if fold.open {
        super::bot_page::command_text(command)
    } else {
        let start = command.lines().take(COMMAND_LINES).map(|line| {
            crate::ui_controls::fade_text(line_start(line))
                .font(cosmic::iced::Font::MONOSPACE)
                .line_height(cosmic::iced::widget::text::LineHeight::default())
                .width(Length::Fill)
                .into()
        });
        widget::column::with_children(start.collect::<Vec<Element<'a, Message>>>())
            .width(Length::Fill)
            .into()
    };
    widget::column::with_children(vec![shown, toggle.into()])
        .spacing(space::XS)
        .width(Length::Fill)
        .into()
}

/// The narrowest a trigger's name becomes beside what sets it apart.
const NAME_MIN_WIDTH: f32 = 200.0;

/// What the built-in `definition` began as is for, unless it was given other
/// triggers in place of its own.
pub(super) fn purpose(definition: &Definition) -> Option<&'static str> {
    let builtin = definition.builtin.as_ref()?;
    let mut triggers = definition.all_triggers();
    triggers
        .any(|when| builtin::describes(&builtin.key, when))
        .then(|| builtin::description(&builtin.key))?
}

/// What a person agrees to with a trigger that runs a command.
pub(super) const RUNS_COMMAND: &str = "Runs a command on your computer without asking.";

/// What a person agrees to by having a bot on that `triggers` start in
/// `project`: what it decides, merges or runs for them. `first_runs` says that
/// a command comes before each run, and `prompt` is what its agent is told.
/// `computers` are those whose prompts it answers, if not only this one.
/// The inspector, the bot's page and its form all say it with this.
pub(super) fn allows<'a>(
    triggers: impl Iterator<Item = &'a When> + Clone,
    project: &str,
    first_runs: bool,
    prompt: &str,
    computers: Option<String>,
) -> Option<String> {
    use crate::candidates::steward::Mode::Merge;
    let mut said: Vec<String> = Vec::with_capacity(3);
    let mut asked = triggers.clone().filter(|when| when.answers_prompts());
    if let Some(first) = asked.next() {
        let everywhere = std::iter::once(first)
            .chain(asked)
            .any(|when| when.scope() == Some(PromptScope::Everywhere));
        let place = match computers {
            Some(computers) if everywhere => format!("every project on {computers}"),
            None if everywhere => "every project".to_owned(),
            _ => project.to_owned(),
        };
        said.push(format!(
            "Allows or denies what agents ask permission for, in {place}."
        ));
    }
    if triggers.clone().any(When::stewards) && prompt.contains("{mode}") {
        said.push(format!("May merge what you mark “{}”.", Merge.label()));
    }
    let commands = triggers
        .filter(|when| matches!(when, When::ShellCommand { .. }))
        .count()
        + usize::from(first_runs);
    if commands > 0 {
        said.push(if commands == 1 {
            RUNS_COMMAND.to_owned()
        } else {
            "Runs commands on your computer without asking.".to_owned()
        });
    }
    (!said.is_empty()).then(|| said.join(" "))
}

/// A bot at a glance, for where there is no room for its page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glance {
    /// What starts it, by its first trigger.
    pub starts: String,
    /// The same of its other triggers.
    pub others: Vec<String>,
    /// Where it works and when it runs next.
    pub about: String,
}

/// What `when` starts a bot by, as a line of its own.
pub(super) fn starts(when: &When, calendar: &Calendar) -> String {
    if when.schedule().is_some() {
        return crate::hidden_text::shown_line(&when_description(when, calendar)).into_owned();
    }
    let (_, name) = KINDS[kind(when)];
    let (first, rest) = name.split_at(1);
    let started = format!("When {}{rest}", first.to_lowercase());
    match when {
        When::External { label: Some(label) } => {
            format!("{started} · {}", crate::hidden_text::shown_line(label))
        }
        _ => started,
    }
}

impl State {
    /// What is read before `automation` is turned on, unless its triggers and
    /// its place say all of it.
    pub(super) fn before_enabling(&self, automation: &Automation) -> Option<String> {
        let definition = &automation.definition;
        let allows = self.allows(automation);
        // What answering is needs no telling twice.
        let purpose = purpose(definition).filter(|_| !definition.has_permission_prompt());
        match (purpose, allows) {
            (Some(purpose), Some(allows)) => Some(format!("{purpose} {allows}")),
            (purpose, allows) => allows.or(purpose.map(str::to_owned)),
        }
    }

    /// What having `automation` on lets it do, where that is more than its agent
    /// may.
    pub fn allows(&self, automation: &Automation) -> Option<String> {
        let definition = &automation.definition;
        let project = folder_name(self.main_checkout(&definition.agent.target.repository));
        allows(
            definition.all_triggers(),
            &project,
            definition.precheck.is_some(),
            &definition.prompt,
            self.answered_on(automation.id),
        )
    }

    pub fn glance(&self, automation: &Automation, calendar: &Calendar) -> Glance {
        let definition = &automation.definition;
        let mut triggers = definition.all_triggers().map(|when| starts(when, calendar));
        let first = triggers.next().unwrap_or_default();
        let place = if definition.answers_everywhere() {
            "Every project".to_owned()
        } else if definition.bot.project_agnostic {
            "No project".to_owned()
        } else {
            folder_name(self.main_checkout(&definition.agent.target.repository))
        };
        let follows = definition.command.as_ref().map(|command| {
            format!(
                "follows “{}”",
                crate::hidden_text::shown_line(&command.name)
            )
        });
        let next = automation
            .next
            .as_ref()
            .filter(|_| automation.enabled)
            .and_then(|next| crate::ui_controls::timestamp_ms(next.due_ms))
            .map(|at| {
                let at = calendar.moment(at);
                // Its schedule may say at what time already.
                let at = match at.split_once(" at ") {
                    Some((day, time)) if first.contains(time) => day,
                    _ => &at,
                };
                // In the middle of a line.
                let at = at.replacen("Today", "today", 1);
                format!("next run {}", at.replacen("Tomorrow", "tomorrow", 1))
            });
        Glance {
            starts: first,
            others: triggers.collect(),
            about: std::iter::once(place)
                .chain(follows)
                .chain(next)
                .collect::<Vec<_>>()
                .join(" · "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apart(when: &When) -> String {
        TriggerRow::new(when, &Calendar::now()).apart
    }

    /// The form's list has them in the same order.
    #[test]
    fn a_trigger_is_named_as_the_form_offers_it() {
        let scope = PromptScope::Project;
        for (when, name) in [
            (
                super::super::test_support::automation().definition.when,
                "On a schedule",
            ),
            (
                When::PermissionPrompt { scope },
                "An agent asks for permission",
            ),
            (When::PullRequestMerged { scope }, "A pull request merges"),
            (
                When::External { label: None },
                "A script or the CLI starts it",
            ),
            (command(60), "A command succeeds"),
            (
                When::StewardQueue { scope, at_once: 1 },
                "The steward queue has items",
            ),
        ] {
            assert_eq!(KINDS[kind(&when)].1, name);
        }
    }

    fn command(interval_seconds: u32) -> When {
        When::ShellCommand {
            command: "true".into(),
            interval_seconds,
            timeout_seconds: 5,
        }
    }

    #[test]
    fn a_row_ends_in_only_what_sets_the_trigger_apart() {
        use PromptScope::{Everywhere, Project};
        for (scope, said) in [(Everywhere, "Every project"), (Project, "")] {
            assert_eq!(apart(&When::PermissionPrompt { scope }), said);
            assert_eq!(apart(&When::PullRequestMerged { scope }), said);
            assert_eq!(apart(&When::StewardQueue { scope, at_once: 1 }), said);
        }
        let queue = |scope, at_once| apart(&When::StewardQueue { scope, at_once });
        assert_eq!(queue(Everywhere, 3), "Every project · 3 at once");
        assert_eq!(queue(Project, 3), "3 at once");
        let label = |label: &str| {
            apart(&When::External {
                label: Some(label.into()),
            })
        };
        assert_eq!(label("CI"), "CI");
        assert_eq!(apart(&When::External { label: None }), "");
        assert_eq!(apart(&command(600)), "Every 10 minutes");
        assert_eq!(apart(&command(60)), "Every minute");
        assert_eq!(apart(&command(3600)), "Every hour");
        assert_eq!(apart(&command(90)), "Every 90 seconds");
    }

    /// The inspector, the page and the form all say it so.
    #[test]
    fn having_a_bot_on_is_agreed_to_in_a_sentence_each() {
        use PromptScope::{Everywhere, Project};
        let state = State::default();
        let mut bot = super::super::test_support::automation().definition;
        bot.agent.target.repository = "/work/cagents".into();
        let said = |bot: &Definition| {
            state.before_enabling(&Automation {
                definition: bot.clone(),
                ..super::super::test_support::automation()
            })
        };
        assert_eq!(said(&bot), None);
        bot.bot.extra_triggers = vec![command(60)];
        let command_runs = "Runs a command on your computer without asking.";
        assert_eq!(said(&bot).unwrap(), command_runs);
        let prompts = |scope| When::PermissionPrompt { scope };
        bot.bot.extra_triggers = vec![
            command(60),
            command(90),
            prompts(Project),
            prompts(Everywhere),
            When::StewardQueue {
                scope: Everywhere,
                at_once: 1,
            },
        ];
        bot.prompt = "Finish {item} as {mode}".into();
        assert_eq!(
            said(&bot).unwrap(),
            "Allows or denies what agents ask permission for, in every project. May merge what you mark “Steward and merge”. Runs commands on your computer without asking."
        );
        bot.prompt = "Finish {item}".into();
        assert!(!said(&bot).unwrap().contains("merge"));
        bot.bot.extra_triggers = vec![prompts(Project)];
        let answers = "Allows or denies what agents ask permission for, in cagents.";
        assert_eq!(said(&bot).unwrap(), answers);

        // A built-in's own description comes first, unless it is of that.
        let builtin = |key: &str| {
            Some(builtin::Reference {
                key: key.into(),
                version: 1,
            })
        };
        bot.builtin = builtin(builtin::PERMISSION_REVIEWER);
        assert_eq!(said(&bot).unwrap(), answers);
        bot.builtin = builtin(builtin::MERGED_WORKTREES);
        bot.when = When::PullRequestMerged { scope: Everywhere };
        bot.bot.extra_triggers = vec![command(60)];
        let merged = builtin::description(builtin::MERGED_WORKTREES).unwrap();
        assert_eq!(said(&bot).unwrap(), format!("{merged} {command_runs}"));

        // The PR merger says what it may merge before it is turned on.
        let target = bot.agent.target.clone();
        let merger = builtin::default(builtin::PR_MERGER, target).unwrap();
        assert_eq!(
            said(&merger).unwrap(),
            format!(
                "{} May merge what you mark “Steward and merge”.",
                builtin::description(builtin::PR_MERGER).unwrap()
            )
        );
    }

    #[test]
    fn a_glance_says_what_starts_a_bot_where_and_when_next() {
        let state = State::default();
        let calendar = Calendar::now();
        let mut bot = super::super::test_support::automation();
        bot.enabled = true;
        bot.definition.agent.target.repository = "/work/cagents".into();
        bot.definition.when = When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        };
        bot.next = None;
        let glance = state.glance(&bot, &calendar);
        assert_eq!(glance.starts, "When an agent asks for permission");
        assert!(glance.others.is_empty());
        assert_eq!(glance.about, "Every project");

        bot.definition.bot.extra_triggers = vec![command(60)];
        let glance = state.glance(&bot, &calendar);
        assert_eq!(glance.others, ["When a command succeeds"]);
        assert_eq!(glance.about, "cagents");

        bot.definition.when = When::External {
            label: Some("CI".into()),
        };
        bot.definition.bot.extra_triggers.clear();
        bot.next = Some(crate::automations::Occurrence {
            due_ms: 17 * 3_600_000,
            local: "1970-01-01T17:00".into(),
        });
        let glance = state.glance(&bot, &calendar);
        assert_eq!(glance.starts, "When a script or the CLI starts it · CI");
        assert!(glance.about.starts_with("cagents · next run "));
        bot.enabled = false;
        assert_eq!(state.glance(&bot, &calendar).about, "cagents");
    }

    #[test]
    fn a_glance_says_the_time_of_the_next_run_once() {
        let state = State::default();
        let due_ms = 1_800_000_000_000;
        let calendar = Calendar::at_unix_ms(due_ms - 3_600_000);
        let at = calendar.moment(crate::ui_controls::timestamp_ms(due_ms).unwrap());
        let (_, time) = at.split_once(" at ").unwrap();
        let mut bot = super::super::test_support::automation();
        bot.enabled = true;
        bot.next = Some(crate::automations::Occurrence {
            due_ms,
            local: String::new(),
        });
        for (label, says_time) in [(time, false), ("CI", true)] {
            bot.definition.when = When::External {
                label: Some(label.to_owned()),
            };
            let about = state.glance(&bot, &calendar).about;
            assert!(about.contains("next run "), "{about}");
            assert_eq!(about.contains(time), says_time, "{about}");
        }
    }
}
