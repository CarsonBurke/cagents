//! The account of an agent that was accepted but has yet to start, as one that
//! waits for an agent slot does for as long as it takes. It was chosen when
//! the agent was accepted, and is chosen again just before the agent starts
//! where its project was given another account since
//! ([`AccountSelection::given_by_project`]).
//!
//! Every start of a person's or an agent's own agent that has never had a
//! conversation asks, rather than only the one that takes the slot, so a daemon
//! that ends in between changes nothing. An automation's agent never does, also
//! not one that lost its conversation before anything was sent to it: its
//! scheduler chooses its account.
//!
//! The mode the agent was accepted with is never changed, and what may shape its
//! permissions beside it must be equal for both accounts ([`Shape`]). Nothing
//! tells whether other settings allow more or less, so then the agent doesn't
//! start. All settings are compared but those known to have no part in it. Of
//! the files in an account's home only those named here are ([`Files`]), since a
//! home is full of files its provider keeps for itself, by names that change
//! with its version: a new kind of file that grants something has to be added.

use super::{
    SharedRegistry,
    account_selection::{AccountSelection, ReservationGuard, Routing},
    starting,
};
use crate::{
    account::Account,
    agent::Provider,
    agent_execution::{Accepted, Spec},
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
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Gives the agent of `accepted`, whose run is unsent and which has no
/// conversation, the account its project was given since, and saves that.
/// Returns what was accepted as it is now saved, or `None` where nothing
/// changed.
///
/// `refuse` ends the run for good, where the agent can't start as it was
/// accepted on that account. Calls no provider.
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
    let Some((before, account)) = accounts.given_by_project(spec) else {
        return Ok(None);
    };
    let reservations = Arc::clone(host.account_reservations());
    let mut routing = Routing::lock(&reservations);
    // The run's own hold must not count against the account it goes to.
    routing.forget_run(run);
    let autonomous = accounts.proposal().autonomous;
    let reservation = routing.reserve(&account, autonomous, accounts.now(), None);
    let name = accounts.label(&account).unwrap_or("another account");
    let old = accounts.label(&before).unwrap_or("its previous account");
    keep_permission(&Computer::this(), spec, (&before, old), (&account, name))?;
    let mut moved = Spec {
        account: Some(account.id()),
        ..spec.clone()
    };
    let catalog = accounts.catalog(&account);
    if let Some(starting) = starting::Starting::accepted(spec, asked) {
        starting.settle(&mut moved, &account, catalog.as_ref())?;
    } else if let Some(model) = starting::not_offered(&moved, catalog.as_ref()) {
        return Err(format!(
            "its project now uses {name}, which doesn't offer the model {model}. Start it again with {old}, or with a model {name} offers"
        ));
    }
    Ok(Some((moved, reservation)))
}

/// Refuses the second account for an agent accepted with `spec` on the first
/// where it might be allowed more there. Each comes with its name.
fn keep_permission(
    computer: &Computer,
    spec: &Spec,
    (before, old): (&Account, &str),
    (account, name): (&Account, &str),
) -> Result<(), String> {
    let because = |why: String| {
        format!(
            "its project now uses {name}, {why}. Start it again with the account you want for it"
        )
    };
    let launches = [before, account].map(|account| computer.launch(spec, account));
    let [Ok(left), Ok(right)] = &launches else {
        return Err(because(
            "and cagents can't tell where the settings of both accounts are".into(),
        ));
    };
    if let Some(mode) = &spec.permission_mode {
        // What forbids one of Codex's modes is the same for every account, so
        // its launch's own names for them need no translation here.
        for (recipe, name) in [(right, name), (left, old)] {
            if managed_permission::forbids_mode_under(
                &computer.policies,
                recipe,
                spec.provider,
                mode,
            ) {
                let label = permission_mode::label(spec.provider, mode);
                return Err(because(format!(
                    "and {name} doesn't allow the permission mode {label}"
                )));
            }
        }
    }
    let differences = Shape::of(computer, spec, before, left)
        .zip(Shape::of(computer, spec, account, right))
        .and_then(|(before, after)| before.differences(&after));
    match differences {
        None => Err(because(
            "and cagents can't read the permission settings of both accounts to compare them"
                .into(),
        )),
        Some(kinds) if !kinds.is_empty() => {
            let kinds = Vec::from_iter(kinds).join(" and ");
            Err(because(format!("whose {kinds} differ from those of {old}")))
        }
        Some(_) => Ok(()),
    }
}

