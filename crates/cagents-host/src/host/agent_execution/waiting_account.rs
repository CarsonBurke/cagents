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
//! The mode the agent was accepted with is never changed, and one that either
//! account forbids doesn't move. What the mode leaves to an account's own
//! settings must allow no more than it did, and where that can't be compared
//! the agent doesn't start ([`keep_permission`]). Compared are:
//!
//! - the mode itself where none was named, and the sandbox of a Codex approval
//!   policy named without one;
//! - Claude's `permissions.ask`, `permissions.deny` and
//!   `permissions.additionalDirectories`. Its `sandbox` must be the same, and so
//!   must `autoMode` and the hooks that can refuse a tool, where there are any;
//! - what Codex's `sandbox_workspace_write` reaches where the agent runs in that
//!   sandbox. Its profiles must be the same, and so must its hooks and the files
//!   of command rules that ask or refuse, where there are any, and the projects
//!   it trusts where a project configures it;
//! - Antigravity's `toolPermission`, sandbox, `permissions.ask` and
//!   `permissions.deny`.
//!
//! Two accounts for which Codex is configured alike need no known mode. Of a
//! removed account nothing is known, so its agent goes on only in a mode that
//! approves nothing by itself, where no settings do either.
//!
//! Nothing else is compared, such as the rules that allow an action unasked, as
//! when an agent starts or moves at a usage limit.

use super::{
    SharedRegistry,
    account_selection::{AccountSelection, ReservationGuard, Routing, Work},
    starting,
};
use crate::{
    account::Account,
    agent::{
        Provider,
        antigravity::{self, ToolPermission},
    },
    agent_execution::{
        Accepted, Spec, Target,
        permission::{self, Restriction},
    },
    chat::{self, draft_permission, managed_permission, permission_mode},
    host::state::SharedHost,
    model::{LaunchRecipe, RunId, TerminalId},
    new_agents,
};
use std::{
    io,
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
    keep_permission(spec, before.as_ref(), &account, name)?;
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

/// Refuses `account`, called `name`, for an agent accepted with `spec` where it
/// forbids the agent's permission mode, or where its settings may allow the
/// agent more than those of `before` did, the account it leaves. That is `None`
/// once it was removed, and nothing tells what its settings were: an agent goes
/// on then only if neither its mode nor any settings approve edits, or commands
/// that do more than read.
fn keep_permission(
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
            let mut recipe = new_agents::policy_recipe(provider, &spec.target.directory);
            account.bind_home(&mut recipe)?;
            Ok(managed_permission::forbids_mode(&recipe, provider, mode))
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
    let mode = starts_in(spec, account)?;
    let Some(before) = before else {
        let asks = mode
            .as_deref()
            .is_some_and(|mode| permission::acts_unasked(provider, mode) == Some(false));
        return if asks && !settings_skip_asking(spec, account) {
            Ok(())
        } else {
            Err(format!(
                "the account it was accepted with was removed, so cagents can't tell whether it would be allowed more on {name}. Start it again if that is meant"
            ))
        };
    };
    let refusals = provider != Provider::Codex || keeps_codex_refusals(before, account);
    if refusals && same_codex_config(provider, before, account) {
        return Ok(());
    }
    if !refusals || !settings_allow_no_more(spec, before, account, mode.as_deref()) {
        return Err(format!(
            "it would now run on {name}, whose settings may allow it more than those it was accepted with. Start it again if that is meant"
        ));
    }
    let was = starts_in(spec, before)?;
    match (was, mode) {
        (Some(was), Some(mode)) if permission::allows_no_more(provider, &was, &mode) => Ok(()),
        (Some(_), Some(mode)) => Err(format!(
            "it would now run on {name}, whose settings start it in the permission mode {}, which may allow more than it was accepted with. Start it again and choose a permission mode",
            permission_mode::label(provider, &mode)
        )),
        _ => Err(format!(
            "it would now run on {name}, and cagents can't tell whether the settings there allow it more than those it was accepted with. Start it again and choose a permission mode"
        )),
    }
}

type Settings = serde_json::Map<String, serde_json::Value>;

fn home_directory(account: &Account) -> Option<PathBuf> {
    account.home_directory(&|name| std::env::var(name).ok())
}

/// The settings at `path`, empty where there are none. `None` where they can't
/// be read.
fn settings_at(path: &Path) -> Option<Settings> {
    antigravity::read_settings(path)
        .ok()
        .map(Option::unwrap_or_default)
}

/// Claude's own settings for `account`, which its projects' add to. `None`
/// where they can't be read.
fn claude_settings(account: &Account) -> Option<Settings> {
    settings_at(&home_directory(account)?.join("settings.json"))
}

/// Whether Claude's `settings` approve edits or commands by themselves: with
/// the sandbox, which lets the commands inside it run unasked, or with the mode
/// they choose for an agent that names none.
fn claude_approves(spec: &Spec, settings: &Settings) -> bool {
    let sandboxed = settings
        .get("sandbox")
        .and_then(|sandbox| sandbox.get("enabled"))
        .is_some_and(|enabled| *enabled != serde_json::Value::Bool(false));
    let mode = settings
        .get("permissions")
        .and_then(|permissions| permissions.get("defaultMode"));
    sandboxed
        || spec.permission_mode.is_none()
            && mode.is_some_and(|mode| {
                mode.as_str()
                    .and_then(|mode| permission::acts_unasked(spec.provider, mode))
                    != Some(false)
            })
}

/// `directory` and those above it whose settings a provider may read as a
/// project's. The user's own home holds no project's.
fn project_directories(directory: &Path) -> impl Iterator<Item = &Path> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    directory
        .ancestors()
        .take_while(move |directory| home.as_deref() != Some(*directory))
}

