//! A bot's triggers as the rows its page, its form, the inspector and an
//! import list them in: what each is, and at the end only what sets it apart.

use super::*;
use crate::settings_widgets::{Setting, field, group};
use crate::ui_controls::{Icon, labeled_controls, leading, on_label_column, passive_icon};
use cosmic::iced::widget::text::Wrapping;

pub const ON_A_SCHEDULE: &str = "On a schedule";
pub const BY_A_SCRIPT: &str = "A script or the CLI starts it";
pub const BY_A_COMMAND: &str = "A command succeeds";

/// What can start a bot's runs, as the editor offers it.
pub(super) const KINDS: [(Icon, &str); 6] = [
    (Icon::Alarm, ON_A_SCHEDULE),
    (Icon::Permission, "An agent asks for permission"),
    (Icon::MergedPullRequest, "A pull request merges"),
    (Icon::Open, BY_A_SCRIPT),
    (Icon::Terminal, BY_A_COMMAND),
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

    /// Adds a line beneath it.
    pub(super) fn note(&mut self, said: &str) {
        if !self.notes.is_empty() {
            self.notes.push('\n');
        }
        self.notes.push_str(said);
    }

    /// Its row, for a page that keeps what it says.
    pub(super) fn kept<Message: Clone + 'static>(&self) -> Setting<'_, Message> {
        row(
            self.kind,
            self.apart.as_str().into(),
            self.command.as_deref().map(Cow::Borrowed),
            self.notes.as_str().into(),
            Vec::new(),
        )
    }

    /// Its row, ending in `controls`.
    fn with<'a, Message: Clone + 'static>(
        self,
        controls: Vec<Element<'a, Message>>,
    ) -> Setting<'a, Message> {
        row(
            self.kind,
            self.apart.into(),
            self.command.map(Cow::Owned),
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
/// its place.
pub fn triggers_card<'a, Message: Clone + 'static>(
    title: &'static str,
    triggers: Vec<TriggerRow>,
    mut controls: impl FnMut(usize) -> Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let rows = triggers
        .into_iter()
        .enumerate()
        .map(|(index, trigger)| trigger.with(controls(index)))
        .collect();
    group(title, "", rows)
        .view("", "")
        .unwrap_or_else(|| widget::Space::new().into())
}

fn row<'a, Message: Clone + 'static>(
    kind: usize,
    apart: Cow<'a, str>,
    command: Option<Cow<'a, str>>,
    notes: Cow<'a, str>,
    controls: Vec<Element<'a, Message>>,
) -> Setting<'a, Message> {
    let (icon, name) = KINDS[kind];
    let muted = |text| {
        crate::design::body(text)
            .wrapping(Wrapping::WordOrGlyph)
            .class(cosmic::theme::Text::Custom(crate::design::muted_text))
    };
    let named = leading(
        Some(passive_icon(icon, crate::design::LEADING_ICON_SIZE)),
        crate::design::heading(name).width(Length::Fill),
    );
    let apart = (!apart.is_empty()).then(|| muted(apart).into());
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
        // It can go on without a place to break, and nothing of it may run past
        // the edge.
        let command = crate::design::body(command)
            .wrapping(Wrapping::WordOrGlyph)
            .font(cosmic::iced::Font::MONOSPACE)
            .width(Length::Fill);
        lines = lines.push(on_label_column(command));
    }
    if !notes.is_empty() {
        lines = lines.push(on_label_column(crate::design::description(notes)));
    }
    // As tall as its lines, which a narrow pane has more of.
    field(name, "", lines.into()).label_in_control().stacked()
}

/// The narrowest a trigger's name becomes beside what sets it apart.
const NAME_MIN_WIDTH: f32 = 200.0;

/// What the built-in `definition` began as is for, unless it was given other
/// triggers in place of its own.
pub fn purpose(definition: &Definition) -> Option<&'static str> {
    let builtin = definition.builtin.as_ref()?;
    let mut triggers = definition.all_triggers();
    triggers
        .any(|when| builtin::describes(&builtin.key, when))
        .then(|| builtin::description(&builtin.key))?
}

/// What a person agrees to by turning `definition` on that its rows don't show:
/// what it reads, decides or runs for them.
pub fn consent(definition: &Definition) -> Option<String> {
    use crate::candidates::steward::Mode::Merge;
    // What a built-in is for is said above it, and says this too.
    let described = |when: &When| {
        let builtin = definition.builtin.as_ref();
        builtin.is_some_and(|it| builtin::describes(&it.key, when))
    };
    let triggers = || definition.all_triggers();
    let mut allows: Vec<Cow<'_, str>> = Vec::with_capacity(3);
    if triggers().any(|when| when.answers_prompts() && !described(when)) {
        allows.push("reads the chats that ask for permission and answers for you".into());
    }
    if definition.has_steward() && definition.prompt.contains("{mode}") {
        allows.push(format!("may merge what you mark “{}”", Merge.label()).into());
    }
    let commands = triggers()
        .filter(|when| matches!(when, When::ShellCommand { .. }))
        .count()
        + usize::from(definition.precheck.is_some());
    if commands > 0 {
        let its = if commands == 1 {
            "its command"
        } else {
            "its commands"
        };
        allows.push(format!("runs {its} as you, outside the agent's permissions").into());
    }
    let (last, others) = allows.split_last()?;
    Some(if others.is_empty() {
        format!("Once enabled, it {last}.")
    } else {
        format!("Once enabled, it {}, and {last}.", others.join(", "))
    })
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
                ON_A_SCHEDULE,
            ),
            (
                When::PermissionPrompt { scope },
                "An agent asks for permission",
            ),
            (When::PullRequestMerged { scope }, "A pull request merges"),
            (When::External { label: None }, BY_A_SCRIPT),
            (command(60), BY_A_COMMAND),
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

    #[test]
    fn turning_a_bot_on_is_agreed_to_in_a_sentence() {
        let mut bot = super::super::test_support::automation().definition;
        assert_eq!(consent(&bot), None);
        let commands = "runs its command as you, outside the agent's permissions";
        bot.bot.extra_triggers = vec![command(60)];
        assert_eq!(
            consent(&bot).unwrap(),
            format!("Once enabled, it {commands}.")
        );
        let scope = PromptScope::Everywhere;
        bot.bot.extra_triggers = vec![
            command(60),
            command(90),
            When::PermissionPrompt { scope },
            When::StewardQueue { scope, at_once: 1 },
        ];
        bot.prompt = "Finish {item} as {mode}".into();
        assert_eq!(
            consent(&bot).unwrap(),
            "Once enabled, it reads the chats that ask for permission and answers for you, may merge what you mark “Steward and merge”, and runs its commands as you, outside the agent's permissions."
        );
        bot.prompt = "Finish {item}".into();
        assert!(!consent(&bot).unwrap().contains("merge"));

        // The reviewer's own description says what answering is.
        bot.bot.extra_triggers = vec![When::PermissionPrompt { scope }];
        assert!(consent(&bot).is_some());
        bot.builtin = Some(builtin::Reference {
            key: builtin::PERMISSION_REVIEWER.into(),
            version: 2,
        });
        assert_eq!(consent(&bot), None);

        // The other built-in's tells of merges, not of prompts it is given.
        bot.builtin = Some(builtin::Reference {
            key: builtin::MERGED_WORKTREES.into(),
            version: 1,
        });
        bot.when = When::PullRequestMerged { scope };
        assert_eq!(
            consent(&bot).unwrap(),
            "Once enabled, it reads the chats that ask for permission and answers for you."
        );
    }
}