/// What a setting or file called `name` is about, for the person who reads why
/// an agent didn't start.
fn kind(name: &str) -> &'static str {
    match name {
        "permissions" | "allowedTools" | "rules" | "toolPermission" | "autoMode"
        | "approval_policy" | "approvals_reviewer" => "permission rules",
        "defaultMode" => "permission modes",
        "sandbox" | "sandbox_mode" | "sandbox_workspace_write" | "enableTerminalSandbox" => {
            "sandbox settings"
        }
        "hooks" | "hooks.json" | "disableAllHooks" => "hooks",
        "mcpServers" | "mcp_servers" | "enabledMcpjsonServers" | "disabledMcpjsonServers" => {
            "MCP servers"
        }
        "enabledPlugins" | "plugins" => "plugins",
        "hasTrustDialogAccepted" | "projects" | "trustedWorkspaces" => "trusted projects",
        "skills" => "skills",
        "agents" => "agents",
        "commands" => "commands",
        _ => "settings",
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
        account.bind_home(&mut recipe).map(|()| recipe)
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

/// The files of a project that Claude has it trusted for.
const CLAUDE_PROJECT_FILES: &[&str] = &[
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".mcp.json",
];

type Settings = serde_json::Map<String, serde_json::Value>;

/// The most that is read of an account's settings, or of one of its folders.
const READ_LIMIT: u64 = 32 * 1024 * 1024;
const FILE_LIMIT: usize = 10_000;

/// Everything of an account that may shape an agent's permissions.
struct Shape {
    /// All its settings but the unrelated ones, by their names.
    settings: BTreeMap<(String, String), serde_json::Value>,
    home: PathBuf,
    files: Files,
}

impl Shape {
    /// `None` where something can't be read, and may say anything. `recipe`
    /// launches an agent of `spec` on `account`.
    fn of(
        computer: &Computer,
        spec: &Spec,
        account: &Account,
        recipe: &LaunchRecipe,
    ) -> Option<Self> {
        let home = account.home_directory(&|name| match name {
            "HOME" => computer.home.clone(),
            _ => std::env::var(name).ok(),
        })?;
        let (mut settings, unrelated, files) = match spec.provider {
            Provider::Claude => (
                read_json(&home.join("settings.json"))?,
                CLAUDE_UNRELATED,
                CLAUDE_FILES,
            ),
            Provider::Codex => (
                read_toml(&home.join("config.toml"))?,
                CODEX_UNRELATED,
                CODEX_FILES,
            ),
            Provider::Antigravity => (
                read_json(&home.join("antigravity-cli/settings.json"))?,
                ANTIGRAVITY_UNRELATED,
                ANTIGRAVITY_FILES,
            ),
            // They have no accounts to move between.
            Provider::Muse | Provider::Omp => return None,
        };
        for name in unrelated {
            settings.remove(*name);
        }
        let mut settings: BTreeMap<_, _> = settings
            .into_iter()
            .map(|(name, value)| ((String::new(), name), value))
            .collect();
        if spec.provider == Provider::Claude {
            if spec.permission_mode.is_none() {
                // A managed account starts in the mode of the system's own.
                let managed = &computer.policies.claude;
                let mode = chat::claude_configured_default_mode_under(managed, recipe);
                let mode = mode.unwrap_or_else(|| "manual".into());
                settings.insert((String::new(), "defaultMode".into()), mode.into());
            }
            let root = recipe.environment.get("CLAUDE_CONFIG_DIR");
            let root = root.or(computer.home.as_ref())?;
            let state = read_json(&Path::new(root).join(".claude.json"))?;
            settings.extend(claude_state(&state, spec, computer.home.as_deref()));
        }
        Some(Self {
            settings,
            home,
            files,
        })
    }

    /// The kinds of what `other` has otherwise. `None` where files that may
    /// differ can't be read.
    fn differences(&self, other: &Self) -> Option<BTreeSet<&'static str>> {
        let mut found: BTreeSet<_> = self
            .settings
            .keys()
            .chain(other.settings.keys())
            .filter(|key| self.settings.get(*key) != other.settings.get(*key))
            .map(|(_, name)| kind(name))
            .collect();
        for (name, unrelated) in self.files {
            let (one, other) = (self.home.join(name), other.home.join(name));
            // Accounts often share these through a link.
            let shared = fs::canonicalize(&one)
                .is_ok_and(|one| fs::canonicalize(&other).is_ok_and(|other| one == other));
            if !shared && read_tree(&one, unrelated)? != read_tree(&other, unrelated)? {
                found.insert(kind(name));
            }
        }
        Some(found)
    }
}