/// Antigravity's own settings an agent started with `spec` on `account` follows.
/// `None` where they can't be read.
fn antigravity_settings(spec: &Spec, account: &Account) -> Option<Settings> {
    let recipe = new_recipe(spec, account).ok()?;
    chat::antigravity_account_settings(&recipe)
        .ok()
        .map(Option::unwrap_or_default)
}

/// Whether Antigravity asks as its default mode does under `settings`, or more.
/// A value it doesn't document may mean anything.
fn antigravity_asks(settings: &Settings) -> bool {
    matches!(
        ToolPermission::from_settings(settings),
        Some(ToolPermission::RequestReview | ToolPermission::Strict)
    )
}

/// Whether an agent started with `spec` on `account` may act unasked in a mode
/// that asks, because the account's settings or its project's say so. Settings
/// that can't be read may.
fn settings_skip_asking(spec: &Spec, account: &Account) -> bool {
    match spec.provider {
        Provider::Claude => {
            let project = project_directories(&spec.target.directory).flat_map(|directory| {
                ["settings.json", "settings.local.json"]
                    .map(|file| settings_at(&directory.join(".claude").join(file)))
            });
            std::iter::once(claude_settings(account))
                .chain(project)
                .any(|settings| settings.is_none_or(|settings| claude_approves(spec, &settings)))
        }
        Provider::Antigravity => {
            antigravity_settings(spec, account).is_none_or(|settings| !antigravity_asks(&settings))
        }
        Provider::Codex => codex_config(account)
            .is_none_or(|config| CODEX_PROFILES.iter().any(|key| config.contains_key(*key))),
        Provider::Muse | Provider::Omp => false,
    }
}

