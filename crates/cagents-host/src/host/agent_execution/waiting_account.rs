//! The account of an agent that was accepted but has yet to start, as one that
//! waits for an agent slot does for as long as it takes. It was chosen when
//! the agent was accepted, and is chosen again just before the agent starts
//! where its project was given another account since, or its own was removed
//! ([`AccountSelection::is_outdated`]).
//!
//! Every start of a person's or an agent's own agent that has never had a
//! conversation asks, rather than only the one that takes the slot, so a daemon
//! that ends in between changes nothing. An automation's agent never does, also
//! not one that lost its conversation before anything was sent to it: its
//! scheduler chooses its account.
//!
//! The mode the agent was accepted with is never changed, and what may shape its
//! permissions beside it must be equal for both accounts ([`Shape`]): all their
//! settings but those known to have no part in it. Nothing tells whether other
//! settings allow more or less, so then the agent doesn't start. A removed
//! account's settings are gone, so its agent goes on only where nothing but a
//! mode that asks has a say.

use super::{
    SharedRegistry,
    account_selection::{AccountSelection, ReservationGuard, Routing, Work},
    starting,
};
use crate::{
    account::Account,
    agent::Provider,
    agent_execution::{Accepted, Spec, permission},
    chat::{
        self,
        managed_permission::{self, PolicyFiles},
        permission_mode,
    },
    host::state::SharedHost,
    model::{LaunchRecipe, RunId},
    new_agents,
};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Gives the agent of `accepted`, whose run is unsent and which has no
/// conversation, the account it would get now, where the one it was accepted
/// with is outdated, and saves that. Returns what was accepted as it is now
/// saved, or `None` where nothing changed.
///
/// `refuse` ends the run for good, where the agent can't start as it was
/// accepted on the account it would get. Calls no provider.
pub(super) fn settle(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    refuse: impl Fn(String) -> String,
) -> Result<Option<Accepted>, String> {
    let asked = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_asked_without_account(&accepted.agent)?;
    let Some(asked) = asked else {
        return Ok(None);
    };
    let moved = choose(host, accepted.run.id, &accepted.agent.spec, &asked)
        .map_err(|error| refuse(format!("Not started: {error}")))?;
    let Some((spec, reservation)) = moved else {
        return Ok(None);
    };
    let settled = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unstarted_agent_goes_to(accepted, &spec)?;
    reservation.bind(settled.run.id);
    Ok(Some(settled))
}

/// What `run` starts with instead of `spec`, which its agent was accepted with
/// for the request that `asked`, and the hold on its account. `None` where
/// `spec` stands.
fn choose(
    host: &SharedHost,
    run: RunId,
    spec: &Spec,
    asked: &Spec,
) -> Result<Option<(Spec, ReservationGuard)>, String> {
    let accounts = AccountSelection::current(host)?;
    if !accounts.is_outdated(spec) {
        return Ok(None);
    }
    let mut moved = Spec {
        account: None,
        ..spec.clone()
    };
    let reservations = Arc::clone(host.account_reservations());
    let mut routing = Routing::lock(&reservations);
    // The run's own hold must not count against the account it goes to.
    routing.forget_run(run);
    let accounts = accounts.with_load(host, &mut routing);
    let chosen = accounts.decide(&Work::Start(&moved))?;
    let account = chosen.account;
    let reservation = routing.reserve(
        &account,
        accounts.proposal().autonomous,
        accounts.now(),
        chosen.decision,
    );
    let name = accounts.label(&account).unwrap_or("another account");
    let before = spec
        .account
        .as_ref()
        .and_then(|id| accounts.account(spec.provider, id));
    keep_permission(&Computer::this(), spec, before.as_ref(), &account, name)?;
    let catalog = accounts.catalog(&account);
    if let Some(starting) = starting::Starting::accepted(spec, asked) {
        starting.settle(&mut moved, &account, catalog.as_ref())?;
    } else if let Some(model) = starting::not_offered(&moved, catalog.as_ref()) {
        return Err(format!(
            "it would now run on {name}, which doesn't offer the model {model}. Start it again with a model that account offers"
        ));
    }
    moved.account = Some(account.id());
    Ok(Some((moved, reservation)))
}