/// What `state`, Claude's file of all it remembers and an account's sign-in,
/// says of MCP servers and of the project of `spec`, each by the project and
/// its name. Whether that is trusted matters only where it brings settings,
/// which those in the user's `home` are not.
fn claude_state(
    state: &Settings,
    spec: &Spec,
    home: Option<&str>,
) -> BTreeMap<(String, String), serde_json::Value> {
    let resolved = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let home = home.map(|home| resolved(Path::new(home)));
    let places = [&spec.target.directory, &spec.target.repository];
    // A linked worktree also has the local settings of its repository.
    let brings = places.iter().any(|place| {
        let place = resolved(place);
        place
            .ancestors()
            .take_while(|directory| *directory == place || Some(*directory) != home.as_deref())
            .any(|directory| {
                CLAUDE_PROJECT_FILES
                    .iter()
                    .any(|file| fs::exists(directory.join(file)).unwrap_or(true))
            })
    });
    let projects = state.get("projects").and_then(serde_json::Value::as_object);
    let projects = projects.into_iter().flatten().filter_map(|(path, kept)| {
        places
            .iter()
            .any(|place| place.starts_with(path) || resolved(place).starts_with(path))
            .then_some((path.as_str(), kept.as_object()?))
    });
    let mut found = BTreeMap::new();
    for (place, kept) in projects.chain([("", state)]) {
        for (name, value) in kept {
            let compared = CLAUDE_PROJECT_STATE.contains(&name.as_str())
                || (brings && name == "hasTrustDialogAccepted");
            let nothing = value.is_null()
                || *value == serde_json::Value::Bool(false)
                || value.as_array().is_some_and(Vec::is_empty)
                || value.as_object().is_some_and(Settings::is_empty);
            if compared && !nothing {
                found.insert((place.to_owned(), name.clone()), value.clone());
            }
        }
    }
    found
}

/// The settings in the JSON file at `path`, none where there is no file. `None`
/// where they can't be read.
fn read_json(path: &Path) -> Option<Settings> {
    let Some(bytes) = read_tree(path, &[])?.remove(Path::new("")) else {
        return Some(Settings::new());
    };
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()
}

/// [`read_json`] of a TOML file.
fn read_toml(path: &Path) -> Option<Settings> {
    let Some(bytes) = read_tree(path, &[])?.remove(Path::new("")) else {
        return Some(Settings::new());
    };
    toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()
}