/// Whether what `account`'s settings say beside the mode allows an agent started
/// with `spec` no more than `before`'s do. `mode` is the one it would start in.
/// Settings that can't be read may allow more.
fn settings_allow_no_more(
    spec: &Spec,
    before: &Account,
    account: &Account,
    mode: Option<&str>,
) -> bool {
    match spec.provider {
        Provider::Claude => {
            claude_settings(before)
                .zip(claude_settings(account))
                .is_some_and(|(before, after)| {
                    // A sandbox confines commands, but also lets them run
                    // unasked, so neither with nor without one is stricter.
                    before.get("sandbox") == after.get("sandbox")
                        && kept(before.get("autoMode"), after.get("autoMode"))
                        && ["PreToolUse", "PermissionRequest"]
                            .into_iter()
                            .all(|event| {
                                let hooks = |settings: &Settings| {
                                    settings
                                        .get("hooks")
                                        .and_then(|hooks| hooks.get(event))
                                        .cloned()
                                };
                                kept(hooks(&before), hooks(&after))
                            })
                        && keeps_rules(&before, &after)
                        && within(
                            &rules(&after, &["additionalDirectories"]),
                            &rules(&before, &["additionalDirectories"]),
                        )
                })
        }
        Provider::Antigravity => {
            let reviewed = spec.permission_mode.as_deref() != Some(chat::ANTIGRAVITY_BYPASS);
            antigravity_settings(spec, before)
                .zip(antigravity_settings(spec, account))
                .is_some_and(|(before, after)| {
                    let kept = antigravity::restrictions(&[], &after, reviewed);
                    // Its rules are compared one by one, also under strict
                    // review, which hides them there.
                    antigravity::restrictions(&[], &before, reviewed)
                        .iter()
                        .all(|restriction| {
                            *restriction == Restriction::PermissionRules
                                || kept.contains(restriction)
                        })
                        && (!reviewed
                            || antigravity_asks(&after)
                            || before.get("toolPermission") == after.get("toolPermission"))
                        && keeps_rules(&before, &after)
                })
        }
        Provider::Codex => {
            codex_config(before)
                .zip(codex_config(account))
                .is_some_and(|(before, after)| {
                    let same = |key: &str| before.get(key) == after.get(key);
                    let hooks = kept(before.get("hooks"), after.get("hooks"));
                    let workspace = mode.is_some_and(|mode| {
                        permission_mode::spec_mode(spec.provider, mode)
                            .ends_with("/workspace-write")
                    });
                    hooks
                        && CODEX_PROFILES.into_iter().all(same)
                        && (!after.contains_key("profile") || same("profiles"))
                        && (same("projects") || !project_configures_codex(&spec.target))
                        && (!workspace || workspace_allows_no_more(&before, &after))
                })
        }
        // They have one account each, so nothing moves.
        Provider::Muse | Provider::Omp => false,
    }
}

/// The entries of the lists `kinds` of the `permissions` in `settings`.
fn rules(settings: &Settings, kinds: &[&str]) -> Vec<serde_json::Value> {
    kinds
        .iter()
        .filter_map(|kind| settings.get("permissions")?.get(*kind)?.as_array())
        .flatten()
        .cloned()
        .collect()
}

/// Whether what may refuse something is the same `after`, if there was any
/// `before`.
fn kept<T: PartialEq>(before: Option<T>, after: Option<T>) -> bool {
    before.is_none() || before == after
}

fn within<T: PartialEq>(some: &[T], all: &[T]) -> bool {
    some.iter().all(|one| all.contains(one))
}

/// Whether `after` denies all that `before` does, and at least asks about all
/// that `before` asks about.
fn keeps_rules(before: &Settings, after: &Settings) -> bool {
    within(&rules(before, &["deny"]), &rules(after, &["deny"]))
        && within(&rules(before, &["ask"]), &rules(after, &["ask", "deny"]))
}

/// The keys of Codex's configuration that choose a set of permissions of its own.
const CODEX_PROFILES: [&str; 3] = ["profile", "default_permissions", "permissions"];

/// Codex's configuration for `account`. `None` where it can't be read.
fn codex_config(account: &Account) -> Option<toml::Table> {
    match text_at(&home_directory(account)?.join("config.toml")) {
        Ok(Some(config)) => config.parse().ok(),
        Ok(None) => Some(toml::Table::new()),
        Err(_) => None,
    }
}

