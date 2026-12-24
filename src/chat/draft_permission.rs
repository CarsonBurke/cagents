//! The permission mode a draft conversation's launch starts in, as its
//! provider would choose it, read before the provider runs.
//!
//! A launch's own arguments are read wherever it is shown; the provider's
//! configuration is read on the machine that runs the agent, which for a
//! device window is the device's daemon.
pub use super::managed_permission::forbids_mode;
use super::managed_permission::{CODEX_REQUIREMENTS, codex_allowlist};
use crate::agent::Provider;
use crate::model::LaunchRecipe;
use crate::project_trust::{codex_file, codex_starts_in};
use std::path::{Path, PathBuf};

/// The mode the provider's own configuration starts `recipe` in, for a launch
/// whose arguments leave it to that configuration
/// ([`PermissionPreview::ReadConfig`]); `None` when it can't be told before the
/// provider reports it. Claude's defaults to manual. Antigravity's is read
/// from its accounts, and other providers name theirs on the command line.
pub fn configured(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    match provider {
        Provider::Claude => {
            super::claude_configured_default_mode(recipe).or_else(|| Some("manual".into()))
        }
        Provider::Codex => codex_draft_permission_mode(recipe, Path::new(CODEX_REQUIREMENTS)),
        Provider::Antigravity | Provider::Muse | Provider::Omp => None,
    }
}

/// The mode a Claude or Codex draft starts in, from its launch and, where
/// that leaves it to them, the provider's files on this machine.
pub fn draft(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        PermissionPreview::ReadConfig => configured(recipe, provider),
    }
}

/// The mode a draft launched as `recipe` starts in where `chosen` was asked
/// for: `chosen`, or, where policy forbids it, the nearest stricter mode that
/// policy allows. `None` when there is none, and the person has to choose;
/// the provider's own default doesn't stand in, since it can allow more.
pub fn chosen_or_stricter(
    recipe: &LaunchRecipe,
    provider: Provider,
    chosen: &str,
) -> Option<String> {
    if !forbids_mode(recipe, provider, chosen) {
        return Some(chosen.to_owned());
    }
    let allowed: Vec<_> = super::permission_mode::draft_modes(provider)
        .into_iter()
        .filter(|mode| !forbids_mode(recipe, provider, mode))
        .collect();
    crate::agent_execution::permission::nearest_stricter(provider, chosen, &allowed)
        .map(str::to_owned)
}

/// What a launch's own command line and environment say of the permission
/// mode its conversation starts in.
#[derive(Debug, PartialEq)]
pub enum PermissionPreview {
    /// They name it, or say it can't be known before the provider reports it.
    Known(Option<String>),
    /// It is the provider's configured choice, read from the files of the
    /// machine that runs the agent ([`configured`]).
    ReadConfig,
}

pub fn recipe_permission_mode(recipe: &LaunchRecipe, provider: Provider) -> PermissionPreview {
    let arguments = &recipe.arguments;
    match provider {
        Provider::Claude => {
            if arguments
                .iter()
                .any(|argument| argument == "--dangerously-skip-permissions")
            {
                return PermissionPreview::Known(Some("bypassPermissions".into()));
            }
            let explicit = arguments
                .iter()
                .enumerate()
                .find_map(|(index, argument)| {
                    argument
                        .strip_prefix("--permission-mode=")
                        .or_else(|| {
                            (argument == "--permission-mode")
                                .then(|| arguments.get(index + 1).map(String::as_str))
                                .flatten()
                        })
                        .map(|mode| if mode == "default" { "manual" } else { mode }.to_owned())
                })
                .or_else(|| {
                    (!recipe
                        .unset_environment
                        .contains("CLAUDE_CODE_PERMISSION_MODE"))
                    .then(|| {
                        recipe
                            .environment
                            .get("CLAUDE_CODE_PERMISSION_MODE")
                            .map(|mode| if mode == "default" { "manual" } else { mode }.to_owned())
                    })
                    .flatten()
                });
            explicit.map_or(PermissionPreview::ReadConfig, |mode| {
                PermissionPreview::Known(Some(mode))
            })
        }
        Provider::Codex => match codex_recipe_policy(recipe) {
            CodexRecipePolicy::Known(mode) => PermissionPreview::Known(mode),
            CodexRecipePolicy::Config { .. } => PermissionPreview::ReadConfig,
        },
        Provider::Antigravity => {
            if super::antigravity_bypasses(recipe) {
                PermissionPreview::Known(Some(super::ANTIGRAVITY_BYPASS.into()))
            } else if super::antigravity_names_permissions(recipe) {
                PermissionPreview::Known(super::acp_permission_mode(recipe, provider))
            } else {
                PermissionPreview::ReadConfig
            }
        }
        Provider::Muse => PermissionPreview::Known(super::acp_permission_mode(recipe, provider)),
        Provider::Omp => PermissionPreview::Known(None),
    }
}

