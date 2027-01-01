//! The slash commands the composer offers before a conversation starts.
//!
//! Only a running provider lists its commands, so what each last listed is
//! kept here, on the computer it ran on, by account and folder: a new chat in
//! the same folder offers what the last one there did. A folder no chat has
//! run in offers what the account's last chat did elsewhere, less what may
//! have been that folder's own. An account that has run none offers the short
//! list of its provider's own commands below.
//!
//! A skill the provider listed that isn't on disk where cagents looks, such as
//! a plugin's, is kept as a skill, for that folder alone.
//!
//! What is offered is only ever a guess at what the conversation will take.
//! The provider's own list replaces it as the conversation starts, and that
//! list decides how the first message is sent.

use super::{Launch, Skill, SlashCommand};
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const DIRECTORY: &str = "chat-commands";
const VERSION: u32 = 1;
/// The most commands kept or offered, and the most skills.
const MAX_COMMANDS: usize = 512;
/// The longest description kept, in characters.
#[cfg(feature = "host")]
const MAX_DESCRIPTION: usize = 1024;
/// A record larger than this is not one cagents wrote.
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// How many records are kept. The oldest goes first.
#[cfg(feature = "host")]
const MAX_RECORDS: usize = 256;

/// Whose commands these are: one provider's, for one account, in one folder.
/// It names no more of a launch than that, since a window asks another
/// computer by it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    pub provider: Provider,
    /// Where the account keeps its own skills and settings.
    pub account: PathBuf,
    pub folder: PathBuf,
}

impl Place {
    /// Where a conversation launched as `launch` runs, or `None` for one that
    /// takes no slash commands or whose account isn't known.
    pub fn of(launch: &Launch) -> Option<Self> {
        let provider = launch.provider;
        let mut recipe = launch.recipe.clone();
        if provider == Provider::Claude
            && recipe
                .arguments
                .iter()
                .any(|argument| argument == "--disable-slash-commands" || argument == "--bare")
        {
            return None;
        }
        // Oh My Pi keeps its settings there only if the folder exists, which
        // a window can't see of another computer.
        recipe.environment.remove("XDG_CONFIG_HOME");
        Some(Self {
            provider,
            account: provider.authored_content_root(&recipe)?,
            folder: recipe.working_directory,
        })
    }

    fn record(&self, folder: Option<&Path>) -> String {
        use std::os::unix::ffi::OsStrExt;
        // A path holds no NUL, so no two places read as one.
        let mut key = self.provider.executable().as_bytes().to_vec();
        for path in [Some(self.account.as_path()), folder].into_iter().flatten() {
            key.push(0);
            key.extend_from_slice(path.as_os_str().as_bytes());
        }
        format!("{}.json", crate::digest::sha256_hex(key))
    }
}

/// A question to a device: what a new chat there offers.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Request(pub Place);

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: crate::terminal_ipc::capabilities::Capability =
        crate::terminal_ipc::capabilities::Capability::DeviceDraftCommands;
    type Reply = Offered;
}

/// What a new chat can begin with besides the skills found on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offered {
    pub commands: Vec<SlashCommand>,
    /// Skills the provider listed that [`super::skills::discover`] doesn't
    /// find.
    pub skills: Vec<Skill>,
    /// Whether the provider listed these for this account in this very
    /// folder. Otherwise it may have other skills there. A list that couldn't
    /// be read on a linked device counts as none.
    pub here: bool,
}

impl Offered {
    /// Every skill a new chat can name, `found` on disk or kept here. What
    /// is on disk now is described there.
    pub fn skills_with(self, mut found: Vec<Skill>) -> Vec<Skill> {
        let kept = self
            .skills
            .into_iter()
            .filter(|kept| found.iter().all(|found| found.name != kept.name))
            .collect::<Vec<_>>();
        found.extend(kept);
        found
    }
}

/// What a provider listed the last time it ran.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    /// Unix milliseconds.
    listed_at: u64,
    /// The CLI that listed them, as [`crate::account::probe`] tells one
    /// installed version from the next.
    program: Option<String>,
    /// The account they were listed for, whose removal ends the record.
    provider: Provider,
    account: PathBuf,
    offered: Offered,
}