/// The files at and under `root` by their paths there, but for `unrelated` ones.
/// Empty where there are none, and `None` where they can't all be read.
fn read_tree(root: &Path, unrelated: &[&str]) -> Option<BTreeMap<PathBuf, Vec<u8>>> {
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
            Ok(metadata) if metadata.is_file() && metadata.len() <= room => {
                let bytes = fs::read(&path).ok()?;
                room = room.checked_sub(bytes.len() as u64)?;
                files.insert(inside, bytes);
            }
            // A link in it to nothing may yet lead somewhere.
            Err(error)
                if path == root
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
            _ => return None,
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

        /// Why an agent accepted in `mode` on `before` doesn't start on `after`,
        /// if it doesn't.
        fn refusal(&self, mode: &str, before: &Account, after: &Account) -> Option<String> {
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
            let (before, after) = ((before, "Home"), (after, "Work"));
            let why = keep_permission(&self.computer, &spec, before, after).err()?;
            assert!(why.contains("uses Work, "), "{why}");
            assert!(why.contains("Start it again with the account"), "{why}");
            let files = self.directory.path().to_str().unwrap();
            assert!(!why.contains(files), "{why}");
            Some(why)
        }

        fn moves(&self, mode: &str, before: &Account, after: &Account) -> bool {
            self.refusal(mode, before, after).is_none()
        }

        /// Checks that agents move between two accounts neither way, for their
        /// `kind` differs.
        fn refuses(&self, mode: &str, [one, other]: [&Account; 2], kind: &str) {
            for (before, after) in [(one, other), (other, one)] {
                let why = self.refusal(mode, before, after).expect(kind);
                let said = format!("whose {kind} differ from those of Home.");
                assert!(why.contains(&said), "{why}");
            }
        }

        /// Checks that accounts with the settings `one` and `other` don't take
        /// each other's agents, while ones with the same settings do.
        fn differ(&self, mode: &str, one: &str, other: &str, kind: &str) {
            let accounts = [one, other].map(|settings| self.with(settings));
            self.refuses(mode, accounts.each_ref(), kind);
            for (account, settings) in accounts.iter().zip([one, other]) {
                assert!(
                    self.moves(mode, account, &self.with(settings)),
                    "{settings}"
                );
            }
        }

        /// The same of accounts that differ in the one file.
        fn differ_in(&self, mode: &str, file: &str, text: &str, kind: &str) {
            let (has, plain) = (self.having(&[(file, text)]), self.having(&[]));
            self.refuses(mode, [&has, &plain], kind);
            assert!(self.moves(mode, &has, &self.having(&[(file, text)])));
        }

        fn agree(&self, mode: &str, one: &str, other: &str) {
            assert!(self.moves(mode, &self.with(one), &self.with(other)));
        }

        fn unreadable(&self, mode: &str) {
            let [one, other] = ["not settings"; 2].map(|settings| self.with(settings));
            let why = self.refusal(mode, &one, &other).unwrap();
            assert!(why.contains("can't read"), "{why}");
        }
    }

    #[test]
    fn a_claude_agent_needs_the_same_permission_settings() {
        let claude = Accounts::of(Provider::Claude);
        for (settings, kind) in [
            (r#"{"something-new":true}"#, "settings"),
            (r#"{"autoMode":{"allow":["any"]}}"#, "permission rules"),
            (r#"{"enabledPlugins":{"guard@tools":true}}"#, "plugins"),
            (r#"{"sandbox":{"enabled":true}}"#, "sandbox settings"),
            (
                r#"{"permissions":{"allow":["Bash(ls:*)"]}}"#,
                "permission rules",
            ),
            (
                r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#,
                "permission rules",
            ),
        ] {
            claude.differ("default", "{}", settings, kind);
            claude.differ("acceptEdits", "{}", settings, kind);
        }
        let hooks = r#""hooks":{"PreToolUse":[{"hooks":[]}]}"#;
        claude.differ(
            "default",
            &format!("{{{hooks}}}"),
            &format!(r#"{{{hooks},"disableAllHooks":true}}"#),
            "hooks",
        );
        claude.differ(
            "default",
            r#"{"sandbox":{},"hooks":{}}"#,
            r#"{"sandbox":{"enabled":true}}"#,
            "hooks and sandbox settings",
        );
        claude.differ_in("default", "agents/a.md", "permissionMode: auto", "agents");
        claude.differ_in(
            "default",
            "skills/a/SKILL.md",
            "allowed-tools: Bash",
            "skills",
        );
        claude.agree(
            "default",
            r#"{"model":"opus","theme":"dark"}"#,
            r#"{"theme":"light"}"#,
        );
        claude.unreadable("default");
    }

    /// Its state holds MCP servers and what a project was allowed, among much
    /// that says nothing of permissions.
    #[test]
    fn a_claude_agent_needs_the_same_project_state() {
        let state = |claude: &Accounts, remembered: &str| {
            let worktree = claude.directory.path().join("worktree");
            let state = format!(r#"{{"numStartups":4,"projects":{{{worktree:?}:{remembered}}}}}"#);
            claude.having(&[(".claude.json", state.as_str())])
        };
        // The main checkout's local settings apply in its linked worktrees too.
        for brings in ["worktree", "repository"] {
            let claude = Accounts::of(Provider::Claude);
            let plain = claude.having(&[]);
            let allows = state(&claude, r#"{"allowedTools":["Bash"]}"#);
            claude.refuses("default", [&plain, &allows], "permission rules");
            let trusts = r#"{"allowedTools":[],"hasTrustDialogAccepted":true}"#;
            let trusts = state(&claude, trusts);
            assert!(claude.moves("default", &plain, &trusts));
            // Trust decides what the project's own settings may do.
            claude.write(Path::new(brings).join(".claude/settings.local.json"), "{}");
            claude.refuses("default", [&plain, &trusts], "trusted projects");
            assert!(claude.moves("default", &plain, &claude.having(&[])));
        }
        Accounts::of(Provider::Claude).differ_in(
            "default",
            ".claude.json",
            r#"{"mcpServers":{"files":{"command":"files"}}}"#,
            "MCP servers",
        );
    }

    #[test]
    fn a_codex_agent_needs_the_same_permission_settings() {
        let codex = Accounts::of(Provider::Codex);
        for (settings, kind) in [
            ("something_new = true", "settings"),
            (r#"approvals_reviewer = "auto_review""#, "permission rules"),
            ("[features]\nhooks = false", "settings"),
            (
                "[sandbox_workspace_write]\nnetwork_access = true",
                "sandbox settings",
            ),
        ] {
            codex.differ("never/read-only", "", settings, kind);
            codex.differ("on-request/workspace-write", "", settings, kind);
        }
        let mode = "on-request/read-only";
        codex.differ_in(mode, "hooks.json", "{}", "hooks");
        codex.differ_in(
            mode,
            "rules/default.rules",
            r#"network_rule(host="example.com", protocol="https", decision="deny")"#,
            "permission rules",
        );
        // `never` alone leaves the sandbox to the account.
        codex.differ(
            "never",
            r#"sandbox_mode = "read-only""#,
            r#"sandbox_mode = "danger-full-access""#,
            "sandbox settings",
        );
        codex.agree(
            mode,
            "model = \"a\"\n[tui]\ntheme = \"dark\"",
            "model = \"b\"",
        );
        codex.unreadable(mode);
    }

    #[test]
    fn an_antigravity_agent_needs_the_same_permission_settings() {
        let antigravity = Accounts::of(Provider::Antigravity);
        for (one, other, kind) in [
            ("{}", r#"{"something-new":true}"#, "settings"),
            ("{}", r#"{"toolPermission":"strict"}"#, "permission rules"),
            (
                r#"{"toolPermission":"strict","permissions":{"deny":["command(rm)"]}}"#,
                r#"{"toolPermission":"strict"}"#,
                "permission rules",
            ),
            (
                r#"{"toolPermission":"proceed-in-sandbox"}"#,
                r#"{"toolPermission":"proceed-in-sandbox","enableTerminalSandbox":true}"#,
                "sandbox settings",
            ),
        ] {
            antigravity.differ("default", one, other, kind);
        }
        antigravity.differ_in("default", "config/hooks.json", "{}", "settings");
        antigravity.agree(
            "default",
            r#"{"model":"a","colorScheme":"dark"}"#,
            r#"{"model":"b"}"#,
        );
        antigravity.unreadable("default");
        // cagents installs its own plugin for each account.
        let installed = antigravity.having(&[("config/plugins/cagents/hooks.json", "{}")]);
        assert!(antigravity.moves("default", &antigravity.with("{}"), &installed));
    }

    #[test]
    fn a_mode_either_account_forbids_is_not_gained_by_moving() {
        let claude = Accounts::of(Provider::Claude);
        let bypass = "bypassPermissions";
        let forbids = r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#;
        let plain = claude.with("{}");
        let allows = |before: &Account, after: &Account| {
            let why = claude.refusal(bypass, before, after);
            assert!(
                why.iter().all(|why| why.contains("doesn't allow")),
                "{why:?}"
            );
            why.is_none()
        };
        assert!(!allows(&claude.with(forbids), &plain));
        assert!(!allows(&plain, &claude.with(forbids)));
        assert!(allows(&plain, &claude.with("{}")));
        claude.write("policy/claude/managed-settings.json", forbids);
        assert!(!allows(&plain, &claude.with("{}")));
    }

    /// Accounts often share a folder, which then needs no reading.
    #[test]
    fn accounts_that_share_their_files_are_the_same() {
        let codex = Accounts::of(Provider::Codex);
        let accounts = [codex.having(&[]), codex.having(&[])];
        codex.write("shared/default.rules", "");
        let shared = codex.directory.path().join("shared");
        // It can't be read whole, for it leads nowhere.
        std::os::unix::fs::symlink("nowhere", shared.join("broken.rules")).unwrap();
        for account in &accounts {
            let home = account.home_directory(&|_| None).unwrap();
            std::os::unix::fs::symlink(&shared, home.join("rules")).unwrap();
        }
        let [one, other] = &accounts;
        assert!(codex.moves("on-request/read-only", one, other));
        assert!(!codex.moves("on-request/read-only", one, &codex.having(&[])));
    }
}
