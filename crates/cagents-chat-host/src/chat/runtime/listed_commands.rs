//! Keeps the commands a provider lists for the next new chat like this one,
//! which has no provider to ask yet (see [`chat::draft_commands`]).

use super::super::protocol::{ProcessSpec, TransportSpec};
use crate::{
    agent::Provider,
    chat::{Launch, Skill, SlashCommand, draft_commands::Store},
    model::LaunchRecipe,
};
use std::hash::{DefaultHasher, Hash, Hasher};

/// One conversation's part in that record.
pub(super) struct ListedCommands {
    keeps: Option<(Store, Launch)>,
    /// What was kept last. A provider can list the same again every turn.
    last: Option<u64>,
}

impl ListedCommands {
    pub(super) fn of(provider: Option<Provider>, spec: &ProcessSpec) -> Self {
        // Tests share this computer's cache with each other.
        let store = if cfg!(test) {
            None
        } else {
            Store::installation()
        };
        Self::kept_in(store, provider, spec)
    }

    fn kept_in(store: Option<Store>, provider: Option<Provider>, spec: &ProcessSpec) -> Self {
        // cagents itself lists the command Codex has.
        let lists = provider.filter(|provider| {
            *provider != Provider::Codex && !matches!(spec.transport, TransportSpec::History)
        });
        let launch = lists.map(|provider| Launch {
            provider,
            recipe: LaunchRecipe {
                program: spec.program.clone(),
                arguments: spec.arguments.clone(),
                working_directory: spec.working_directory.clone(),
                environment: spec.environment.clone(),
                unset_environment: spec.unset_environment.clone(),
            },
            session_id: None,
            draft_model: None,
        });
        Self {
            keeps: store.zip(launch),
            last: None,
        }
    }

    /// Keeps a list that differs from the last one, away from the
    /// conversation: it reads and writes the disk.
    pub(super) fn observe(&mut self, commands: &[SlashCommand], skills: &[Skill]) {
        let Some((store, launch)) = &self.keeps else {
            return;
        };
        // An agent that is still starting lists nothing yet.
        if commands.is_empty() && skills.is_empty() {
            return;
        }
        let listed = digest(commands, skills);
        if self.last.replace(listed) == Some(listed) {
            return;
        }
        let (store, launch) = (store.clone(), launch.clone());
        let (commands, skills) = (commands.to_vec(), skills.to_vec());
        let listed_at = crate::chat::now_ms().unwrap_or_default();
        let started = std::thread::Builder::new()
            .name("chat-commands".into())
            .spawn(move || {
                if let Err(error) = store.keep(&launch, &commands, &skills, listed_at) {
                    tracing::debug!(%error, "a chat's commands could not be kept for the next");
                }
            });
        if let Err(error) = started {
            tracing::debug!(%error, "a chat's commands could not be kept for the next");
        }
    }
}

fn digest(commands: &[SlashCommand], skills: &[Skill]) -> u64 {
    let mut hasher = DefaultHasher::new();
    commands.len().hash(&mut hasher);
    for command in commands {
        (&command.name, &command.description).hash(&mut hasher);
    }
    for skill in skills {
        (&skill.invocation, &skill.description).hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::draft_commands::Place;
    use std::time::{Duration, Instant};

    fn command(name: &str) -> SlashCommand {
        SlashCommand {
            name: name.into(),
            description: format!("Does {name}"),
        }
    }

    #[test]
    fn a_running_chat_leaves_its_commands_for_the_next_one_there() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let store = Store::at(&root.join("cache"));
        let recipe = LaunchRecipe {
            program: "agy".into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: [("HOME".into(), root.join("home").display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let spec = ProcessSpec::from(&recipe);
        let place = Place::of(&Launch {
            provider: Provider::Antigravity,
            recipe,
            session_id: None,
            draft_model: None,
        })
        .unwrap();
        let mut listed =
            ListedCommands::kept_in(Some(store.clone()), Some(Provider::Antigravity), &spec);
        listed.observe(&[], &[]);
        assert!(listed.last.is_none(), "nothing listed is not a list");
        for name in ["teamwork", "newest"] {
            listed.observe(&[command(name)], &[]);
            let deadline = Instant::now() + Duration::from_secs(30);
            while store.offered(&place) != [command(name)] {
                assert!(Instant::now() < deadline, "/{name} was never kept");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let mut history = spec;
        history.transport = TransportSpec::History;
        assert!(
            ListedCommands::kept_in(Some(store), Some(Provider::Antigravity), &history)
                .keeps
                .is_none()
        );
    }
}