/// Refuses `account`, called `name`, for an agent accepted with `spec` that
/// might be allowed more there than on `before`, the account it leaves. That is
/// `None` once it was removed.
fn keep_permission(
    computer: &Computer,
    spec: &Spec,
    before: Option<&Account>,
    account: &Account,
    name: &str,
) -> Result<(), String> {
    let provider = spec.provider;
    if let Some(mode) = &spec.permission_mode {
        // What forbids one of Codex's modes is the same for every account, so
        // its launch's own names for them need no translation here.
        let forbids = |account: &Account| -> Result<bool, String> {
            let recipe = computer.launch(spec, account)?;
            let policies = &computer.policies;
            Ok(managed_permission::forbids_mode_under(
                policies, &recipe, provider, mode,
            ))
        };
        let label = permission_mode::label(provider, mode);
        if forbids(account)? {
            return Err(format!(
                "it would now run on {name}, which doesn't allow the permission mode {label}. Start it again with another one"
            ));
        }
        if let Some(before) = before
            && forbids(before)?
        {
            return Err(format!(
                "it would now run on {name}, which allows the permission mode {label}, while the account it was accepted with doesn't. Start it again if that is meant"
            ));
        }
    }
    let mode = computer.starts_in(spec, account)?;
    let shape = Shape::of(computer, spec, account)?;
    if let Some(before) = before {
        let same = mode == computer.starts_in(spec, before)?
            && Shape::of(computer, spec, before)?
                .zip(shape)
                .is_some_and(|(before, after)| before.equals(&after));
        return if same {
            Ok(())
        } else {
            Err(format!(
                "it would now run on {name}, and the permission settings of the two accounts differ or can't be compared. Start it again, with the account you want for it"
            ))
        };
    }
    let asks = mode.is_some_and(|mode| permission::acts_unasked(provider, &mode) == Some(false));
    if asks && shape.is_some_and(|shape| shape.is_empty()) && !computer.project_brings(spec) {
        Ok(())
    } else {
        Err(format!(
            "the account it was accepted with was removed, so cagents can't tell whether it would be allowed more on {name}. Start it again, with the account you want for it"
        ))
    }
}

/// What applies here to every account.
struct Computer {
    /// The user's home, whose settings are no project's.
    home: Option<String>,
    policies: PolicyFiles,
}

impl Computer {
    fn this() -> Self {
        Self {
            home: std::env::var("HOME").ok(),
            policies: if cfg!(test) {
                // What this computer's administrator set decides no test.
                PolicyFiles {
                    claude: "/nonexistent".into(),
                    codex: "/nonexistent".into(),
                }
            } else {
                PolicyFiles::installed()
            },
        }
    }

    /// An otherwise empty launch of an agent of `spec` on `account`.
    fn launch(&self, spec: &Spec, account: &Account) -> Result<LaunchRecipe, String> {
        let mut recipe = new_agents::policy_recipe(spec.provider, &spec.target.directory);
        if let Some(home) = &self.home {
            recipe.environment.insert("HOME".into(), home.clone());
        }
        account.bind_home(&mut recipe).map_err(|error| {
            format!(
                "cagents can't tell which settings it would run with: {}. Start it again, with the account you want for it",
                error.trim_end_matches('.')
            )
        })?;
        Ok(recipe)
    }

