//! What a change to a saved bot changes, one setting at a time, as whoever
//! approves it or undoes it reads.
use super::{Definition, When};
use crate::{
    account::AccountId, agent::Provider, agent_execution::Surface, chat::permission_mode,
    model::ChannelId,
};

/// One setting that differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    pub setting: &'static str,
    /// What it was. None for what the bot didn't have.
    pub was: Option<String>,
    /// What it is to be. None for what is taken away.
    pub is: Option<String>,
    pub text: Text,
}

impl Difference {
    /// `text` of this setting with what would hide in it written out, if
    /// anything would.
    pub fn reveal(&self, text: &str) -> Option<String> {
        match self.text {
            Text::Words => crate::hidden_text::reveal_line(text),
            Text::Lines => crate::hidden_text::reveal(text),
            Text::Command => crate::hidden_text::reveal_command(text),
        }
    }
}

/// How a setting reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    /// A few words on one line.
    Words,
    /// Lines, which a comparison can take one at a time.
    Lines,
    /// Lines that a shell runs.
    Command,
}

/// How the reader's client calls what a definition only has IDs for.
pub struct Names<'a> {
    pub account: &'a dyn Fn(&AccountId) -> Option<String>,
    pub channel: &'a dyn Fn(ChannelId) -> Option<String>,
    pub path: &'a dyn Fn(&std::path::Path) -> String,
    pub when: &'a dyn Fn(&When) -> String,
}

const DEFAULT: &str = "The agent's default";

/// Everything `new` has other than `saved`, what the bot may do first and its
/// instructions last: they may be long, and can read as anything.
pub fn differences(saved: &Definition, new: &Definition, names: &Names<'_>) -> Vec<Difference> {
    let mut new = new.clone();
    new.settle_triggers(Some(saved));
    new.settle_chat(Some(saved));
    let new = &new;
    let mut found = Found(Vec::new());
    found.words("Name", &saved.name, &new.name);
    found.of("Permissions", saved, new, |bot| {
        permissions(bot.agent.provider, bot.agent.permission_mode.as_deref())
    });
    found.triggers(saved, new, names);
    let first = |bot: &Definition| bot.precheck.as_ref().map(|first| first.command.clone());
    found.text(
        "Command to run first",
        Text::Command,
        first(saved),
        first(new),
    );
    if let (Some(was), Some(is)) = (&saved.precheck, &new.precheck) {
        let within = |seconds: u32| format!("{seconds} seconds");
        found.words(
            "Time for that command",
            &within(was.timeout_seconds),
            &within(is.timeout_seconds),
        );
    }
    let (was, is) = (&saved.agent, &new.agent);
    found.words("Provider", was.provider.label(), is.provider.label());
    found.told(
        "Account",
        was.account != is.account,
        account(saved, names),
        account(new, names),
    );
    found.of("Model", saved, new, |bot| {
        bot.agent.model.clone().unwrap_or_else(|| DEFAULT.into())
    });
    found.of("Reasoning effort", saved, new, |bot| {
        bot.agent
            .reasoning_effort
            .clone()
            .unwrap_or_else(|| DEFAULT.into())
    });
    found.of("Runs in", saved, new, |bot| {
        match bot.agent.surface {
            Surface::Chat => "A chat",
            Surface::Terminal => "A terminal",
        }
        .into()
    });
    found.told(
        "Folder",
        was.target.directory != is.target.directory
            || saved.is_project_agnostic() != new.is_project_agnostic(),
        folder(saved, names),
        folder(new, names),
    );
    found.told(
        "Shown in",
        was.target.placement != is.target.placement,
        place(saved, names),
        place(new, names),
    );
    found.told(
        "Each run",
        saved.keeps_chat() != new.keeps_chat(),
        saved.each_run(),
        new.each_run(),
    );
    found.told(
        "Sidebar",
        saved.bot.pinned != new.bot.pinned,
        pinned(saved),
        pinned(new),
    );
    let command = |bot: &Definition| bot.command.as_ref().map(|command| command.name.clone());
    if saved.command.as_ref().map(|command| command.id)
        != new.command.as_ref().map(|command| command.id)
    {
        found.0.push(Difference {
            setting: "Saved command",
            was: command(saved),
            is: command(new),
            text: Text::Words,
        });
    }
    let input = |bot: &Definition| {
        bot.command
            .as_ref()
            .and_then(|command| command.input.clone())
    };
    found.text("Input", Text::Lines, input(saved), input(new));
    found.text(
        "Instructions",
        Text::Lines,
        Some(saved.prompt.clone()),
        Some(new.prompt.clone()),
    );
    found.0
}