enum CodexRecipePolicy<'a> {
    Known(Option<String>),
    Config {
        approval: Option<&'a str>,
        sandbox: Option<&'a str>,
    },
}

fn codex_recipe_policy(recipe: &LaunchRecipe) -> CodexRecipePolicy<'_> {
    let arguments = &recipe.arguments;
    if arguments.iter().any(|argument| {
        matches!(
            argument.as_str(),
            "--yolo" | "--dangerously-bypass-approvals-and-sandbox"
        )
    }) {
        return CodexRecipePolicy::Known(Some("yolo".into()));
    }
    // These recipes are not supported for new native threads. Do not guess
    // which profile or config override a resumed provider thread uses.
    if arguments.iter().any(|argument| {
        matches!(argument.as_str(), "-p" | "--profile") || argument.starts_with("--profile=")
    }) {
        return CodexRecipePolicy::Known(None);
    }
    if arguments.iter().enumerate().any(|(index, argument)| {
        let override_value = argument.strip_prefix("--config=").or_else(|| {
            matches!(argument.as_str(), "-c" | "--config")
                .then(|| arguments.get(index + 1).map(String::as_str))
                .flatten()
        });
        override_value.is_some_and(|value| {
            value.split_once('=').is_some_and(|(key, _)| {
                matches!(
                    key.trim(),
                    "approval_policy" | "sandbox_mode" | "default_permissions" | "permissions"
                )
            })
        })
    }) {
        return CodexRecipePolicy::Known(None);
    }
    let flag = |short: &str, long: &str| {
        arguments
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, argument)| {
                argument.strip_prefix(&format!("{long}=")).or_else(|| {
                    (argument == short || argument == long)
                        .then(|| arguments.get(index + 1).map(String::as_str))
                        .flatten()
                })
            })
    };
    let explicit_approval = flag("-a", "--ask-for-approval");
    let explicit_sandbox = flag("-s", "--sandbox");
    match (explicit_approval, explicit_sandbox) {
        (Some(approval), Some(sandbox)) => {
            CodexRecipePolicy::Known(codex_mode(Some(approval), Some(sandbox)))
        }
        (approval, sandbox) => CodexRecipePolicy::Config { approval, sandbox },
    }
}

/// The mode a thread with this approval policy and sandbox reports: one of
/// the named modes, or else the pair as a launch spells it.
fn codex_mode(approval: Option<&str>, sandbox: Option<&str>) -> Option<String> {
    match (approval?, sandbox?) {
        ("never", "danger-full-access") => Some("yolo".into()),
        ("on-request", "workspace-write") => Some("workspaceWrite".into()),
        ("on-request", "read-only") => Some("readOnly".into()),
        (approval, sandbox) => {
            let pair = format!("{approval}/{sandbox}");
            super::permission_mode::is_codex_pair(&pair).then_some(pair)
        }
    }
}