/// The text of the file at `path`, or `None` where there is none.
fn text_at(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether what may refuse a command beside Codex's configuration for `before`
/// is there for `after` too: its hooks, and its files of command rules that ask
/// or refuse. Those that only allow need not be.
fn keeps_codex_refusals(before: &Account, after: &Account) -> bool {
    let compare = || -> io::Result<bool> {
        let (Some(before), Some(after)) = (home_directory(before), home_directory(after)) else {
            return Ok(false);
        };
        if !kept(
            text_at(&before.join("hooks.json"))?,
            text_at(&after.join("hooks.json"))?,
        ) {
            return Ok(false);
        }
        let rules = match std::fs::read_dir(before.join("rules")) {
            Ok(rules) => rules,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        for file in rules {
            let file = file?;
            if file.path().extension().is_none_or(|kind| kind != "rules") {
                continue;
            }
            let text = text_at(&file.path())?;
            let refuses = text
                .as_deref()
                .is_some_and(|text| text.contains("forbidden") || text.contains("prompt"));
            if refuses && text != text_at(&after.join("rules").join(file.file_name()))? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    compare().unwrap_or(false)
}

/// Whether Codex is configured alike for both accounts, as for those that share
/// this computer's configuration. An agent is then allowed the same on both,
/// also where cagents can't tell what.
fn same_codex_config(provider: Provider, one: &Account, other: &Account) -> bool {
    provider == Provider::Codex
        && codex_config(one).is_some_and(|config| codex_config(other) == Some(config))
}

/// Whether a project's own Codex configuration, hooks or command rules may apply
/// at `target`, which they do once the account trusts the project. A linked
/// worktree has the hooks of its repository's checkout.
fn project_configures_codex(target: &Target) -> bool {
    project_directories(&target.directory)
        .chain(project_directories(&target.repository))
        .any(|directory| {
            ["config.toml", "hooks.json", "rules"].iter().any(|name| {
                directory
                    .join(".codex")
                    .join(name)
                    .try_exists()
                    .unwrap_or(true)
            })
        })
}

/// Whether Codex's `workspace-write` sandbox as `after` sets it up reaches no
/// further than as `before` does.
fn workspace_allows_no_more(before: &toml::Table, after: &toml::Table) -> bool {
    let setting = |config: &toml::Table, key: &str| {
        config
            .get("sandbox_workspace_write")
            .and_then(|workspace| workspace.get(key))
            .cloned()
    };
    let on = |config, key| setting(config, key) == Some(toml::Value::Boolean(true));
    let roots = |config| match setting(config, "writable_roots") {
        Some(toml::Value::Array(roots)) => roots,
        _ => Vec::new(),
    };
    (!on(after, "network_access") || on(before, "network_access"))
        && within(&roots(after), &roots(before))
        && ["exclude_tmpdir_env_var", "exclude_slash_tmp"]
            .into_iter()
            .all(|excluded| !on(before, excluded) || on(after, excluded))
}

/// How a new conversation of `spec`'s provider launches on `account`, before
/// the agent's own settings are added.
fn new_recipe(spec: &Spec, account: &Account) -> Result<LaunchRecipe, String> {
    chat::fresh_session(
        spec.provider,
        TerminalId::new(),
        spec.target.directory.clone(),
        account,
    )
    .map(|session| session.launch.recipe)
}

/// The whole mode an agent started with `spec` begins in on `account`, as its
/// provider's drafts or its launch spec name it. The account's settings say what
/// `spec` leaves out: all of it, or the sandbox where it names one of Codex's
/// approval policies alone. `None` where that can't be told before the provider
/// says.
fn starts_in(spec: &Spec, account: &Account) -> Result<Option<String>, String> {
    let provider = spec.provider;
    let named = spec.permission_mode.as_deref();
    if let Some(mode) = named
        && (provider != Provider::Codex || mode.contains('/'))
    {
        return Ok(Some(mode.to_owned()));
    }
    let mut recipe = new_recipe(spec, account)?;
    if let Some(approval) = named {
        recipe
            .arguments
            .extend(["--ask-for-approval".into(), approval.to_owned()]);
    }
    Ok(if provider != Provider::Antigravity {
        draft_permission::draft(&recipe, provider)
    } else if chat::antigravity_configured_bypass(&recipe) {
        Some(chat::ANTIGRAVITY_BYPASS.to_owned())
    } else {
        chat::acp_permission_mode(&recipe, provider)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::Surface;

    /// Accounts of `provider`, each with settings of its own.
    struct Accounts {
        provider: Provider,
        directory: tempfile::TempDir,
    }

    impl Accounts {
        fn of(provider: Provider) -> Self {
            Self {
                provider,
                directory: crate::fixture_tempdir().unwrap(),
            }
        }

        fn with(&self, settings: &str) -> Account {
            let key = uuid::Uuid::new_v4();
            let home = self.directory.path().join(key.to_string());
            let file = match self.provider {
                Provider::Codex => "config.toml",
                Provider::Antigravity => "antigravity-cli/settings.json",
                _ => "settings.json",
            };
            let file = home.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, settings).unwrap();
            Account::managed(self.provider, key, home)
        }

        fn spec(&self, mode: Option<&str>) -> Spec {
            let project = self.directory.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            Spec {
                provider: self.provider,
                account: None,
                target: Target {
                    repository: project.clone(),
                    directory: project,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: mode.map(str::to_owned),
                reasoning_effort: None,
            }
        }

        /// Whether an agent accepted in `mode` under the settings `before`
        /// goes on under `after`. Without `before` its account was removed.
        fn moves(&self, mode: Option<&str>, before: Option<&str>, after: &str) -> bool {
            let spec = self.spec(mode);
            let before = before.map(|settings| self.with(settings));
            self.goes(&spec, before.as_ref(), &self.with(after))
        }

        fn goes(&self, spec: &Spec, before: Option<&Account>, after: &Account) -> bool {
            let kept = keep_permission(spec, before, after, "Work");
            if let Err(why) = &kept {
                assert!(why.contains("Start it again"), "{why}");
            }
            kept.is_ok()
        }
    }

    const READ_ONLY: &str = r#"sandbox_mode = "read-only""#;
    const FULL_ACCESS: &str = r#"sandbox_mode = "danger-full-access""#;

    /// `never` alone leaves the sandbox to the account.
    #[test]
    fn a_codex_policy_without_a_sandbox_takes_no_looser_one() {
        let codex = Accounts::of(Provider::Codex);
        let never = Some("never");
        assert!(!codex.moves(never, Some(READ_ONLY), FULL_ACCESS));
        assert!(codex.moves(never, Some(FULL_ACCESS), READ_ONLY));
        assert!(!codex.moves(never, None, FULL_ACCESS));
        // Only the account's settings said which sandbox it had.
        assert!(!codex.moves(never, Some(""), FULL_ACCESS));
        assert!(!codex.moves(never, Some(READ_ONLY), ""));
        assert!(!codex.moves(never, None, ""));
        assert!(codex.moves(never, Some(""), ""));
        // One that names it is the same everywhere.
        let whole = Some("never/read-only");
        assert!(codex.moves(whole, Some(READ_ONLY), FULL_ACCESS));
        assert!(codex.moves(whole, None, FULL_ACCESS));
    }

    #[test]
    fn a_codex_workspace_reaches_no_further_on_another_account() {
        let codex = Accounts::of(Provider::Codex);
        let mode = Some("on-request/workspace-write");
        let network = "[sandbox_workspace_write]\nnetwork_access = true";
        let root = "[sandbox_workspace_write]\nwritable_roots = [\"/srv\"]";
        let no_tmp = "[sandbox_workspace_write]\nexclude_slash_tmp = true";
        for wider in [network, root] {
            assert!(!codex.moves(mode, Some(""), wider), "{wider}");
            assert!(codex.moves(mode, Some(wider), ""), "{wider}");
            assert!(codex.moves(mode, Some(wider), &format!("model = \"a\"\n{wider}")));
            // Another sandbox doesn't follow it.
            assert!(codex.moves(Some("on-request/read-only"), Some(""), wider));
        }
        assert!(!codex.moves(mode, Some(no_tmp), ""));
        assert!(codex.moves(mode, Some(""), no_tmp));
        assert!(!codex.moves(mode, Some(""), "not toml"));
        // What the removed account's sandbox reached can't be told.
        assert!(!codex.moves(mode, None, ""));
    }

    #[test]
    fn a_claude_agent_keeps_its_accounts_sandbox_and_rules() {
        let claude = Accounts::of(Provider::Claude);
        let sandbox = r#"{"sandbox":{"enabled":true}}"#;
        let denies = r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#;
        let asks = r#"{"permissions":{"ask":["Bash(rm:*)"]}}"#;
        let reaches = r#"{"permissions":{"additionalDirectories":["/srv"]}}"#;
        for mode in [Some("default"), Some("bypassPermissions")] {
            assert!(claude.moves(mode, Some("{}"), "{}"));
            assert!(claude.moves(mode, Some(sandbox), sandbox));
            assert!(!claude.moves(mode, Some(sandbox), "{}"));
            assert!(!claude.moves(mode, Some("{}"), sandbox));
            assert!(claude.moves(mode, Some("{}"), denies));
            assert!(claude.moves(mode, Some(asks), denies));
            assert!(!claude.moves(mode, Some(denies), asks));
            assert!(!claude.moves(mode, Some(denies), "{}"));
            assert!(claude.moves(mode, Some(reaches), "{}"));
            assert!(!claude.moves(mode, Some("{}"), reaches));
            assert!(!claude.moves(mode, Some("{}"), "not json"));
            assert!(!claude.moves(mode, Some("not json"), "{}"));
        }
        // Once the account was removed, only an agent that asks goes on.
        assert!(claude.moves(Some("default"), None, "{}"));
        assert!(!claude.moves(Some("default"), None, sandbox));
        assert!(!claude.moves(Some("acceptEdits"), None, "{}"));
        assert!(!claude.moves(Some("bypassPermissions"), None, "{}"));
    }

    /// Neither account's word on a mode is dropped by a move.
    #[test]
    fn a_mode_the_first_account_forbids_is_not_gained_by_moving() {
        let claude = Accounts::of(Provider::Claude);
        let forbids = r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#;
        let bypass = Some("bypassPermissions");
        assert!(!claude.moves(bypass, Some(forbids), "{}"));
        assert!(!claude.moves(bypass, Some("{}"), forbids));
        assert!(claude.moves(Some("default"), Some(forbids), "{}"));
    }

    #[test]
    fn a_claude_agent_keeps_the_hooks_that_can_refuse_a_tool() {
        let claude = Accounts::of(Provider::Claude);
        let refuses = r#"{"hooks":{"PreToolUse":[{"hooks":[]}]}}"#;
        let tells = r#"{"hooks":{"Stop":[{"hooks":[]}]}}"#;
        let mode = Some("default");
        assert!(!claude.moves(mode, Some(refuses), "{}"));
        assert!(claude.moves(mode, Some(refuses), refuses));
        assert!(claude.moves(mode, Some(tells), "{}"));
    }

    /// A project's settings can approve edits where no account's do.
    #[test]
    fn a_project_can_approve_edits_for_an_agent_without_a_mode() {
        let claude = Accounts::of(Provider::Claude);
        let account = claude.with("{}");
        let (unnamed, asks) = (claude.spec(None), claude.spec(Some("default")));
        assert!(!settings_skip_asking(&unnamed, &account));
        let settings = unnamed.target.directory.join(".claude");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(
            settings.join("settings.json"),
            r#"{"permissions":{"defaultMode":"acceptEdits"}}"#,
        )
        .unwrap();
        assert!(settings_skip_asking(&unnamed, &account));
        // The mode it was given overrides the project's.
        assert!(!settings_skip_asking(&asks, &account));
    }

    #[test]
    fn a_codex_agent_keeps_the_rules_and_hooks_that_can_refuse_a_command() {
        let codex = Accounts::of(Provider::Codex);
        let spec = codex.spec(Some("on-request/read-only"));
        let with = |file: &str, text: &str| {
            let account = codex.with("");
            let file = home_directory(&account).unwrap().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
            account
        };
        let plain = codex.with("");
        for (file, text) in [
            (
                "rules/default.rules",
                r#"prefix_rule(pattern=["rm"], decision="forbidden")"#,
            ),
            ("hooks.json", "{}"),
        ] {
            let refuses = with(file, text);
            assert!(!codex.goes(&spec, Some(&refuses), &plain), "{file}");
            assert!(codex.goes(&spec, Some(&refuses), &with(file, text)));
            assert!(codex.goes(&spec, Some(&plain), &refuses));
        }
        let allows = with(
            "rules/default.rules",
            r#"prefix_rule(pattern=["ls"], decision="allow")"#,
        );
        assert!(codex.goes(&spec, Some(&allows), &plain));
    }

    /// What a project brings applies once an account trusts it.
    #[test]
    fn a_codex_project_that_brings_rules_needs_the_same_trust() {
        let codex = Accounts::of(Provider::Codex);
        let mode = Some("on-request/read-only");
        let project = codex.directory.path().join("project");
        let trusts = format!("[projects.{project:?}]\ntrust_level = \"trusted\"");
        assert!(codex.moves(mode, Some(""), &trusts));
        std::fs::create_dir_all(project.join(".codex/rules")).unwrap();
        assert!(!codex.moves(mode, Some(""), &trusts));
        assert!(codex.moves(mode, Some(&trusts), &trusts));
    }

    /// Strict review asks whatever the mode, so an agent whose mode stays the
    /// same would still be asked less without it.
    #[test]
    fn an_antigravity_agent_keeps_what_its_accounts_settings_restrict() {
        let antigravity = Accounts::of(Provider::Antigravity);
        let strict = r#"{"toolPermission":"strict"}"#;
        let sandbox = r#"{"enableTerminalSandbox":true}"#;
        let denies = r#"{"permissions":{"deny":["command(rm)"]}}"#;
        let denies_other = r#"{"permissions":{"deny":["command(ls)"]}}"#;
        let strict_denies = r#"{"toolPermission":"strict","permissions":{"deny":["command(rm)"]}}"#;
        for mode in [None, Some("default")] {
            assert!(antigravity.moves(mode, Some(strict), strict));
            assert!(antigravity.moves(mode, Some("{}"), strict));
            assert!(antigravity.moves(mode, Some("{}"), denies));
            assert!(antigravity.moves(mode, Some(denies), strict_denies));
            for (before, after) in [
                (strict, "{}"),
                (sandbox, "{}"),
                (denies, "{}"),
                (denies, denies_other),
                (strict_denies, strict),
                (strict_denies, denies),
                ("{}", r#"{"toolPermission":"proceed-in-sandbox"}"#),
                ("{}", r#"{"toolPermission":"something-new"}"#),
            ] {
                assert!(
                    !antigravity.moves(mode, Some(before), after),
                    "{before} to {after}"
                );
            }
            assert!(antigravity.moves(mode, None, "{}"));
            assert!(!antigravity.moves(mode, None, r#"{"toolPermission":"proceed-in-sandbox"}"#));
        }
    }
}
