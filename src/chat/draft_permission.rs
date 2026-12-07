//! The permission mode a draft conversation's launch starts in, as its
//! provider would choose it, read before the provider runs.
//!
//! A launch's own arguments are read wherever it is shown; the provider's
//! configuration is read on the machine that runs the agent, which for a
//! device window is the device's daemon.
use crate::agent::Provider;
use crate::model::LaunchRecipe;
use serde_json::Value;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const CODEX_REQUIREMENTS: &str = "/etc/codex/requirements.toml";

fn claude_managed_directory() -> &'static Path {
    if cfg!(target_os = "macos") {
        Path::new("/Library/Application Support/ClaudeCode")
    } else {
        Path::new("/etc/claude-code")
    }
}

/// Whether the provider's on-disk policy forbids a mode in a new draft.
/// The provider still checks the actual launch, including organization policy
/// it can only obtain after signing in.
pub fn forbids_mode(recipe: &LaunchRecipe, provider: Provider, mode: &str) -> bool {
    match provider {
        Provider::Claude if matches!(mode, "auto" | "bypassPermissions") => {
            ClaudeManagedPermissions::read(claude_managed_directory()).forbids(recipe, mode)
        }
        Provider::Codex => codex_forbids_mode(Path::new(CODEX_REQUIREMENTS), mode),
        Provider::Claude | Provider::Antigravity | Provider::Muse | Provider::Omp => false,
    }
}

#[derive(Default)]
struct ClaudeManagedPermissions {
    default_mode: Option<String>,
    disable_auto: bool,
    permissions_disable_auto: bool,
    disable_bypass: bool,
}

