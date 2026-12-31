//! A bot's triggers as the rows its page, its form and an import list them in:
//! what each is, and at the end only what sets it apart. The inspector has them
//! at a glance.

use super::*;
use crate::settings_widgets::{Setting, field, group};
use crate::ui_controls::{Icon, labeled_controls, leading, on_label_column, passive_icon};
use cosmic::iced::widget::text::Wrapping;

/// What can start a bot's runs, as the editor offers it.
pub(super) const KINDS: [(Icon, &str); 7] = [
    (Icon::Alarm, "On a schedule"),
    (Icon::Permission, "An agent asks for permission"),
    (Icon::MergedPullRequest, "A pull request merges"),
    (Icon::Open, "A script or the CLI starts it"),
    (Icon::Terminal, "A command succeeds"),
    (Icon::List, "The steward queue has items"),
    (Icon::Inbox, "There are new candidates"),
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
        When::NewCandidates { .. } => NEW_CANDIDATES,
    }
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
            When::Schedule(schedule)
            | When::NewCandidates {
                schedule: Some(schedule),
                ..
            } => apart.push(shown_schedule(schedule, calendar)),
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
            | When::StewardQueue { .. }
            | When::NewCandidates { schedule: None, .. } => {}
        }
        Self {
            kind: kind(when),
            apart: apart.join(" · "),
            command,
            notes: String::new(),
        }
    }

    /// Adds a line beneath it.
    pub(super) fn note(&mut self, said: &str) {
        if !self.notes.is_empty() {
            self.notes.push('\n');
        }
        self.notes.push_str(said);
    }

    /// Its row, for a page that keeps what it says.
    pub(super) fn kept<Message: Clone + 'static>(
        &self,
        whole: Whole<Message>,
    ) -> Setting<'_, Message> {
        row(
            self.kind,
            Vec::from_iter(apart(self.apart.as_str().into())),
            Below::command(self.command.as_deref().map(Cow::Borrowed), whole),
            self.notes.as_str().into(),
        )
    }

    /// Its row, ending in `controls`.
    fn with<'a, Message: Clone + 'static>(
        self,
        controls: Vec<Element<'a, Message>>,
        whole: Whole<Message>,
    ) -> Setting<'a, Message> {
        row(
            self.kind,
            apart(self.apart.into())
                .into_iter()
                .chain(controls)
                .collect(),
            Below::command(self.command.map(Cow::Owned), whole),
            self.notes.into(),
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
/// its place, over a row of `last`. `whole` says of its command whether all of
/// it shows. `removed` is a row in the place one had.
pub(super) fn triggers_card<'a, Message: Clone + 'static>(
    title: &'static str,
    triggers: Vec<TriggerRow>,
    mut controls: impl FnMut(usize) -> Vec<Element<'a, Message>>,
    whole: impl Fn(usize) -> Whole<Message>,
    removed: Option<(usize, Setting<'a, Message>)>,
    last: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let mut rows: Vec<_> = triggers
        .into_iter()
        .enumerate()
        .map(|(index, trigger)| trigger.with(controls(index), whole(index)))
        .collect();
    if let Some((at, removed)) = removed {
        rows.insert(at.min(rows.len()), removed);
    }
    rows.extend(last.map(|last| field("Add trigger", "", last).label_in_control().stacked()));
    group(title, "", rows)
        .view("", "")
        .unwrap_or_else(|| widget::Space::new().into())
}

/// The row in the place of `when`, which was removed, ending in `undo`.
pub(super) fn removed_row<'a, Message: Clone + 'static>(
    when: &When,
    undo: Element<'a, Message>,
) -> Setting<'a, Message> {
    let (icon, name) = KINDS[kind(when)];
    let named = leading(
        Some(passive_icon(icon, crate::design::LEADING_ICON_SIZE)),
        crate::design::body(format!("Removed: {name}"))
            .width(Length::Fill)
            .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
    );
    let line = labeled_controls(named, [undo])
        .min_label(NAME_MIN_WIDTH)
        .label_gap(space::S);
    field(name, "", line.into()).label_in_control().stacked()
}

/// What a trigger's row has beneath its line.
pub(super) enum Below<'a, Message> {
    Nothing,
    /// The command it runs.
    Command(Cow<'a, str>, Whole<Message>),
    /// What there is to fill in for it.
    Fields(Vec<Setting<'a, Message>>),
}

impl<'a, Message> Below<'a, Message> {
    fn command(command: Option<Cow<'a, str>>, whole: Whole<Message>) -> Self {
        command.map_or(Self::Nothing, |command| Self::Command(command, whole))
    }
}

/// Whether all of a long command shows, and what a press on the rest does.
pub(super) struct Whole<Message> {
    pub(super) open: bool,
    pub(super) toggle: Message,
}

/// The most of a command that shows until the person wants the rest, so that a
/// script doesn't push away what is beneath it.
const FIRST_LINES: usize = 3;
const FIRST_CHARACTERS: usize = 400;

/// The first lines of a `command` too long to show whole, and how much more
/// there is.
fn cut(command: &str) -> Option<(Vec<&str>, String)> {
    let command = command.trim_end();
    let more = command.lines().count().saturating_sub(FIRST_LINES);
    let says = match more {
        0 if command.chars().count() <= FIRST_CHARACTERS => return None,
        0 => "Show all".to_owned(),
        1 => "1 more line".to_owned(),
        more => format!("{more} more lines"),
    };
    Some((command.lines().take(FIRST_LINES).collect(), says))
}

/// A `command` as it runs, in the font that tells each character from the
/// others. Of a long one only the first lines show, each cut at the edge, until
/// `whole` is open.
pub(super) fn command_text<'a, Message: Clone + 'static>(
    command: Cow<'a, str>,
    whole: Whole<Message>,
) -> Element<'a, Message> {
    let mono = cosmic::iced::Font::MONOSPACE;
    let Some((first, more)) = cut(&command) else {
        return all_of(command);
    };
    let first: Vec<Element<'a, Message>> = first
        .into_iter()
        .map(|line| {
            // An empty line is as tall as any.
            let line = if line.is_empty() { " " } else { line };
            crate::ui_controls::fade_text(line.replace('\t', "    "))
                .font(mono)
                .width(Length::Fill)
                .into()
        })
        .collect();
    let shown = if whole.open {
        all_of(command)
    } else {
        widget::column::with_children(first)
            .width(Length::Fill)
            .into()
    };
    let rest = crate::ui_controls::button::disclosure(more, "Show less", whole.open)
        .outdent()
        .on_press(whole.toggle);
    widget::column::with_children(vec![shown, rest.into()])
        .spacing(space::XS)
        .width(Length::Fill)
        .into()
}

/// All of `command`. It can go on without a place to break, and nothing of it
/// may run past the edge.
fn all_of<'a, Message: 'static>(command: Cow<'a, str>) -> Element<'a, Message> {
    crate::design::body(command)
        .wrapping(Wrapping::WordOrGlyph)
        .font(cosmic::iced::Font::MONOSPACE)
        .width(Length::Fill)
        .into()
}

/// What tells a trigger from another of its kind, at the end of its line.
fn apart<'a, Message: Clone + 'static>(says: Cow<'a, str>) -> Option<Element<'a, Message>> {
    (!says.is_empty()).then(|| {
        crate::design::body(says)
            .wrapping(Wrapping::WordOrGlyph)
            .class(cosmic::theme::Text::Custom(crate::design::muted_text))
            .into()
    })
}

/// The row of a trigger of `kind`, whose line ends in `end`.
pub(super) fn row<'a, Message: Clone + 'static>(
    kind: usize,
    end: Vec<Element<'a, Message>>,
    below: Below<'a, Message>,
    notes: Cow<'a, str>,
) -> Setting<'a, Message> {
    let (icon, name) = KINDS[kind];
    let named = leading(
        Some(passive_icon(icon, crate::design::LEADING_ICON_SIZE)),
        crate::design::heading(name).width(Length::Fill),
    );
    let mut lines = widget::column::with_capacity(4)
        .spacing(crate::design::rhythm::LABEL_TO_DESCRIPTION)
        .width(Length::Fill)
        .push(
            labeled_controls(named, end)
                .min_label(NAME_MIN_WIDTH)
                .label_gap(space::S)
                .spacing(space::XS),
        );
    let fields = match below {
        Below::Nothing => None,
        Below::Command(command, whole) => {
            lines = lines.push(on_label_column(command_text(command, whole)));
            None
        }
        Below::Fields(fields) => Some(fields),
    };
    if !notes.is_empty() {
        lines = lines.push(on_label_column(crate::design::description(notes)));
    }
    if let Some(fields) = fields {
        let fields = fields.into_iter().map(Setting::shown).collect::<Vec<_>>();
        let fields = widget::column::with_children(fields)
            .spacing(space::S)
            .width(Length::Fill);
        lines = lines.push(on_label_column(widget::container(fields).padding([
            space::S,
            0.0,
            0.0,
            0.0,
        ])));
    }
    // As tall as its lines, which a narrow pane has more of.
    field(name, "", lines.into()).label_in_control().stacked()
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
fn starts(when: &When, calendar: &Calendar) -> String {
    if let Some(schedule) = when.schedule() {
        return shown_schedule(schedule, calendar);
    }
    let (_, name) = KINDS[kind(when)];
    let (first, rest) = name.split_at(1);
    let started = format!("When {}{rest}", first.to_lowercase());
    match when {
        When::External { label: Some(label) } => {
            format!("{started} · {}", crate::hidden_text::shown_line(label))
        }
        When::NewCandidates {
            schedule: Some(schedule),
            ..
        } => format!("{started} · {}", shown_schedule(schedule, calendar)),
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

    #[test]
    fn a_long_command_starts_with_three_lines() {
        assert_eq!(cut("./check-inbox --unread"), None);
        assert_eq!(cut("set -e\ncd inbox\n./check\n"), None);
        let script = |lines| "echo hi\n".repeat(lines);
        let says = |command: &str| {
            let (first, says) = cut(command).unwrap();
            (first.len(), says)
        };
        assert_eq!(says(&script(4)), (3, "1 more line".into()));
        assert_eq!(says(&script(70)), (3, "67 more lines".into()));
        // One of few lines can fill a page as well.
        assert_eq!(says(&"x".repeat(500)), (1, "Show all".into()));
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
            (
                When::NewCandidates {
                    scope,
                    schedule: None,
                },
                "There are new candidates",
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
            let candidates = |schedule| apart(&When::NewCandidates { scope, schedule });
            assert_eq!(candidates(None), said);
            let hourly = Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            };
            let when = shown_schedule(&hourly, &Calendar::now());
            assert!(candidates(Some(hourly)).ends_with(&when));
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