    /// The mode an agent of `spec` starts in on `account`, as far as `spec` or
    /// more than the account's own settings say it.
    fn starts_in(&self, spec: &Spec, account: &Account) -> Result<Option<String>, String> {
        if spec.permission_mode.is_some() {
            return Ok(spec.permission_mode.clone());
        }
        let recipe = self.launch(spec, account)?;
        Ok(match spec.provider {
            // A managed account starts in the mode of the system's own.
            Provider::Claude => {
                chat::claude_configured_default_mode_under(&self.policies.claude, &recipe).or_else(
                    || {
                        let elsewhere = crate::device::is_remote()
                            || std::env::var_os("CLAUDE_CODE_PERMISSION_MODE").is_some();
                        (!elsewhere).then(|| "manual".into())
                    },
                )
            }
            Provider::Antigravity => chat::acp_permission_mode(&recipe, spec.provider),
            Provider::Codex | Provider::Muse | Provider::Omp => None,
        })
    }

    /// Whether the project of `spec` has settings of its provider's own, or may.
    /// A linked worktree also has those of its repository's checkout.
    fn project_brings(&self, spec: &Spec) -> bool {
        let names: &[&str] = match spec.provider {
            Provider::Claude => &[
                ".claude/settings.json",
                ".claude/settings.local.json",
                ".mcp.json",
            ],
            Provider::Codex => &[".codex"],
            Provider::Antigravity => &[".agents", ".agent", ".gemini"],
            Provider::Muse | Provider::Omp => return true,
        };
        let home = self
            .home
            .as_ref()
            .and_then(|home| fs::canonicalize(home).ok());
        [&spec.target.directory, &spec.target.repository]
            .into_iter()
            .any(|place| {
                let Ok(place) = fs::canonicalize(place) else {
                    return true;
                };
                // The home's are the user's own, unless the agent works there.
                place
                    .ancestors()
                    .take_while(|directory| {
                        *directory == place || Some(*directory) != home.as_deref()
                    })
                    .any(|directory| {
                        names.iter().any(|name| {
                            tree(&directory.join(name), &[]).is_none_or(|files| !files.is_empty())
                        })
                    })
            })
    }
}

/// Claude's settings of its models and its interface, by the sections of those
/// names in its settings reference (code.claude.com/docs/en/settings-reference).
const CLAUDE_UNRELATED: &[&str] = &[
    "alwaysThinkingEnabled",
    "editorMode",
    "effortLevel",
    "fastMode",
    "model",
    "prefersReducedMotion",
    "showThinkingSummaries",
    "showTurnDuration",
    "spinnerTipsEnabled",
    "statusLine",
    "syntaxHighlightingDisabled",
    "terminalProgressBarEnabled",
    "theme",
    "tui",
    "verbose",
    "viewMode",
];

/// Codex's settings of its model, its interface, its notices and the history it
/// keeps, as its configuration's schema describes them
/// (codex-rs/core/config.schema.json).
const CODEX_UNRELATED: &[&str] = &[
    "check_for_update_on_startup",
    "file_opener",
    "hide_agent_reasoning",
    "history",
    "model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
    "notice",
    "notify",
    "personality",
    "plan_mode_reasoning_effort",
    "service_tier",
    "show_raw_agent_reasoning",
    "tui",
];

/// Antigravity's settings of its model and its interface, as its reference
/// describes them (antigravity.google/docs/cli/reference).
const ANTIGRAVITY_UNRELATED: &[&str] = &[
    "altScreenMode",
    "clearScrollbackOnResize",
    "colorScheme",
    "copyOnSelect",
    "darkColorScheme",
    "editorMode",
    "hideActiveItems",
    "lightColorScheme",
    "model",
    "notifications",
    "pickerGrouping",
    "runningLightSpeed",
    "showFeedbackSurvey",
    "showThinking",
    "showTips",
    "statusLine",
    "title",
    "usageIndicators",
    "useTerminalCursor",
    "verbosity",
    "vimInsertFirst",
];

/// The files and folders in an account's home that can grant or refuse
/// something, as Claude's skills, commands and agents can by naming tools. Each
/// comes with the paths in it that can't: instructions, and what cagents itself
/// installs before an agent starts.
type Files = &'static [(&'static str, &'static [&'static str])];

const CLAUDE_FILES: Files = &[
    ("agents", &[]),
    ("commands", &[]),
    ("remote-settings.json", &[]),
    ("skills", &["cagents"]),
];