impl ClaudeManagedPermissions {
    fn read(directory: &Path) -> Self {
        let mut drop_ins = std::fs::read_dir(directory.join("managed-settings.d"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect::<Vec<_>>();
        drop_ins.sort_unstable();
        let mut managed = Self::default();
        for path in std::iter::once(directory.join("managed-settings.json")).chain(drop_ins) {
            let Some(settings) = claude_policy_file(&path) else {
                continue;
            };
            if let Some(lock) = settings.get("disableAutoMode") {
                managed.disable_auto = !lock.is_null();
            }
            let Some(permissions) = settings.get("permissions") else {
                continue;
            };
            if permissions.is_null() {
                managed.default_mode = None;
                managed.permissions_disable_auto = false;
                managed.disable_bypass = false;
                continue;
            }
            if let Some(mode) = permissions.get("defaultMode") {
                managed.default_mode = (!mode.is_null()).then(|| {
                    mode.as_str()
                        .filter(|mode| {
                            matches!(
                                *mode,
                                "manual"
                                    | "auto"
                                    | "acceptEdits"
                                    | "plan"
                                    | "dontAsk"
                                    | "bypassPermissions"
                            )
                        })
                        .unwrap_or("manual")
                        .to_owned()
                });
            }
            // Managed locks fail closed on invalid non-null values.
            if let Some(lock) = permissions.get("disableAutoMode") {
                managed.permissions_disable_auto = !lock.is_null();
            }
            if let Some(lock) = permissions.get("disableBypassPermissionsMode") {
                managed.disable_bypass = !lock.is_null();
            }
        }
        managed
    }

    fn forbids(&self, recipe: &LaunchRecipe, mode: &str) -> bool {
        let setting = match mode {
            "auto" if self.disable_auto || self.permissions_disable_auto => return true,
            "bypassPermissions" if self.disable_bypass => return true,
            "auto" => "disableAutoMode",
            "bypassPermissions" => "disableBypassPermissionsMode",
            _ => return false,
        };
        let disables = |path: &Path| {
            claude_policy_file(path).is_some_and(|settings| {
                settings
                    .get("permissions")
                    .and_then(|permissions| permissions.get(setting))
                    .and_then(Value::as_str)
                    == Some("disable")
                    || (mode == "auto"
                        && settings.get(setting).and_then(Value::as_str) == Some("disable"))
            })
        };
        let Some((user_home, root)) = super::claude_launch_homes(recipe) else {
            return false;
        };
        disables(&root.join("settings.json"))
            || super::claude_project_setting(
                recipe,
                user_home.as_deref(),
                &root,
                &["settings.local.json", "settings.json"],
                disables,
            )
    }

    fn configured(
        &self,
        recipe: &LaunchRecipe,
        fallback: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let mode = self.default_mode.clone().or_else(fallback)?;
        if self.forbids(recipe, &mode) {
            return Some("manual".into());
        }
        Some(mode)
    }
}

fn claude_policy_file(path: &Path) -> Option<Value> {
    read_policy(path).and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

pub(super) fn claude_configured_mode(
    recipe: &LaunchRecipe,
    fallback: impl FnOnce() -> Option<String>,
) -> Option<String> {
    ClaudeManagedPermissions::read(claude_managed_directory()).configured(recipe, fallback)
}

fn codex_forbids_mode(requirements: &Path, mode: &str) -> bool {
    let (approval, sandbox) = match mode {
        "yolo" => ("never", "danger-full-access"),
        "workspaceWrite" => ("on-request", "workspace-write"),
        "readOnly" => ("on-request", "read-only"),
        _ => return false,
    };
    let Some(requirements) = codex_requirements(requirements) else {
        return false;
    };
    let excludes = |key, requested| {
        codex_allowlist(&requirements, key).is_some_and(|allowed| {
            !allowed
                .iter()
                .any(|value| value.as_str() == Some(requested))
        })
    };
    excludes("allowed_approval_policies", approval) || excludes("allowed_sandbox_modes", sandbox)
}

fn codex_requirements(path: &Path) -> Option<toml::Table> {
    let bytes = read_policy(path)?;
    str::from_utf8(&bytes).ok()?.parse::<toml::Table>().ok()
}

fn codex_allowlist<'a>(requirements: &'a toml::Table, key: &str) -> Option<&'a [toml::Value]> {
    requirements
        .get(key)
        .and_then(toml::Value::as_array)
        .filter(|values| !values.is_empty() && values.iter().all(toml::Value::is_str))
        .map(Vec::as_slice)
}

fn read_policy(path: &Path) -> Option<Vec<u8>> {
    const MAX_POLICY_BYTES: u64 = 8 * 1024 * 1024;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = crate::fs_safety::read_bounded(&mut file, MAX_POLICY_BYTES).ok()?;
    (bytes.len() as u64 <= MAX_POLICY_BYTES).then_some(bytes)
}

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

/// Resolves an observed fallback that a Device window may pin into a launch.
/// A display default cannot stand in for a Claude checkout's own policy.
#[cfg(feature = "host")]
pub fn verified_draft_mode(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        PermissionPreview::ReadConfig if provider == Provider::Claude => {
            super::claude_configured_default_mode(recipe)
        }
        PermissionPreview::ReadConfig => configured(recipe, provider),
    }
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
            CodexRecipePolicy::Known(mode) => PermissionPreview::Known(mode.map(str::to_owned)),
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
    Known(Option<&'static str>),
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
        return CodexRecipePolicy::Known(Some("yolo"));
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

fn codex_mode(approval: Option<&str>, sandbox: Option<&str>) -> Option<&'static str> {
    match (approval, sandbox) {
        (Some("never"), Some("danger-full-access")) => Some("yolo"),
        (Some("on-request"), Some("workspace-write")) => Some("workspaceWrite"),
        (Some("on-request"), Some("read-only")) => Some("readOnly"),
        _ => None,
    }
}

/// Preview the launch policy without changing the CLI's configuration. Once
/// connected, the thread's own reported policy replaces this preview.
fn codex_draft_permission_mode(recipe: &LaunchRecipe, requirements_file: &Path) -> Option<String> {
    let (explicit_approval, explicit_sandbox) = match codex_recipe_policy(recipe) {
        CodexRecipePolicy::Known(mode) => return mode.map(str::to_owned),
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
    });
    let config = root
        .as_ref()
        .and_then(|root| std::fs::read_to_string(root.join("config.toml")).ok())
        .and_then(|contents| contents.parse::<toml::Table>().ok())
        .unwrap_or_default();

    if config.contains_key("profile")
        || config.contains_key("default_permissions")
        || config.contains_key("permissions")
    {
        return None;
    }
    let user_home = environment("HOME").map(PathBuf::from);
    let user_config = root.and_then(|root| std::fs::canonicalize(root.join("config.toml")).ok());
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
    let requirements = codex_requirements(requirements_file).unwrap_or_default();
    if requirements.contains_key("allowed_permission_profiles") {
        // Managed profiles select their own sandbox even when legacy limits
        // are also present. The provider reports the effective policy.
        return None;
    }
    let sandbox_modes = codex_allowlist(&requirements, "allowed_sandbox_modes");
    if sandbox_modes.is_some_and(|allowed| !allows(allowed, "read-only")) {
        return None;
    }
    let approval = codex_configured_policy(
        explicit_approval,
        config.get("approval_policy").and_then(toml::Value::as_str),
        codex_allowlist(&requirements, "allowed_approval_policies"),
        |allowed| allowed.first().and_then(toml::Value::as_str),
    );
    let sandbox = codex_configured_policy(
        explicit_sandbox,
        config.get("sandbox_mode").and_then(toml::Value::as_str),
        sandbox_modes,
        |_| Some("read-only"),
    );
    codex_mode(approval, sandbox).map(str::to_owned)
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
        // The provider default depends on project trust. A single permitted
        // value removes that uncertainty even when the config omits the field.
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