/// Preview the launch policy without changing the CLI's configuration. Once
/// connected, the thread's own reported policy replaces this preview.
fn codex_draft_permission_mode(recipe: &LaunchRecipe, requirements_file: &Path) -> Option<String> {
    let (explicit_approval, explicit_sandbox) = match codex_recipe_policy(recipe) {
        CodexRecipePolicy::Known(mode) => return mode,
        CodexRecipePolicy::Config { approval, sandbox } => (approval, sandbox),
    };
    let environment = |name: &str| {
        (!recipe.unset_environment.iter().any(|unset| unset == name))
            .then(|| {
                recipe
                    .environment
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
            })
            .flatten()
    };
    let root = environment("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| environment("HOME").map(|home| PathBuf::from(home).join(".codex")));
    let root = root.map(|root| {
        if root.is_absolute() {
            root
        } else {
            recipe.working_directory.join(root)
        }
    })?;
    // The files that configure Codex, the strongest first. One that can't be
    // read may choose anything.
    let system = requirements_file.parent()?;
    let configurations = [
        system.join("managed_config.toml"),
        root.join("config.toml"),
        system.join("config.toml"),
    ]
    .into_iter()
    .map(|path| codex_file(&path))
    .collect::<Option<Vec<_>>>()?;
    let managed = configurations.first()?;
    if configurations.iter().any(|configuration| {
        ["profile", "default_permissions", "permissions"]
            .iter()
            .any(|key| configuration.contains_key(*key))
    }) {
        return None;
    }
    // The administrator's choice also limits what a launch may ask for.
    if [
        ("approval_policy", explicit_approval),
        ("sandbox_mode", explicit_sandbox),
    ]
    .into_iter()
    .any(|(key, explicit)| {
        explicit.is_some()
            && managed
                .get(key)
                .is_some_and(|required| required.as_str() != explicit)
    }) {
        return None;
    }
    let user_home = environment("HOME").map(PathBuf::from);
    let user_config = std::fs::canonicalize(root.join("config.toml")).ok();
    for directory in recipe.working_directory.ancestors() {
        if user_home.as_deref() == Some(directory) {
            break;
        }
        let path = directory.join(".codex/config.toml");
        // The account's own config can also be an ancestor of cwd. It
        // remains a user layer rather than a second project layer.
        if user_config.is_some() && std::fs::canonicalize(&path).ok() == user_config {
            continue;
        }
        if let Ok(contents) = std::fs::read_to_string(path) {
            let project = contents.parse::<toml::Table>().ok()?;
            if [
                "approval_policy",
                "sandbox_mode",
                "default_permissions",
                "permissions",
            ]
            .iter()
            .any(|key| project.contains_key(*key))
            {
                // Trust decides whether Codex loads this layer. Wait
                // for its authoritative thread policy rather than guess.
                return None;
            }
        }
    }
    let requirements = codex_file(requirements_file)?;
    if requirements.contains_key("allowed_permission_profiles") {
        // Managed profiles select their own sandbox even when legacy limits
        // are also present. The provider reports the effective policy.
        return None;
    }
    let sandbox_modes = codex_allowlist(&requirements, "allowed_sandbox_modes");
    if sandbox_modes.is_some_and(|allowed| !allows(allowed, "read-only")) {
        return None;
    }
    let configured = |key: &str| {
        configurations
            .iter()
            .find_map(|configuration| configuration.get(key))
    };
    let approval =
        explicit_approval.or_else(|| configured("approval_policy").and_then(toml::Value::as_str));
    let sandbox =
        explicit_sandbox.or_else(|| configured("sandbox_mode").and_then(toml::Value::as_str));
    // What the start itself sends, or Codex goes by, where nothing chooses.
    let starts_in = if approval.is_none() || sandbox.is_none() {
        let mut recipe = recipe.clone();
        recipe.unset_environment.remove("CODEX_HOME");
        recipe
            .environment
            .insert("CODEX_HOME".into(), root.to_str()?.to_owned());
        codex_starts_in(&recipe, system)
    } else {
        Default::default()
    };
    let approval = codex_configured_policy(
        explicit_approval,
        approval.or_else(|| starts_in.get("approvalPolicy").copied()),
        codex_allowlist(&requirements, "allowed_approval_policies"),
        |allowed| allowed.first().and_then(toml::Value::as_str),
    );
    let sandbox = codex_configured_policy(
        explicit_sandbox,
        sandbox.or_else(|| starts_in.get("sandbox").copied()),
        sandbox_modes,
        |_| Some("read-only"),
    );
    codex_mode(approval, sandbox)
}

fn codex_configured_policy<'a>(
    explicit: Option<&'a str>,
    configured: Option<&'a str>,
    allowed: Option<&'a [toml::Value]>,
    fallback: impl FnOnce(&'a [toml::Value]) -> Option<&'a str>,
) -> Option<&'a str> {
    let mode = explicit.or(configured);
    let Some(allowed) = allowed else {
        return mode;
    };
    match mode {
        Some(mode) if allows(allowed, mode) => Some(mode),
        // Policy chooses a fallback for provider configuration. An explicit
        // flag still belongs to the user and can be refused by the provider.
        Some(_) if explicit.is_none() => fallback(allowed),
        // A single permitted value is certain even where nothing says what
        // the provider would start in.
        None if allowed.len() == 1 => allowed[0].as_str(),
        _ => None,
    }
}