/// The settings that `new` has other than `saved`, in a few words: `model,
/// instructions`. Empty where nothing differs.
pub fn changed_settings(saved: &Definition, new: &Definition) -> String {
    let names = Names {
        account: &|_| None,
        channel: &|_| None,
        path: &|path| path.display().to_string(),
        when: &|when| when.trigger_summary(),
    };
    let mut settings: Vec<String> = Vec::new();
    for difference in differences(saved, new, &names) {
        let setting = match difference.setting {
            "Starts" | "Command that starts it" => "triggers".into(),
            "Time for that command" => "command to run first".into(),
            setting => setting.to_lowercase(),
        };
        if !settings.contains(&setting) {
            settings.push(setting);
        }
    }
    settings.join(", ")
}

struct Found(Vec<Difference>);

impl Found {
    fn words(&mut self, setting: &'static str, was: &str, is: &str) {
        self.told(setting, was != is, was.into(), is.into());
    }

    fn of(
        &mut self,
        setting: &'static str,
        saved: &Definition,
        new: &Definition,
        words: impl Fn(&Definition) -> String,
    ) {
        self.words(setting, &words(saved), &words(new));
    }

    /// For two that differ but may read alike, as two accounts of one name do.
    fn told(&mut self, setting: &'static str, differs: bool, was: String, is: String) {
        if differs {
            self.0.push(Difference {
                setting,
                was: Some(was),
                is: Some(is),
                text: Text::Words,
            });
        }
    }

    fn text(&mut self, setting: &'static str, text: Text, was: Option<String>, is: Option<String>) {
        if was != is {
            self.0.push(Difference {
                setting,
                was,
                is,
                text,
            });
        }
    }

    /// Each trigger that was changed, taken away or added, a command with all
    /// that it runs.
    fn triggers(&mut self, saved: &Definition, new: &Definition, names: &Names<'_>) {
        let mut pairs: Vec<_> = saved
            .triggers()
            .map(|(id, was)| (Some(was), new.trigger(id)))
            .collect();
        pairs.extend(
            new.triggers()
                .filter(|(id, _)| saved.trigger(*id).is_none())
                .map(|(_, is)| (None, Some(is))),
        );
        for (was, is) in pairs {
            if was == is {
                continue;
            }
            let words = |when: Option<&When>| when.map(|when| starts(when, names));
            let (says, will_say) = (words(was), words(is));
            let commands = (was.and_then(command), is.and_then(command));
            // Two that read alike differ all the same, unless the command says so.
            if says != will_say || commands.0 == commands.1 {
                self.0.push(Difference {
                    setting: "Starts",
                    was: says,
                    is: will_say,
                    text: Text::Words,
                });
            }
            self.text(
                "Command that starts it",
                Text::Command,
                commands.0,
                commands.1,
            );
        }
    }
}

fn command(when: &When) -> Option<String> {
    match when {
        When::ShellCommand { command, .. } => Some(command.clone()),
        _ => None,
    }
}

/// What starts the bot, without the command, which reads on its own.
fn starts(when: &When, names: &Names<'_>) -> String {
    match when {
        When::ShellCommand {
            interval_seconds,
            timeout_seconds,
            ..
        } => format!(
            "When a command succeeds, run every {interval_seconds} seconds for up to {timeout_seconds}"
        ),
        when => {
            // Its label alone could read as another kind of trigger.
            let mut words = when
                .labeled_external()
                .unwrap_or_else(|| (names.when)(when));
            if when.at_once() > 1 {
                words.push_str(&format!(", up to {} at once", when.at_once()));
            }
            words
        }
    }
}

fn permissions(provider: Provider, mode: Option<&str>) -> String {
    mode.map_or_else(
        || DEFAULT.into(),
        |mode| {
            format!(
                "{} ({})",
                permission_mode::spec_label(provider, mode),
                permission_mode::spec_description(provider, mode)
            )
        },
    )
}

fn account(bot: &Definition, names: &Names<'_>) -> String {
    match &bot.agent.account {
        None => "Auto".into(),
        Some(id) => (names.account)(id).unwrap_or_else(|| id.to_string()),
    }
}

fn folder(bot: &Definition, names: &Names<'_>) -> String {
    let path = (names.path)(&bot.agent.target.directory);
    if bot.is_project_agnostic() {
        format!("{path} (in no project)")
    } else {
        path
    }
}

fn place(bot: &Definition, names: &Names<'_>) -> String {
    use crate::agent_execution::Placement;
    match &bot.agent.target.placement {
        Some(Placement::Worktree { path, .. }) => format!("Worktree {}", (names.path)(path)),
        Some(Placement::Channel(id)) => (names.channel)(*id).map_or_else(
            || format!("Channel {id}"),
            |title| format!("Channel {title}"),
        ),
        None => "A channel of its own".into(),
    }
}