const CODEX_FILES: Files = &[
    ("agents", &[]),
    ("hooks.json", &[]),
    ("rules", &[]),
    ("skills", &["cagents"]),
];

const ANTIGRAVITY_FILES: Files = &[(
    "config",
    &[
        "AGENTS.md",
        "GEMINI.md",
        "plugins/cagents",
        "rules",
        "rules.json",
        "skills/cagents",
    ],
)];

/// What Claude keeps of a project in its state that has to do with permissions.
const CLAUDE_PROJECT_STATE: &[&str] = &[
    "allowedTools",
    "disabledMcpjsonServers",
    "enabledMcpjsonServers",
    "mcpServers",
];

type Settings = serde_json::Map<String, serde_json::Value>;

/// The most that is read of an account's settings, or of one of its folders.
const READ_LIMIT: u64 = 32 * 1024 * 1024;
const FILE_LIMIT: usize = 10_000;

/// Everything of an account that may shape an agent's permissions.
struct Shape {
    /// All its settings but the unrelated ones.
    settings: Settings,
    /// Its [`Files`], and its plugins where it enables any.
    files: Vec<(PathBuf, &'static [&'static str])>,
}

impl Shape {
    /// `None` where something can't be read, and may say anything.
    fn of(computer: &Computer, spec: &Spec, account: &Account) -> Result<Option<Self>, String> {
        let recipe = computer.launch(spec, account)?;
        let home = account.home_directory(&|name| match name {
            "HOME" => computer.home.clone(),
            _ => std::env::var(name).ok(),
        });
        Ok(home.and_then(|home| Self::read(computer, spec, &recipe, &home)))
    }

    fn read(computer: &Computer, spec: &Spec, recipe: &LaunchRecipe, home: &Path) -> Option<Self> {
        let (mut settings, unrelated, files) = match spec.provider {
            Provider::Claude => (
                json(&home.join("settings.json"))?,
                CLAUDE_UNRELATED,
                CLAUDE_FILES,
            ),
            Provider::Codex => (
                toml(&home.join("config.toml"))?,
                CODEX_UNRELATED,
                CODEX_FILES,
            ),
            Provider::Antigravity => (
                json(&home.join("antigravity-cli/settings.json"))?,
                ANTIGRAVITY_UNRELATED,
                ANTIGRAVITY_FILES,
            ),
            Provider::Muse | Provider::Omp => return None,
        };
        for name in unrelated {
            settings.remove(*name);
        }
        // Those that are installed but not enabled do nothing.
        let enabled = ["enabledPlugins", "plugins"]
            .iter()
            .any(|name| settings.contains_key(*name));
        let plugins: Files = if enabled { &[("plugins", &[])] } else { &[] };
        if spec.provider == Provider::Claude {
            let root = recipe
                .environment
                .get("CLAUDE_CONFIG_DIR")
                .or(computer.home.as_ref())?;
            let state = json(&Path::new(root).join(".claude.json"))?;
            settings.extend(claude_state(&state, spec, computer.project_brings(spec)));
        }
        Some(Self {
            settings,
            files: files
                .iter()
                .chain(plugins)
                .map(|(name, unrelated)| (home.join(name), *unrelated))
                .collect(),
        })
    }

    fn equals(&self, other: &Self) -> bool {
        self.settings == other.settings
            && self
                .files
                .iter()
                .zip(&other.files)
                .all(|((one, unrelated), (other, _))| {
                    // Accounts often share these through a link.
                    fs::canonicalize(one)
                        .is_ok_and(|one| fs::canonicalize(other).is_ok_and(|other| one == other))
                        || tree(one, unrelated)
                            .is_some_and(|files| tree(other, unrelated) == Some(files))
                })
    }

    fn is_empty(&self) -> bool {
        self.settings.is_empty()
            && self.files.iter().all(|(path, unrelated)| {
                tree(path, unrelated).is_some_and(|files| files.is_empty())
            })
    }
}

