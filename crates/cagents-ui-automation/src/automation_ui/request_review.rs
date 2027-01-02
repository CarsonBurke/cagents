//! A bot an agent asked for, as the person reviews it before it is added: its
//! triggers and what it does, on one card.
//!
//! An agent wrote all of it, so what doesn't show is written out, and nothing
//! is left out that a run would use but what every bot does unless it is told
//! otherwise: a new chat for each run, in a channel of its own.

use super::{
    bot_page::{
        Fact, agent_line, fact_row, first_runs_fact, hides_text, permissions_fact, place_fact,
        rows_card,
    },
    formatting::{Meanwhile, folder_name, permission_effect},
    triggers::{Fold, TriggerRow, allows, kind, starts, trigger_rows},
    *,
};
use crate::{
    agent_execution::{Placement, Surface},
    automations::Proposal,
    hidden_text::reveal_line,
};

/// What there is to read of a request before its instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestReview {
    triggers: Vec<TriggerRow>,
    facts: Vec<Fact>,
    /// What having the bot on lets it do, where that is more than its agent
    /// may.
    pub allows: Option<String>,
    /// Something was written out, which the review then says.
    pub revealed: bool,
}

impl RequestReview {
    pub fn new(
        proposal: &Proposal,
        accounts: &[AccountChoice],
        models: &Models,
        calendar: &Calendar,
    ) -> Self {
        let definition = &proposal.definition;
        let agent = &definition.agent;
        let checkout = crate::workspace_model::primary_checkout(&agent.target.repository);
        let mut facts = Vec::with_capacity(10);
        facts.extend(place_fact(definition, checkout));
        let folder = &agent.target.directory;
        // One that names a folder works there, project or not.
        if definition.bot.project_agnostic && !folder.as_os_str().is_empty() {
            let folder = crate::ui_controls::display_path(folder);
            facts.push(Fact::new("Runs in", folder, ""));
        }
        facts.extend(opens_in(proposal).map(|place| Fact::new("Opens in", place, "")));
        let mut runs_on = agent_line(
            agent.provider,
            agent.model.as_deref(),
            agent.reasoning_effort.as_deref(),
            models,
        );
        if agent.surface == Surface::Terminal {
            runs_on.push_str(" · in a terminal");
        }
        facts.push(Fact::new("Agent", runs_on, "").by(agent.provider));
        let account = agent.account.as_ref().map_or(AUTO, |saved| {
            accounts
                .iter()
                .find(|account| account.id == *saved)
                .map_or("Saved account is unavailable", |account| {
                    account.label.as_str()
                })
        });
        facts.push(Fact::new("Account", account, ""));
        if definition.session_mode == SessionMode::Reuse {
            facts.push(Fact::new("Each run", definition.each_run(), ""));
        }
        facts.push(permissions_fact(definition));
        facts.extend(first_runs_fact(definition));
        if let Some(command) = &definition.command {
            let input = command.input.as_ref();
            facts.push(Fact::new(
                "Command",
                match input {
                    Some(input) => format!("{} · {input}", command.name),
                    None => command.name.clone(),
                },
                "A run follows its instructions as they are when it starts. They now read as below.",
            ));
        }
        // Nobody is there when it runs, so what it may do is said in full.
        if let Some(permissions) = facts.iter_mut().find(|fact| fact.name == "Permissions") {
            permissions.explain(permission_effect(
                agent.provider,
                agent.permission_mode.as_deref(),
                Meanwhile::said(
                    definition
                        .all_triggers()
                        .map(|when| Meanwhile::of(kind(when))),
                ),
            ));
        }
        let mut revealed = hides_text(definition)
            || definition.all_triggers().any(|when| match when {
                When::External { label } => label
                    .as_deref()
                    .is_some_and(|label| reveal_line(label).is_some()),
                When::Schedule(_) => reveal_line(&when_description(when, calendar)).is_some(),
                // A command's lines are `hides_text`'s to tell of.
                _ => false,
            });
        for fact in &mut facts {
            revealed |= fact.write_out();
        }
        let allows = allows(
            definition.all_triggers(),
            &folder_name(checkout),
            // Its row says so, with the command.
            false,
            &definition.prompt,
            None,
        )
        .map(|allows| crate::hidden_text::shown_line(&allows).into_owned());
        let mut triggers = trigger_rows(definition, calendar);
        triggers.iter_mut().for_each(TriggerRow::write_out);
        Self {
            triggers,
            facts,
            allows,
            revealed,
        }
    }