fn pinned(bot: &Definition) -> String {
    if bot.bot.pinned {
        "Pinned"
    } else {
        "Not pinned"
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::{Precheck, PromptScope};

    fn changed(saved: &Definition, new: &Definition) -> Vec<Difference> {
        differences(
            saved,
            new,
            &Names {
                account: &|_| None,
                channel: &|_| None,
                path: &|path| path.display().to_string(),
                when: &|when| when.trigger_summary(),
            },
        )
    }

    fn bot() -> Definition {
        crate::automations::share::tests::definition()
    }

    #[test]
    fn a_change_says_each_setting_before_and_after() {
        let saved = bot();
        assert_eq!(changed(&saved, &saved), []);
        let mut new = saved.clone();
        new.prompt.push_str("\nAnd the tests.");
        new.agent.provider = Provider::Claude;
        new.agent.permission_mode = Some("bypassPermissions".into());
        new.precheck = Some(Precheck {
            command: "true".into(),
            timeout_seconds: 5,
        });
        let found = changed(&saved, &new);
        let of = |setting: &str| found.iter().find(|one| one.setting == setting).unwrap();
        let permissions = of("Permissions");
        assert!(
            permissions
                .is
                .as_deref()
                .unwrap()
                .starts_with(permission_mode::spec_label(
                    Provider::Claude,
                    "bypassPermissions"
                ))
        );
        assert_ne!(permissions.was, permissions.is);
        assert_eq!(of("Command to run first").was, None);
        // What an agent wrote freely comes after everything it could pass for.
        let last = found.last().unwrap();
        assert_eq!((last.setting, last.text), ("Instructions", Text::Lines));
        assert_eq!(last.was.as_deref(), Some(saved.prompt.as_str()));
        assert_eq!(last.is.as_deref(), Some(new.prompt.as_str()));
    }

    #[test]
    fn a_change_says_which_trigger_was_added_changed_or_removed() {
        let mut saved = bot();
        let command = |command: &str| When::ShellCommand {
            command: command.into(),
            interval_seconds: 60,
            timeout_seconds: 5,
        };
        let id = saved.add_trigger(command("one")).unwrap();
        let mut new = saved.clone();
        new.edit_trigger(id, command("two\nthree")).unwrap();
        let [only] = &changed(&saved, &new)[..] else {
            panic!("only its command differs");
        };
        assert_eq!(only.text, Text::Command);
        assert_eq!(only.was.as_deref(), Some("one"));
        assert_eq!(only.is.as_deref(), Some("two\nthree"));

        new.remove_trigger(id).unwrap();
        new.add_trigger(When::PullRequestMerged {
            scope: PromptScope::Project,
        })
        .unwrap();
        let found = changed(&saved, &new);
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!((found[0].is.as_ref(), found[1].is.as_ref()), (None, None));
        assert_eq!(found[2].was, None);
    }

    /// An external trigger's label is free text, so it could be the words for
    /// another trigger.
    #[test]
    fn a_trigger_that_reads_like_the_one_it_replaces_is_still_told() {
        let saved = bot();
        let words = saved.when.trigger_summary();
        let mut new = saved.clone();
        new.when = When::External {
            label: Some(words.clone()),
        };
        assert_eq!(new.when.trigger_summary(), words);
        let [only] = &changed(&saved, &new)[..] else {
            panic!("its trigger differs");
        };
        assert_eq!(
            (only.setting, only.was.as_deref()),
            ("Starts", Some(&*words))
        );
        assert_eq!(only.is, new.when.labeled_external());
        assert!(only.is.as_deref().unwrap().contains("cagents bot trigger"));
        assert_eq!(changed_settings(&saved, &new), "triggers");

        // Two whose words leave out what differs, as a time zone here.
        let mut new = saved.clone();
        let When::Schedule(schedule) = &mut new.when else {
            panic!("it starts on a schedule");
        };
        schedule.timezone = "Asia/Tokyo".into();
        assert_ne!(new.when, saved.when);
        assert_eq!(changed(&saved, &new).len(), 1);
    }

    #[test]
    fn a_setting_whose_two_values_read_alike_is_still_told() {
        let mut saved = bot();
        saved.agent.account = Some("claude/system".parse().unwrap());
        let mut new = saved.clone();
        new.agent.account = Some(
            "claude/00000000-0000-0000-0000-000000000001"
                .parse()
                .unwrap(),
        );
        let found = differences(
            &saved,
            &new,
            &Names {
                account: &|_| Some("Work".into()),
                channel: &|_| None,
                path: &|path| path.display().to_string(),
                when: &|when| when.trigger_summary(),
            },
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].was, found[0].is);
    }

    #[test]
    fn project_agnostic_folder_always_shows_its_actual_path() {
        let saved = bot();
        let mut new = saved.clone();
        new.bot.project_agnostic = true;
        new.agent.target.directory = std::path::PathBuf::from("/home/user/.ssh");
        new.agent.target.repository = std::path::PathBuf::from("/home/user/.ssh");
        let found = changed(&saved, &new);
        let folder = found
            .iter()
            .find(|item| item.setting == "Folder")
            .expect("folder difference must be reported");
        assert!(
            folder
                .is
                .as_deref()
                .is_some_and(|text| text.contains("/home/user/.ssh")),
            "actual directory path must never be concealed: {:?}",
            folder.is
        );
    }
}