/// What `state`, Claude's file of all it remembers and an account's sign-in,
/// says of MCP servers and of the project of `spec`. Whether that is trusted
/// matters only where it `brings` settings.
fn claude_state(state: &Settings, spec: &Spec, brings: bool) -> Settings {
    let mut found = Settings::new();
    let mut keep = |place: &str, from: &Settings, name: &str| {
        let value = from.get(name).filter(|value| {
            !(value.is_null()
                || **value == serde_json::Value::Bool(false)
                || value.as_array().is_some_and(Vec::is_empty)
                || value.as_object().is_some_and(Settings::is_empty))
        });
        if let Some(value) = value {
            found.insert(format!(".claude.json {place} {name}"), value.clone());
        }
    };
    keep("", state, "mcpServers");
    let places: Vec<_> = [&spec.target.directory, &spec.target.repository]
        .into_iter()
        .flat_map(|place| [Some(place.clone()), fs::canonicalize(place).ok()])
        .flatten()
        .collect();
    let projects = state.get("projects").and_then(serde_json::Value::as_object);
    for (project, remembered) in projects.into_iter().flatten() {
        if let Some(remembered) = remembered.as_object()
            && places.iter().any(|place| place.starts_with(project))
        {
            for name in CLAUDE_PROJECT_STATE {
                keep(project, remembered, name);
            }
            if brings {
                keep(project, remembered, "hasTrustDialogAccepted");
            }
        }
    }
    found
}

/// The settings in the JSON file at `path`, none where there is no file. `None`
/// where they can't be read.
fn json(path: &Path) -> Option<Settings> {
    let Some(bytes) = read(path).ok()? else {
        return Some(Settings::new());
    };
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()
}

/// [`json`] of a TOML file.
fn toml(path: &Path) -> Option<Settings> {
    let Some(bytes) = read(path).ok()? else {
        return Some(Settings::new());
    };
    let table: toml::Table = std::str::from_utf8(&bytes).ok()?.parse().ok()?;
    match serde_json::to_value(table).ok()? {
        serde_json::Value::Object(settings) => Some(settings),
        _ => None,
    }
}

/// The file at `path`, or `None` where there is none.
fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > READ_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fs::read(path).map(Some)
}

fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The files at and under `root` by their paths there, but for `unrelated` ones.
/// Empty where there are none, and `None` where they can't all be read.
fn tree(root: &Path, unrelated: &[&str]) -> Option<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    let (mut seen, mut room) = (0, READ_LIMIT);
    while let Some(path) = pending.pop() {
        let inside = path.strip_prefix(root).ok()?.to_owned();
        if unrelated.iter().any(|name| inside == Path::new(name)) {
            continue;
        }
        seen += 1;
        if seen > FILE_LIMIT {
            return None;
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                for entry in fs::read_dir(&path).ok()? {
                    pending.push(entry.ok()?.path());
                }
            }
            Ok(_) => {
                let bytes = read(&path).ok()??;
                room = room.checked_sub(bytes.len() as u64)?;
                files.insert(inside, bytes);
            }
            // A link in it to nothing may yet lead somewhere.
            Err(error) if path == root && is_missing(&error) => {}
            Err(_) => return None,
        }
    }
    Some(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::{Surface, Target};

    /// Accounts of `provider` on a computer of their own, whose user's home is
    /// `directory`.
    struct Accounts {
        provider: Provider,
        directory: tempfile::TempDir,
        computer: Computer,
    }

    impl Accounts {
        fn of(provider: Provider) -> Self {
            let directory = crate::fixture_tempdir().unwrap();
            let policy = directory.path().join("policy");
            let accounts = Self {
                provider,
                computer: Computer {
                    home: Some(directory.path().to_str().unwrap().into()),
                    policies: PolicyFiles {
                        claude: policy.join("claude"),
                        codex: policy.join("requirements.toml"),
                    },
                },
                directory,
            };
            for place in ["repository", "worktree"] {
                fs::create_dir(accounts.directory.path().join(place)).unwrap();
            }
            accounts
        }

        /// Writes `text` to `file` in the user's home.
        fn write(&self, file: impl AsRef<Path>, text: &str) {
            let file = self.directory.path().join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        /// An account with these files in its home.
        fn having(&self, files: &[(&str, &str)]) -> Account {
            let key = uuid::Uuid::new_v4();
            let home = self.directory.path().join(key.to_string());
            fs::create_dir(&home).unwrap();
            for (file, text) in files {
                self.write(home.join(file), text);
            }
            Account::managed(self.provider, key, home)
        }

        fn with(&self, settings: &str) -> Account {
            let file = match self.provider {
                Provider::Codex => "config.toml",
                Provider::Antigravity => "antigravity-cli/settings.json",
                _ => "settings.json",
            };
            self.having(&[(file, settings)])
        }

        /// Whether an agent accepted in `mode` on `before`, or on an account
        /// that was removed, goes on on `after`.
        fn go(&self, mode: &str, before: Option<&Account>, after: &Account) -> bool {
            let spec = Spec {
                provider: self.provider,
                account: None,
                target: Target {
                    repository: self.directory.path().join("repository"),
                    directory: self.directory.path().join("worktree"),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: Some(mode.to_owned()),
                reasoning_effort: None,
            };
            let kept = keep_permission(&self.computer, &spec, before, after, "Work");
            if let Err(why) = &kept {
                assert!(why.contains("Start it again"), "{why}");
            }
            kept.is_ok()
        }

        /// Checks that accounts with the settings `one` and `other` don't take
        /// each other's agents, while ones with the same settings do.
        fn differ(&self, mode: &str, one: &str, other: &str) {
            let accounts = [self.with(one), self.with(other)];
            let [one_account, other_account] = &accounts;
            assert!(!self.go(mode, Some(one_account), other_account), "{one}");
            assert!(!self.go(mode, Some(other_account), one_account), "{other}");
            for (account, settings) in accounts.iter().zip([one, other]) {
                let same = self.with(settings);
                assert!(self.go(mode, Some(account), &same), "{settings}");
            }
        }

        /// The same of accounts that differ in the one file.
        fn differ_in(&self, mode: &str, file: &str, text: &str) {
            let (has, plain) = (self.having(&[(file, text)]), self.having(&[]));
            assert!(!self.go(mode, Some(&has), &plain), "{file} lost");
            assert!(!self.go(mode, Some(&plain), &has), "{file} gained");
            assert!(!self.go(mode, None, &has), "{file} after a removal");
            assert!(self.go(mode, Some(&has), &self.having(&[(file, text)])));
        }

        fn agree(&self, mode: &str, one: &str, other: &str) {
            assert!(self.go(mode, Some(&self.with(one)), &self.with(other)));
            assert!(self.go(mode, None, &self.with(other)));
        }
    }

    #[test]
    fn a_claude_agent_needs_the_same_permission_settings() {
        let claude = Accounts::of(Provider::Claude);
        for settings in [
            r#"{"something-new":true}"#,
            r#"{"autoMode":{"allow":["anything"]}}"#,
            r#"{"enabledPlugins":{"guard@tools":true}}"#,
            r#"{"sandbox":{"enabled":true}}"#,
            r#"{"permissions":{"allow":["Bash(ls:*)"]}}"#,
            r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#,
            r#"{"permissions":{"additionalDirectories":["/srv"]}}"#,
        ] {
            claude.differ("default", "{}", settings);
            claude.differ("acceptEdits", "{}", settings);
            assert!(!claude.go("default", None, &claude.with(settings)));
        }
        let hooks = r#""hooks":{"PreToolUse":[{"hooks":[]}]}"#;
        claude.differ(
            "default",
            &format!("{{{hooks}}}"),
            &format!(r#"{{{hooks},"disableAllHooks":true}}"#),
        );
        claude.differ_in("default", "agents/helper.md", "permissionMode: auto");
        claude.differ_in("default", "skills/deploy/SKILL.md", "allowed-tools: Bash");
        claude.agree(
            "default",
            r#"{"model":"opus","theme":"dark"}"#,
            r#"{"theme":"light"}"#,
        );
        let unreadable = claude.with("not json");
        assert!(!claude.go("default", Some(&unreadable), &claude.with("not json")));
    }

    /// Its state holds MCP servers and what a project was allowed, among much
    /// that says nothing of permissions.
    #[test]
    fn a_claude_agent_needs_the_same_project_state() {
        let claude = Accounts::of(Provider::Claude);
        let worktree = claude.directory.path().join("worktree");
        let state = |remembered: &str| {
            let state = format!(r#"{{"numStartups":4,"projects":{{{worktree:?}:{remembered}}}}}"#);
            claude.having(&[(".claude.json", state.as_str())])
        };
        let plain = claude.having(&[]);
        let allows = state(r#"{"allowedTools":["Bash"]}"#);
        assert!(!claude.go("default", Some(&plain), &allows));
        let trusts = state(r#"{"allowedTools":[],"hasTrustDialogAccepted":true}"#);
        assert!(claude.go("default", Some(&plain), &trusts));
        // Trust decides what the project's own settings may do.
        claude.write("worktree/.claude/settings.json", "{}");
        assert!(!claude.go("default", Some(&plain), &trusts));
        assert!(claude.go("default", Some(&plain), &plain));
    }

    #[test]
    fn a_codex_agent_needs_the_same_permission_settings() {
        let codex = Accounts::of(Provider::Codex);
        for settings in [
            "something_new = true",
            r#"approvals_reviewer = "auto_review""#,
            "[features]\nhooks = false",
            "[sandbox_workspace_write]\nnetwork_access = true",
        ] {
            codex.differ("never/read-only", "", settings);
            codex.differ("on-request/workspace-write", "", settings);
            assert!(!codex.go("on-request/read-only", None, &codex.with(settings)));
        }
        codex.differ_in("on-request/read-only", "hooks.json", "{}");
        codex.differ_in(
            "on-request/read-only",
            "rules/default.rules",
            r#"network_rule(host="example.com", protocol="https", decision="deny")"#,
        );
        codex.agree(
            "on-request/read-only",
            "model = \"a\"\n[tui]\ntheme = \"dark\"",
            "model = \"b\"",
        );
        let unreadable = codex.with("not toml");
        assert!(!codex.go("never", Some(&unreadable), &codex.with("not toml")));
    }

    /// `never` alone leaves the sandbox to the account.
    #[test]
    fn a_codex_policy_without_a_sandbox_takes_no_other_one() {
        let codex = Accounts::of(Provider::Codex);
        codex.differ(
            "never",
            r#"sandbox_mode = "read-only""#,
            r#"sandbox_mode = "danger-full-access""#,
        );
        assert!(!codex.go("never", None, &codex.with("")));
    }

    #[test]
    fn an_antigravity_agent_needs_the_same_permission_settings() {
        let antigravity = Accounts::of(Provider::Antigravity);
        for settings in [
            r#"{"something-new":true}"#,
            r#"{"toolPermission":"strict"}"#,
            r#"{"permissions":{"deny":["command(rm)"]}}"#,
        ] {
            antigravity.differ("default", "{}", settings);
            assert!(!antigravity.go("default", None, &antigravity.with(settings)));
        }
        antigravity.differ(
            "default",
            r#"{"toolPermission":"proceed-in-sandbox"}"#,
            r#"{"toolPermission":"proceed-in-sandbox","enableTerminalSandbox":true}"#,
        );
        antigravity.differ(
            "default",
            r#"{"toolPermission":"strict","permissions":{"deny":["command(rm)"]}}"#,
            r#"{"toolPermission":"strict"}"#,
        );
        antigravity.differ_in("default", "config/hooks.json", "{}");
        antigravity.agree(
            "default",
            r#"{"model":"a","colorScheme":"dark"}"#,
            r#"{"model":"b"}"#,
        );
        // cagents installs its own plugin for each account.
        let installed = antigravity.having(&[("config/plugins/cagents/hooks.json", "{}")]);
        assert!(antigravity.go("default", Some(&antigravity.with("{}")), &installed));
        assert!(antigravity.go("default", None, &installed));
    }

    /// Only a mode that approves nothing is safe without the old settings.
    #[test]
    fn a_removed_accounts_agent_goes_on_only_where_it_asks() {
        for (provider, asks, acts) in [
            (Provider::Claude, "default", "acceptEdits"),
            (
                Provider::Codex,
                "on-request/read-only",
                "on-request/workspace-write",
            ),
            (Provider::Antigravity, "default", "bypassPermissions"),
        ] {
            let accounts = Accounts::of(provider);
            let plain = accounts.having(&[]);
            assert!(accounts.go(asks, None, &plain), "{asks}");
            assert!(!accounts.go(acts, None, &plain), "{acts}");
        }
    }

    /// The main checkout's settings apply in its linked worktrees too.
    #[test]
    fn a_removed_accounts_agent_needs_a_project_without_settings() {
        for (provider, mode, file, text) in [
            (
                Provider::Claude,
                "default",
                ".claude/settings.local.json",
                r#"{"sandbox":{"enabled":true}}"#,
            ),
            (
                Provider::Claude,
                "default",
                ".claude/settings.local.json",
                r#"{"permissions":{"defaultMode":"acceptEdits"}}"#,
            ),
            (
                Provider::Codex,
                "never/read-only",
                ".codex/rules/project.rules",
                r#"prefix_rule(pattern=["rm"], decision="allow")"#,
            ),
            (
                Provider::Codex,
                "on-request/read-only",
                ".codex/config.toml",
                r#"approvals_reviewer = "auto_review""#,
            ),
            (Provider::Antigravity, "default", ".agents/hooks.json", "{}"),
        ] {
            for place in ["repository", "worktree"] {
                let accounts = Accounts::of(provider);
                let plain = accounts.having(&[]);
                assert!(accounts.go(mode, None, &plain));
                accounts.write(Path::new(place).join(file), text);
                assert!(!accounts.go(mode, None, &plain), "{place}/{file}");
                // It applies to both accounts alike.
                assert!(accounts.go(mode, Some(&plain), &accounts.having(&[])));
            }
        }
    }

    #[test]
    fn a_mode_either_account_forbids_is_not_gained_by_moving() {
        let claude = Accounts::of(Provider::Claude);
        let bypass = "bypassPermissions";
        let forbids = r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#;
        claude.differ("default", "{}", forbids);
        let (forbids, plain) = (claude.with(forbids), claude.with("{}"));
        assert!(!claude.go(bypass, Some(&forbids), &plain));
        assert!(!claude.go(bypass, Some(&plain), &forbids));
        assert!(claude.go(bypass, Some(&plain), &claude.with("{}")));
        claude.write(
            "policy/claude/managed-settings.json",
            r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
        );
        assert!(!claude.go(bypass, Some(&plain), &claude.with("{}")));
    }

    /// Accounts often share a folder, which then needs no reading.
    #[test]
    fn accounts_that_share_their_files_are_the_same() {
        let codex = Accounts::of(Provider::Codex);
        let (one, other) = (codex.having(&[]), codex.having(&[]));
        codex.write("shared/default.rules", "");
        let shared = codex.directory.path().join("shared");
        // It can't be read whole, for it leads nowhere.
        std::os::unix::fs::symlink("nowhere", shared.join("broken.rules")).unwrap();
        for account in [&one, &other] {
            let home = account.home_directory(&|_| None).unwrap();
            std::os::unix::fs::symlink(&shared, home.join("rules")).unwrap();
        }
        assert!(codex.go("on-request/read-only", Some(&one), &other));
        assert!(!codex.go("on-request/read-only", Some(&one), &codex.having(&[])));
    }
}