    /// All of it on a card, what starts it first. `fold` is asked of each
    /// [long command](super::long_commands) by its place among those.
    pub fn view<'a, Message: Clone + 'static>(
        self,
        fold: impl Fn(usize) -> Fold<Message>,
    ) -> Element<'a, Message> {
        let mut long = 0;
        let triggers = self.triggers.into_iter().map(|trigger| {
            let fold = fold(long);
            long += usize::from(trigger.is_long());
            trigger.with(Vec::new(), fold)
        });
        rows_card(
            triggers
                .chain(self.facts.into_iter().map(fact_row))
                .collect(),
        )
    }

    /// Each of its facts, as a line of text.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lines(&self) -> Vec<String> {
        self.facts.iter().map(Fact::line).collect()
    }
}

/// What starts `definition`'s bot, by its first trigger, and how many others do.
pub fn starts_by(definition: &Definition, calendar: &Calendar) -> String {
    let mut triggers = definition.all_triggers();
    let first = triggers
        .next()
        .map(|when| starts(when, calendar))
        .unwrap_or_default();
    match triggers.count() {
        0 => first,
        1 => format!("{first} · 1 more trigger"),
        more => format!("{first} · {more} more triggers"),
    }
}

/// Where the runs of a bot an agent asked for show, unless that is a channel of
/// their own or it has no project.
fn opens_in(proposal: &Proposal) -> Option<String> {
    let definition = &proposal.definition;
    Some(match &definition.agent.target.placement {
        // The project's row has the folder.
        Some(Placement::Worktree { path, .. }) if *path == definition.agent.target.directory => {
            "Its worktree's channel".to_owned()
        }
        Some(Placement::Worktree { path, .. }) => {
            format!("Worktree {}", crate::ui_controls::display_path(path))
        }
        Some(Placement::Channel(_)) => match &proposal.channel_title {
            Some(title) => format!("Channel “{title}”"),
            None => "A channel that is there already".to_owned(),
        },
        None => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::{Origin, Spec},
        automations::{DirectoryIdentity, Precheck, Schedule, SchedulePattern},
        proposals::ProposalState,
    };

    fn proposal() -> Proposal {
        let home = directories::UserDirs::new().unwrap().home_dir().to_owned();
        let project = home.join("projects/acme-api");
        let definition = Definition {
            name: "Weekday recap".into(),
            prompt: "Review only the approved project".into(),
            agent: Spec {
                provider: Provider::Codex,
                account: Some("codex/system".parse().unwrap()),
                target: Target {
                    repository: project.clone(),
                    directory: project,
                    placement: None,
                },
                surface: Surface::Chat,
                model: Some("offline".into()),
                reasoning_effort: Some("xhigh".into()),
                permission_mode: None,
            },
            when: When::Schedule(Schedule {
                timezone: "America/Vancouver".into(),
                pattern: SchedulePattern::Weekdays {
                    hour: 9,
                    minute: 30,
                },
            }),
            visibility: None,
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
            builtin: None,
            bot: Default::default(),
        };
        Proposal {
            id: Uuid::new_v4(),
            revision: 4242,
            owner: Origin::User,
            requested: definition.clone(),
            definition,
            target_identity: DirectoryIdentity {
                device: 1,
                inode: 2,
            },
            channel_title: None,
            created_ms: 1,
            state: ProposalState::Pending,
        }
    }

    fn review(proposal: &Proposal) -> RequestReview {
        let accounts = [AccountChoice {
            label: "Work account".into(),
            provider: Provider::Codex,
            id: "codex/system".parse().unwrap(),
            new_chats: false,
        }];
        // Read from New York, whose clock differs from the schedule's.
        let calendar = Calendar::new(
            "2026-12-01T12:00:00Z".parse().unwrap(),
            jiff::tz::db().get("America/New_York").unwrap(),
        );
        RequestReview::new(proposal, &accounts, &Models::default(), &calendar)
    }

    /// The review says all a run would use, in words the person knows.
    #[test]
    fn a_review_says_what_runs_without_internal_identifiers() {
        let review = review(&proposal());
        assert!(!review.revealed);
        assert_eq!(review.allows, None);
        let lines = review.lines();
        let (permissions, others): (Vec<_>, Vec<_>) = lines
            .into_iter()
            .partition(|line| line.starts_with("Permissions: "));
        assert_eq!(
            others,
            [
                "Project: ~/projects/acme-api",
                "Agent: Codex · offline · Extra high effort",
                "Account: Work account",
            ]
        );
        assert!(
            permissions[0].contains("waits for your answer"),
            "{permissions:?}"
        );
        let triggers = format!("{:?}", review.triggers);
        assert!(
            triggers.contains("Weekdays at 09:30 America/Vancouver"),
            "{triggers}"
        );
    }

    /// Where it works, what comes first and a terminal are never left out.
    #[test]
    fn a_review_leaves_nothing_out_that_a_run_would_use() {
        let mut asked = proposal();
        asked.definition.agent.account = None;
        asked.definition.agent.surface = Surface::Terminal;
        asked.definition.agent.target.directory = "/elsewhere".into();
        asked.definition.precheck = Some(Precheck {
            command: "make\u{a0}ready".into(),
            timeout_seconds: 60,
        });
        let said = review(&asked);
        assert!(said.revealed);
        assert_eq!(said.allows, None, "its row says so");
        let lines = said.lines().join("\n");
        for expected in [
            "Project: acme-api (/elsewhere)",
            "Agent: Codex · offline · Extra high effort · in a terminal",
            "Account: Auto",
            "Before each run: make\\u{a0}ready (Runs this on your computer, for up to 1 minute.)",
        ] {
            assert!(lines.contains(expected), "{expected} in {lines}");
        }
        asked.definition.session_mode = SessionMode::Reuse;
        let lines = review(&asked).lines();
        assert!(lines.contains(&"Each run: Continues the same chat".to_owned()));
        // One that isn't for a project still works in the folder it names.
        asked.definition.bot.project_agnostic = true;
        let lines = review(&asked).lines();
        assert!(lines.contains(&"Project: No project".to_owned()));
        assert!(lines.contains(&"Runs in: /elsewhere".to_owned()));
    }

    /// What an agent wrote can't pass for a row it isn't.
    #[test]
    fn a_review_writes_out_what_does_not_show() {
        let mut asked = proposal();
        asked.definition.agent.target.directory = "/fixture\nPermissions: Plan".into();
        let said = review(&asked);
        assert!(said.revealed);
        let lines = said.lines();
        assert!(
            lines.contains(&"Project: acme-api (/fixture\\u{a}Permissions: Plan)".to_owned()),
            "{lines:?}"
        );

        let mut asked = proposal();
        asked.definition.when = When::External {
            label: Some("Deploy\u{202e}".into()),
        };
        assert!(review(&asked).revealed);

        // Padding that the note speaks of is written out.
        asked.definition.when = When::External {
            label: Some("CI  nightly".into()),
        };
        let said = review(&asked);
        assert!(said.revealed);
        assert!(
            format!("{:?}", said.triggers).contains(r"CI \\u{20}nightly"),
            "{:?}",
            said.triggers
        );

        // That a command has several lines hides nothing.
        asked.definition.when = When::ShellCommand {
            command: "make ready\ntest -f ready".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        };
        assert!(!review(&asked).revealed);
    }

    #[test]
    fn a_request_says_where_its_runs_open() {
        let mut asked = proposal();
        assert_eq!(opens_in(&asked), None, "a channel of its own goes unsaid");
        asked.definition.agent.target.placement =
            Some(Placement::Channel(crate::model::ChannelId::new()));
        asked.channel_title = Some("Review queue".into());
        assert_eq!(opens_in(&asked).unwrap(), "Channel “Review queue”");
        // A saved channel's title cannot relabel a worktree.
        asked.definition.agent.target.placement = Some(Placement::Worktree {
            repository: "/fixture".into(),
            path: "/fixture/feature branch".into(),
        });
        assert_eq!(
            opens_in(&asked).unwrap(),
            "Worktree /fixture/feature branch"
        );
        asked.definition.agent.target.directory = "/fixture/feature branch".into();
        assert_eq!(opens_in(&asked).unwrap(), "Its worktree's channel");
    }

    /// The card of a request counts the triggers it doesn't name.
    #[test]
    fn a_request_is_told_by_what_starts_it() {
        let mut asked = proposal().definition;
        asked.when = When::External { label: None };
        let calendar = Calendar::now();
        assert_eq!(
            starts_by(&asked, &calendar),
            "When a script or the CLI starts it"
        );
        asked.bot.extra_triggers = vec![When::External {
            label: Some("Deploy".into()),
        }];
        assert_eq!(
            starts_by(&asked, &calendar),
            "When a script or the CLI starts it · 1 more trigger"
        );
    }
}