    #[test]
    fn claude_restrictions_follow_the_selected_home_and_managed_policy() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let account = fixture.path().join("account");
        let other = fixture.path().join("other");
        let managed = fixture.path().join("managed");
        for directory in [&project, &account, &other, &managed] {
            fs::create_dir(directory).unwrap();
        }
        let forbids = |recipe: &LaunchRecipe, mode: &str| {
            ClaudeManagedPermissions::read(&managed).forbids(recipe, mode)
        };
        let mut recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: project.clone(),
            environment: [("CLAUDE_CONFIG_DIR".into(), account.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        fs::write(
            account.join("settings.json"),
            r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
        )
        .unwrap();
        assert!(forbids(&recipe, "bypassPermissions"));
        assert!(!forbids(&recipe, "auto"));
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), other.display().to_string());
        assert!(!forbids(&recipe, "bypassPermissions"));

        fs::create_dir(project.join(".claude")).unwrap();
        fs::write(
            project.join(".claude/settings.local.json"),
            r#"{"permissions":{"disableAutoMode":"disable"}}"#,
        )
        .unwrap();
        assert!(forbids(&recipe, "auto"));
        fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
        assert!(!forbids(&recipe, "auto"));

        let drop_ins = managed.join("managed-settings.d");
        fs::create_dir(&drop_ins).unwrap();
        fs::write(
            drop_ins.join("policy.json"),
            r#"{"disableAutoMode":"disable"}"#,
        )
        .unwrap();
        assert!(forbids(&recipe, "auto"));
        assert!(!forbids(&recipe, "acceptEdits"));
    }

    #[test]
    fn claude_managed_defaults_and_locks_follow_drop_in_order() {
        let fixture = tempfile::tempdir().unwrap();
        let managed = fixture.path().join("managed");
        let drop_ins = managed.join("managed-settings.d");
        fs::create_dir_all(&drop_ins).unwrap();
        fs::write(
            managed.join("managed-settings.json"),
            r#"{"disableAutoMode":"disable","permissions":{"defaultMode":"acceptEdits","disableBypassPermissionsMode":true}}"#,
        )
        .unwrap();
        fs::write(
            drop_ins.join("20-local.json"),
            r#"{"disableAutoMode":null}"#,
        )
        .unwrap();
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: fixture.path().into(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                fixture.path().join("account").display().to_string(),
            )]
            .into(),
            unset_environment: Default::default(),
        };
        let policy = ClaudeManagedPermissions::read(&managed);
        assert!(!policy.forbids(&recipe, "auto"));
        assert!(policy.forbids(&recipe, "bypassPermissions"));
        assert_eq!(
            policy.configured(&recipe, || Some("bypassPermissions".into())),
            Some("acceptEdits".into())
        );

        fs::write(
            drop_ins.join("30-tighten.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        let policy = ClaudeManagedPermissions::read(&managed);
        assert_eq!(
            policy.configured(&recipe, || Some("acceptEdits".into())),
            Some("manual".into())
        );
    }

    #[test]
    fn codex_requirements_check_approval_and_sandbox_independently() {
        let fixture = tempfile::tempdir().unwrap();
        let requirements = fixture.path().join("requirements.toml");
        assert!(!codex_forbids_mode(&requirements, "yolo"));

        fs::write(&requirements, "allowed_approval_policies = ['on-request']").unwrap();
        assert!(codex_forbids_mode(&requirements, "yolo"));
        assert!(!codex_forbids_mode(&requirements, "workspaceWrite"));

        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'never']\nallowed_sandbox_modes = ['read-only']",
        )
        .unwrap();
        assert!(codex_forbids_mode(&requirements, "yolo"));
        assert!(codex_forbids_mode(&requirements, "workspaceWrite"));
        assert!(!codex_forbids_mode(&requirements, "readOnly"));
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
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);
        fs::write(home.join("config.toml"), "sandbox_mode = 'read-only'").unwrap();
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);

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
}