/// The records of one installation.
#[derive(Clone, Debug)]
pub struct Store {
    directory: PathBuf,
}

impl Store {
    pub fn installation() -> Option<Self> {
        Some(Self::at(crate::instance::project_dirs()?.cache_dir()))
    }

    /// The store in the cache directory `cache`.
    pub fn at(cache: &Path) -> Self {
        Self {
            directory: cache.join(DIRECTORY),
        }
    }

    fn read(&self, name: &str) -> Option<Record> {
        use std::io::Read;
        let file =
            crate::secure_file::open_existing_private_file_readonly(&self.directory.join(name))
                .ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
        serde_json::from_slice::<Record>(&bytes)
            .ok()
            .filter(|record| record.version == VERSION)
    }

    /// What a new chat at `place` offers, without what a first message can't
    /// use.
    pub fn offered(&self, place: &Place) -> Offered {
        let here = self.read(&place.record(Some(&place.folder)));
        let elsewhere = self.read(&place.record(None));
        let last = match (here, elsewhere) {
            // The CLI has been replaced since a chat last ran here, and has
            // listed what it takes now elsewhere.
            (Some(here), Some(elsewhere))
                if elsewhere.program != here.program && elsewhere.listed_at > here.listed_at =>
            {
                Some(elsewhere)
            }
            (here, elsewhere) => here.or(elsewhere),
        };
        let mut offered = last.map_or_else(
            || Offered {
                commands: own(place.provider),
                ..Offered::default()
            },
            |record| record.offered,
        );
        offered
            .commands
            .retain(|command| !unusable_first(place.provider, &command.name));
        offered.commands.truncate(MAX_COMMANDS);
        offered.skills.truncate(MAX_COMMANDS);
        offered
    }

    /// Keeps what the provider of a conversation launched as `launch` listed
    /// at `listed_at`, in Unix milliseconds, unless a later list is kept.
    /// It reads the skills on disk too, so that a new chat, which lists those
    /// for itself, goes on offering only those there still are.
    #[cfg(feature = "host")]
    pub fn keep(
        &self,
        launch: &Launch,
        commands: &[SlashCommand],
        skills: &[Skill],
        listed_at: u64,
    ) -> std::io::Result<()> {
        let provider = launch.provider;
        // cagents itself lists Codex's one command.
        if provider == Provider::Codex || (commands.is_empty() && skills.is_empty()) {
            return Ok(());
        }
        let Some(place) = Place::of(launch) else {
            return Ok(());
        };
        // Muse's CLI lists its skills without a conversation.
        let (found, skills) = if provider == Provider::Muse {
            (Vec::new(), &[][..])
        } else {
            (super::skills::discover(launch), skills)
        };
        let on_disk = |name: &str| found.iter().any(|found| found.name == name);
        let here = Offered {
            commands: commands.iter().take(MAX_COMMANDS).map(kept).collect(),
            skills: skills
                .iter()
                .filter(|skill| !on_disk(&skill.name))
                .take(MAX_COMMANDS)
                .map(|skill| Skill {
                    description: shortened(&skill.description),
                    ..skill.clone()
                })
                .collect(),
            here: true,
        };
        let known = own(provider);
        let anywhere = Offered {
            commands: here
                .commands
                .iter()
                .filter(|command| match provider {
                    // Its list doesn't tell a project's commands from its own.
                    Provider::Omp => known.iter().any(|own| own.name == command.name),
                    // A plugin or a server may be one project's, and a Claude
                    // Code too old to mark its own lists a project's alike.
                    _ => {
                        !command.name.contains(':')
                            && !command.name.starts_with("mcp__")
                            && !on_disk(&command.name)
                    }
                })
                .cloned()
                .collect(),
            // Any other may be this folder's.
            skills: here
                .skills
                .iter()
                .filter(|skill| on_every_account(provider, &skill.name))
                .cloned()
                .collect(),
            here: false,
        };
        let program = crate::account::probe::installed_program(
            provider,
            launch.recipe.environment.get("PATH").map(String::as_str),
        );
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = crate::instance::owned_lock(&self.directory.join("lock"), libc::LOCK_EX)?;
        for (name, offered) in [
            (place.record(Some(&place.folder)), here),
            (place.record(None), anywhere),
        ] {
            // One dated ahead of the clock was kept before the clock was set
            // back, and is no later than this.
            if self.read(&name).is_some_and(|kept| {
                kept.listed_at > listed_at
                    && super::now_ms().is_some_and(|now| kept.listed_at <= now)
            }) {
                continue;
            }
            let record = serde_json::to_vec(&Record {
                version: VERSION,
                listed_at,
                program: program.clone(),
                provider,
                account: place.account.clone(),
                offered,
            })?;
            crate::secure_file::replace_private_file(&self.directory.join(name), &record)?;
        }
        self.forget_oldest()
    }