fn allows(allowed: &[toml::Value], mode: &str) -> bool {
    allowed.iter().any(|value| value.as_str() == Some(mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The account's settings stand for a policy that forbids what they
    /// disable, whatever this computer's managed policy says.
    #[test]
    fn a_forbidden_mode_gives_way_to_a_stricter_one_never_the_configured_default() {
        let fixture = tempfile::tempdir().unwrap();
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: fixture.path().into(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                fixture.path().display().to_string(),
            )]
            .into(),
            unset_environment: Default::default(),
        };
        let starts_in = |settings: &str, chosen: &str| {
            fs::write(fixture.path().join("settings.json"), settings).unwrap();
            chosen_or_stricter(&recipe, Provider::Claude, chosen)
        };
        let no_bypass = r#"{"permissions":{"defaultMode":"plan","disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#;
        assert_eq!(
            starts_in(no_bypass, "bypassPermissions").as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(starts_in(no_bypass, "manual").as_deref(), Some("manual"));
        let no_auto =
            r#"{"permissions":{"defaultMode":"bypassPermissions"},"disableAutoMode":"disable"}"#;
        assert_eq!(starts_in(no_auto, "auto").as_deref(), Some("acceptEdits"));
    }

    #[test]
    fn codex_previews_the_default_pair_required_by_policy() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("account");
        let project = fixture.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        fs::write(
            home.join("config.toml"),
            "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'",
        )
        .unwrap();
        let requirements = fixture.path().join("requirements.toml");
        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'untrusted']\nallowed_sandbox_modes = ['read-only', 'workspace-write']",
        )
        .unwrap();
        let mut recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: project,
            environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );
        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'untrusted']\n\
             allowed_sandbox_modes = ['read-only', 'workspace-write']\n\
             [allowed_permission_profiles]\n\
             ':read-only' = true\n\
             ':workspace' = true",
        )
        .unwrap();
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);

        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'untrusted']\nallowed_sandbox_modes = ['read-only', 'workspace-write']",
        )
        .unwrap();
        recipe.arguments = vec!["--sandbox".into(), "danger-full-access".into()];
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);

        recipe.arguments.clear();
        fs::write(home.join("config.toml"), "approval_policy = 'on-request'").unwrap();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );
        fs::write(home.join("config.toml"), "sandbox_mode = 'read-only'").unwrap();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );

        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request']\nallowed_sandbox_modes = ['read-only']",
        )
        .unwrap();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );

        fs::write(&requirements, "allowed_sandbox_modes = ['workspace-write']").unwrap();
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);
    }

    /// A launch or configuration that pairs a policy and sandbox no named
    /// mode does previews as that pair, which the thread then reports.
    #[test]
    fn codex_previews_a_pair_that_names_no_mode() {
        let fixture = tempfile::tempdir().unwrap();
        let requirements = fixture.path().join("requirements.toml");
        fs::write(
            fixture.path().join("config.toml"),
            "approval_policy = 'untrusted'\nsandbox_mode = 'workspace-write'",
        )
        .unwrap();
        let mut recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: vec![
                "-a".into(),
                "never".into(),
                "--sandbox=workspace-write".into(),
            ],
            working_directory: fixture.path().into(),
            environment: [("CODEX_HOME".into(), fixture.path().display().to_string())].into(),
            unset_environment: Default::default(),
        };
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("never/workspace-write")
        );
        recipe.arguments.clear();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("untrusted/workspace-write")
        );
        recipe.arguments = vec![
            "-a".into(),
            "sometimes".into(),
            "-s".into(),
            "read-only".into(),
        ];
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);
    }

    /// A draft that nothing chooses a mode for says what its start sends, and
    /// what Codex goes by in a project the person answered it about.
    #[test]
    fn codex_previews_what_an_unset_chat_starts_in() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(fixture.path()).unwrap();
        let (home, project, system) = (root.join("home"), root.join("project"), root.join("etc"));
        for directory in [&home, &project, &system] {
            fs::create_dir(directory).unwrap();
        }
        let config = home.join("config.toml");
        let requirements = system.join("requirements.toml");
        let recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: project.clone(),
            environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let shown = |recipe: &LaunchRecipe| codex_draft_permission_mode(recipe, &requirements);
        assert_eq!(shown(&recipe).as_deref(), Some("readOnly"));

        for (settings, expected) in [
            ("approval_policy = 'never'", "never/read-only"),
            ("sandbox_mode = 'workspace-write'", "workspaceWrite"),
        ] {
            fs::write(&config, settings).unwrap();
            assert_eq!(shown(&recipe).as_deref(), Some(expected), "{settings}");
        }
        for (level, expected) in [
            ("trusted", Some("workspaceWrite")),
            ("untrusted", Some("untrusted/workspace-write")),
            ("unheard-of", None),
        ] {
            fs::write(
                &config,
                format!("[projects.{project:?}]\ntrust_level = '{level}'\n"),
            )
            .unwrap();
            assert_eq!(shown(&recipe).as_deref(), expected, "{level}");
        }
        // What a launch names stands beside it.
        let mut half = recipe.clone();
        half.arguments = vec!["--sandbox".into(), "read-only".into()];
        fs::write(
            &config,
            format!("[projects.{project:?}]\ntrust_level = 'trusted'\n"),
        )
        .unwrap();
        assert_eq!(shown(&half).as_deref(), Some("readOnly"));

        // An unreadable file may say anything.
        fs::write(&config, "sandbox_mode = ").unwrap();
        assert_eq!(shown(&recipe), None);
    }

    /// What the administrator chose is said, over the person's own choice
    /// where Codex has it that way round.
    #[test]
    fn codex_previews_what_the_computer_is_set_to() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("home");
        let system = fixture.path().join("etc");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&system).unwrap();
        let requirements = system.join("requirements.toml");
        let mut recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: fixture.path().into(),
            environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let shown = |recipe: &LaunchRecipe| codex_draft_permission_mode(recipe, &requirements);
        fs::write(
            system.join("config.toml"),
            "sandbox_mode = 'danger-full-access'",
        )
        .unwrap();
        assert_eq!(
            shown(&recipe).as_deref(),
            Some("on-request/danger-full-access")
        );
        fs::write(home.join("config.toml"), "sandbox_mode = 'read-only'").unwrap();
        assert_eq!(shown(&recipe).as_deref(), Some("readOnly"));
        fs::write(
            system.join("managed_config.toml"),
            "sandbox_mode = 'workspace-write'",
        )
        .unwrap();
        assert_eq!(shown(&recipe).as_deref(), Some("workspaceWrite"));
        recipe.arguments = vec!["--sandbox=read-only".into()];
        assert_eq!(shown(&recipe), None);
        recipe.arguments.clear();
        fs::write(system.join("managed_config.toml"), "sandbox_mode = ").unwrap();
        assert_eq!(shown(&recipe), None);
        fs::remove_file(system.join("managed_config.toml")).unwrap();
        fs::write(&requirements, "allowed_sandbox_modes = ").unwrap();
        assert_eq!(shown(&recipe), None);
    }
}