    /// Drops what was listed for `provider`'s account at `home`.
    #[cfg(feature = "host")]
    pub fn forget(&self, provider: Provider, home: &Path) -> std::io::Result<()> {
        let records = match std::fs::read_dir(&self.directory) {
            Ok(records) => records,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let _lock = crate::instance::owned_lock(&self.directory.join("lock"), libc::LOCK_EX)?;
        for entry in records.flatten() {
            let name = entry.file_name();
            // Antigravity keeps its own in a folder of the account's.
            if name.to_str().is_some_and(|name| {
                name.ends_with(".json")
                    && self.read(name).is_some_and(|record| {
                        record.provider == provider && record.account.starts_with(home)
                    })
            }) {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    #[cfg(feature = "host")]
    fn forget_oldest(&self) -> std::io::Result<()> {
        let mut records = Vec::new();
        for entry in std::fs::read_dir(&self.directory)?.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
                && let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified())
            {
                records.push((modified, path));
            }
        }
        records.sort_unstable();
        let extra = records.len().saturating_sub(MAX_RECORDS);
        for (_, path) in records.into_iter().take(extra) {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// `command` as it is kept and named to a composer.
#[cfg(feature = "host")]
fn kept(command: &SlashCommand) -> SlashCommand {
    SlashCommand {
        name: command.name.trim_start_matches('/').to_owned(),
        description: shortened(&command.description),
    }
}

#[cfg(feature = "host")]
fn shortened(description: &str) -> String {
    description.chars().take(MAX_DESCRIPTION).collect()
}

/// Whether the skill `name` comes with `provider`'s CLI, so that every account
/// has it wherever it runs.
pub fn on_every_account(provider: Provider, name: &str) -> bool {
    // Antigravity lists these among a person's skills.
    provider == Provider::Antigravity
        && ["agy-customizations", "antigravity-guide", "swarm"].contains(&name)
}

/// Whether a first message has no use for `provider`'s command `name`: it works
/// on a conversation there already is, or only in the provider's own terminal.
fn unusable_first(provider: Provider, name: &str) -> bool {
    let unusable: &[&str] = match provider {
        Provider::Claude => &[
            "compact",
            "clear",
            "recap",
            // Removed, and answered only with that.
            "agents",
            // For sessions its servers start.
            "__remote-workflow",
            "workflow-launch-exec",
            // 2.1.354 says these are its terminal's, but only once the first
            // message is there.
            "color",
            "doctor",
            "focus",
            "reload-plugins",
        ],
        Provider::Antigravity => &["compact", "learn"],
        Provider::Omp => &[
            "compact", "shake", "handoff", "retry", "dump", "export", "share", "fresh",
        ],
        Provider::Muse | Provider::OpenCode => &["compact"],
        Provider::Vibe => &["compact", "log", "retry"],
        Provider::Codex => &[],
    };
    unusable
        .iter()
        .any(|unusable| name.eq_ignore_ascii_case(unusable))
}

/// `provider`'s own commands, for an account that hasn't listed any yet, as
/// its CLI described them.
fn own(provider: Provider) -> Vec<SlashCommand> {
    let own: &[(&str, &str)] = match provider {
        // Recorded from 2.1.354.
        Provider::Claude => &[
            (
                "goal",
                "Set a goal — keep working until the condition is met",
            ),
            (
                "usage",
                "Show session cost, plan usage, and what's contributing to your limits",
            ),
            (
                "code-review",
                "Review the current diff, or a PR number/branch/path target, for correctness bugs",
            ),
            ("context", "Show current context usage"),
            (
                "loop",
                "Run a prompt or slash command on a recurring interval (e.g. /loop 5m /foo)",
            ),
            (
                "deep-research",
                "Deep research harness — fan-out web searches, fetch sources, adversarially verify claims, synthesize a cited report",
            ),
            (
                "verify",
                "Verify that a code change actually does what it's supposed to by exercising it end-to-end and observing behavior",
            ),
            (
                "debug",
                "Enable debug logging for this session and help diagnose issues",
            ),
            (
                "simplify",
                "Review the changed code for reuse, simplification, efficiency, and altitude cleanups, then apply the fixes",
            ),
            (
                "batch",
                "Research and plan a large-scale change, then execute it in parallel across 5–30 isolated worktree agents that each open a PR",
            ),
            (
                "fewer-permission-prompts",
                "Scan your transcripts for common read-only Bash and MCP tool calls, then add a prioritized allowlist to project .claude/settings.json",
            ),
            (
                "init",
                "Initialize a new CLAUDE.md file with codebase documentation",
            ),
            (
                "security-review",
                "Complete a security review of the pending changes on the current branch",
            ),
            (
                "insights",
                "Generate a report analyzing your Claude Code sessions",
            ),
            (
                "team-onboarding",
                "Help teammates ramp on Claude Code with a guide from your usage",
            ),
        ],
        // Recorded from 1.6.4.
        Provider::Antigravity => &[
            (
                "goal",
                "Run until the specified goal is completely finished.",
            ),
            (
                "schedule",
                "Run an instruction on a recurring schedule or as a one-time timer.",
            ),
            ("browser", "Invoke a browser agent for web tasks."),
            ("plan", "Plan carefully before executing a task."),
            ("grill-me", "Interview me to align on a plan."),
            (
                "teamwork",
                "Invoke a team of agents to autonomously tackle large projects.",
            ),
            (
                "boost",
                "Invoke the Boost multi-agent orchestrator for complex tasks.",
            ),
            ("usage", "Show session token usage and account quota"),
        ],
        // Recorded from 18.2.9.
        Provider::Omp => &[
            (
                "security",
                "Plan, run, inspect, import, and compare OMP-native security scans",
            ),
            ("model", "Show current model selection"),
            ("switch", "Switch model for this session only"),
            ("fast", "Toggle fast mode"),
            ("skillful", "Toggle skill listing"),
            ("extended-context", "Toggle extended context"),
            ("computer", "Toggle computer use"),
            ("prewalk", "Arm or restart prewalk"),
            ("advisor", "Toggle advisor"),
            (
                "browser",
                "Toggle browser eval-prelude headless vs visible mode",
            ),
            ("todo", "Manage todos"),
            ("session", "Show or configure the current session"),
            ("jobs", "Show background jobs"),
            ("usage", "Show token usage"),
            ("changelog", "Show changelog"),
            ("tools", "Show available tools"),
            ("context", "Show context usage"),
            ("mcp", "Manage MCP servers"),
            ("ssh", "Manage SSH connections"),
            ("memory", "Manage memory"),
            ("add-dir", "Add a workspace directory to this session"),
            (
                "remove-dir",
                "Remove a workspace directory from this session",
            ),
            ("dirs", "List this session's workspace directories"),
            ("marketplace", "Manage plugins from marketplaces"),
            ("plugins", "Manage plugins"),
            ("reload-plugins", "Reload all plugins"),
            ("force", "Force next turn to use a specific tool"),
            (
                "autoresearch",
                "Toggle builtin autoresearch mode, or pass off / clear, or a goal message.",
            ),
            (
                "green",
                "Generate a prompt to iterate on CI failures until the branch is green",
            ),
            ("review", "Launch interactive code review"),
            ("init", "Generate AGENTS.md for current codebase"),
        ],
        Provider::Codex => return vec![codex_goal()],
        // The one it is known to list summarizes a conversation.
        Provider::Muse | Provider::OpenCode | Provider::Vibe => &[],
    };
    own.iter()
        .map(|(name, description)| SlashCommand {
            name: (*name).into(),
            description: (*description).into(),
        })
        .collect()
}

/// The one slash command a Codex chat takes, which cagents carries out.
pub fn codex_goal() -> SlashCommand {
    SlashCommand {
        name: super::GOAL_COMMAND.into(),
        description: "Give Codex a goal to keep working on; also pause, resume, clear".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LaunchRecipe;

    fn launch(provider: Provider, home: &Path, folder: &Path) -> Launch {
        Launch {
            provider,
            recipe: LaunchRecipe {
                program: provider.executable().into(),
                arguments: Vec::new(),
                working_directory: folder.into(),
                environment: [
                    ("HOME".into(), home.display().to_string()),
                    ("PATH".into(), home.join("bin").display().to_string()),
                ]
                .into(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        }
    }

    fn names(offered: &Offered) -> Vec<&str> {
        offered
            .commands
            .iter()
            .map(|command| command.name.as_str())
            .collect()
    }

    #[test]
    fn an_account_that_has_run_nothing_offers_its_providers_own_commands() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        for (provider, listed) in [
            (Provider::Claude, Some("code-review")),
            (Provider::Codex, Some("goal")),
            (Provider::Antigravity, Some("teamwork")),
            (Provider::Omp, Some("review")),
            (Provider::Muse, None),
        ] {
            let place = Place::of(&launch(provider, root.path(), root.path())).unwrap();
            let offered = store.offered(&place);
            assert_eq!(
                offered.commands.is_empty(),
                listed.is_none(),
                "{provider:?}"
            );
            if let Some(listed) = listed {
                assert!(names(&offered).contains(&listed), "{provider:?}");
            }
            assert!(
                offered.commands.iter().all(|command| {
                    !command.description.is_empty() && !unusable_first(provider, &command.name)
                }),
                "{provider:?}"
            );
        }
    }

    #[test]
    fn a_launch_without_slash_commands_offers_none() {
        let mut launch = launch(Provider::Claude, Path::new("/home"), Path::new("/project"));
        assert!(Place::of(&launch).is_some());
        launch.recipe.arguments = vec!["--disable-slash-commands".into()];
        assert_eq!(Place::of(&launch), None);
    }

    /// A window can't see whether another computer has the folder.
    #[test]
    fn a_place_reads_the_same_from_another_computer() {
        let root = tempfile::tempdir().unwrap();
        let mut there = launch(Provider::Omp, root.path(), root.path());
        let place = Place::of(&there);
        std::fs::create_dir_all(root.path().join("config/omp")).unwrap();
        there.recipe.environment.insert(
            "XDG_CONFIG_HOME".into(),
            root.path().join("config").display().to_string(),
        );
        assert_eq!(Place::of(&there), place);
    }

    #[cfg(feature = "host")]
    mod kept {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const PROVIDERS: [Provider; 5] = [
            Provider::Claude,
            Provider::Codex,
            Provider::Antigravity,
            Provider::Omp,
            Provider::Muse,
        ];

        fn now() -> u64 {
            crate::chat::now_ms().unwrap()
        }

        fn command(name: &str) -> SlashCommand {
            SlashCommand {
                name: name.into(),
                description: format!("Does {name}"),
            }
        }

        fn skill(name: &str) -> Skill {
            Skill {
                name: name.into(),
                description: format!("Does {name}"),
                invocation: format!("/{name}"),
            }
        }

        fn install(provider: Provider, home: &Path, version: &str) {
            let program = home.join("bin").join(provider.executable());
            std::fs::create_dir_all(program.parent().unwrap()).unwrap();
            std::fs::write(&program, version).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        #[test]
        fn what_a_provider_last_listed_replaces_the_built_in_list() {
            for provider in PROVIDERS {
                let root = tempfile::tempdir().unwrap();
                let store = Store::at(&root.path().join("cache"));
                let launch = launch(provider, root.path(), &root.path().join("project"));
                let place = Place::of(&launch).unwrap();
                store
                    .keep(
                        &launch,
                        &[command("/newest"), command("compact")],
                        &[],
                        now(),
                    )
                    .unwrap();
                let expected = match provider {
                    // cagents itself lists its one command.
                    Provider::Codex => vec!["goal"],
                    _ => vec!["newest"],
                };
                assert_eq!(names(&store.offered(&place)), expected, "{provider:?}");
                // One the provider dropped goes with its next list.
                store
                    .keep(&launch, &[command("other")], &[], now())
                    .unwrap();
                assert!(!names(&store.offered(&place)).contains(&"newest"));
            }
        }

        #[test]
        fn the_latest_list_stays_whichever_is_written_last() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(&root.path().join("cache"));
            let launch = launch(Provider::Claude, root.path(), &root.path().join("project"));
            let place = Place::of(&launch).unwrap();
            let kept_at = |name, listed_at| {
                store
                    .keep(&launch, &[command(name)], &[], listed_at)
                    .unwrap();
                store.offered(&place)
            };
            let now = now();
            assert_eq!(names(&kept_at("second", now)), ["second"]);
            assert_eq!(names(&kept_at("first", now - 1)), ["second"]);
            // The clock was set back since.
            kept_at("ahead", now + 3_600_000);
            assert_eq!(names(&kept_at("current", now)), ["current"]);
        }

        #[test]
        fn another_folder_offers_only_what_is_the_providers_own() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(&root.path().join("cache"));
            let here = root.path().join("here");
            let there = root.path().join("there");
            for (provider, own) in [(Provider::Claude, "newest"), (Provider::Omp, "review")] {
                store
                    .keep(
                        &launch(provider, root.path(), &here),
                        &[
                            command(own),
                            command("plugin:task"),
                            command("mcp__docs__search"),
                        ],
                        &[],
                        now(),
                    )
                    .unwrap();
                let offered = |folder: &Path| {
                    store.offered(&Place::of(&launch(provider, root.path(), folder)).unwrap())
                };
                assert_eq!(
                    names(&offered(&here)),
                    [own, "plugin:task", "mcp__docs__search"]
                );
                assert_eq!(names(&offered(&there)), [own], "{provider:?}");
            }
            // Another account's list is its own.
            let other = Place::of(&launch(Provider::Claude, &there, &here)).unwrap();
            assert_ne!(names(&store.offered(&other)), ["newest"]);
        }

        #[test]
        fn skills_on_disk_are_left_to_the_draft_that_reads_them() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(&root.path().join("cache"));
            let project = root.path().join("project");
            let authored = project.join(".claude/skills/release");
            std::fs::create_dir_all(&authored).unwrap();
            std::fs::write(
                authored.join("SKILL.md"),
                "---\nname: release\ndescription: Release it\n---\n",
            )
            .unwrap();
            let launch = launch(Provider::Claude, root.path(), &project);
            store
                .keep(
                    &launch,
                    &[command("context"), command("release")],
                    &[skill("docs:match"), skill("release")],
                    now(),
                )
                .unwrap();
            let offered = store.offered(&Place::of(&launch).unwrap());
            assert_eq!(offered.skills, [skill("docs:match")]);
            // The draft finds the one on disk for itself.
            let found = crate::chat::skills::discover(&launch);
            let both = offered.skills_with(found);
            let both: Vec<_> = both.iter().map(|skill| skill.name.as_str()).collect();
            assert_eq!(both, ["release", "docs:match"]);

            let elsewhere = Place {
                folder: root.path().join("elsewhere"),
                ..Place::of(&launch).unwrap()
            };
            assert_eq!(names(&store.offered(&elsewhere)), ["context"]);
        }

        #[test]
        fn a_folder_s_skills_are_offered_only_there() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(&root.path().join("cache"));
            for (provider, everywhere) in [
                (Provider::Claude, &[][..]),
                (Provider::Antigravity, &["swarm"][..]),
                (Provider::Omp, &[]),
            ] {
                let here = launch(provider, root.path(), &root.path().join("here"));
                let there = launch(provider, root.path(), &root.path().join("there"));
                // Loaded from where cagents doesn't look, and a plugin's.
                let listed = [skill("deploy"), skill("docs:match"), skill("swarm")];
                store
                    .keep(&here, &[command("plan")], &listed, now())
                    .unwrap();
                let skills = |launch| store.offered(&Place::of(launch).unwrap()).skills;
                assert_eq!(skills(&here), listed, "{provider:?}");
                let listed_in = |launch| store.offered(&Place::of(launch).unwrap()).here;
                assert!(listed_in(&here) && !listed_in(&there), "{provider:?}");
                let there = skills(&there);
                let there: Vec<_> = there.iter().map(|skill| skill.name.as_str()).collect();
                assert_eq!(there, everywhere, "{provider:?}");
            }
        }

        #[test]
        fn a_removed_account_s_lists_are_forgotten() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(&root.path().join("cache"));
            let account = |provider, name: &str| {
                let mut launch = launch(provider, root.path(), &root.path().join("project"));
                let home = root.path().join(name);
                match provider {
                    Provider::Antigravity => {
                        crate::agent::antigravity::bind_home(
                            &mut launch.recipe.arguments,
                            Some(&home),
                        )
                        .unwrap();
                    }
                    _ => {
                        launch
                            .recipe
                            .environment
                            .insert("CLAUDE_CONFIG_DIR".into(), home.display().to_string());
                    }
                }
                store
                    .keep(&launch, &[command("newest")], &[], now())
                    .unwrap();
                (Place::of(&launch).unwrap(), home)
            };
            store
                .forget(Provider::Claude, &root.path().join("none"))
                .unwrap();
            for provider in [Provider::Claude, Provider::Antigravity] {
                let (removed, home) = account(provider, "removed");
                let (stays, _) = account(provider, "removed-not");
                store.forget(provider, &home).unwrap();
                assert!(!names(&store.offered(&removed)).contains(&"newest"));
                assert_eq!(names(&store.offered(&stays)), ["newest"], "{provider:?}");
            }
        }

        #[test]
        fn an_updated_provider_offers_what_it_listed_elsewhere_since() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(&root.path().join("cache"));
            let provider = Provider::Antigravity;
            let here = launch(provider, root.path(), &root.path().join("here"));
            let there = launch(provider, root.path(), &root.path().join("there"));
            install(provider, root.path(), "one");
            store
                .keep(&here, &[command("dropped")], &[], now())
                .unwrap();
            store
                .keep(&there, &[command("elsewhere")], &[], now())
                .unwrap();
            let place = Place::of(&here).unwrap();
            assert_eq!(names(&store.offered(&place)), ["dropped"]);

            install(provider, root.path(), "two, which is longer");
            // Records are told apart by the millisecond.
            std::thread::sleep(std::time::Duration::from_millis(5));
            store.keep(&there, &[command("added")], &[], now()).unwrap();
            assert_eq!(names(&store.offered(&place)), ["added"]);
        }

        #[test]
        fn damaged_and_excess_records_are_passed_over() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(root.path());
            let provider = Provider::Antigravity;
            let folder = |index: usize| root.path().join(index.to_string());
            for index in 0..MAX_RECORDS + 3 {
                store
                    .keep(
                        &launch(provider, root.path(), &folder(index)),
                        &[command("listed")],
                        &[],
                        now(),
                    )
                    .unwrap();
            }
            let records = std::fs::read_dir(&store.directory)
                .unwrap()
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|it| it == "json"))
                .collect::<Vec<_>>();
            assert_eq!(records.len(), MAX_RECORDS);
            for record in records {
                std::fs::write(record.path(), "{").unwrap();
            }
            let place = Place::of(&launch(provider, root.path(), &folder(MAX_RECORDS))).unwrap();
            assert!(names(&store.offered(&place)).contains(&"teamwork"));
        }
    }
}
