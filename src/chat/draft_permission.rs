//! The permission mode a draft conversation's launch starts in, as its
//! provider would choose it, read before the provider runs.
//!
//! A launch's own arguments are read wherever it is shown; the provider's
//! configuration is read on the machine that runs the agent, which for a
//! device window is the device's daemon.
use crate::agent::Provider;
use crate::model::LaunchRecipe;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Whether the provider's on-disk policy forbids a mode in a new draft.
/// The provider still checks the actual launch, including organization policy
/// it can only obtain after signing in.
pub fn forbids_mode(recipe: &LaunchRecipe, provider: Provider, mode: &str) -> bool {
    match provider {
        Provider::Claude => {
            let managed = if cfg!(target_os = "macos") {
                Path::new("/Library/Application Support/ClaudeCode")
            } else {
                Path::new("/etc/claude-code")
            };
            claude_forbids_mode(recipe, managed, mode)
        }
        Provider::Codex => codex_forbids_mode(Path::new("/etc/codex/requirements.toml"), mode),
        Provider::Antigravity | Provider::Muse | Provider::Omp => false,
    }
}

fn claude_forbids_mode(recipe: &LaunchRecipe, managed: &Path, mode: &str) -> bool {
    let setting = match mode {
        "auto" => "disableAutoMode",
        "bypassPermissions" => "disableBypassPermissionsMode",
        _ => return false,
    };
    let disables = |path: &Path, managed: bool| {
        let Some(settings) = read_policy(path)
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            return false;
        };
        let disabled = |value: &serde_json::Value| value.as_str() == Some("disable");
        settings
            .get("permissions")
            .and_then(|permissions| permissions.get(setting))
            .is_some_and(disabled)
            || (mode == "auto"
                && settings
                    .get(setting)
                    .is_some_and(|value| managed || disabled(value)))
    };
    if disables(&managed.join("managed-settings.json"), true)
        || std::fs::read_dir(managed.join("managed-settings.d")).is_ok_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                let path = entry.path();
                !entry.file_name().as_encoded_bytes().starts_with(b".")
                    && path
                        .extension()
                        .is_some_and(|extension| extension == "json")
                    && disables(&path, true)
            })
        })
    {
        return true;
    }
    let Some((user_home, root)) = super::claude_launch_homes(recipe) else {
        return false;
    };
    disables(&root.join("settings.json"), false)
        || super::claude_project_setting(
            recipe,
            user_home.as_deref(),
            &root,
            &["settings.local.json", "settings.json"],
            |path| disables(path, false),
        )
}

fn codex_forbids_mode(requirements: &Path, mode: &str) -> bool {
    let (approval, sandbox) = match mode {
        "yolo" => ("never", "danger-full-access"),
        "workspaceWrite" => ("on-request", "workspace-write"),
        "readOnly" => ("on-request", "read-only"),
        _ => return false,
    };
    let Some(requirements) = read_policy(requirements)
        .and_then(|bytes| str::from_utf8(&bytes).ok()?.parse::<toml::Table>().ok())
    else {
        return false;
    };
    let excludes = |key, requested| {
        requirements
            .get(key)
            .and_then(toml::Value::as_array)
            .is_some_and(|allowed| {
                !allowed.is_empty()
                    && allowed.iter().all(toml::Value::is_str)
                    && !allowed
                        .iter()
                        .any(|value| value.as_str() == Some(requested))
            })
    };
    excludes("allowed_approval_policies", approval) || excludes("allowed_sandbox_modes", sandbox)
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
        Provider::Codex => {
            codex_draft_permission_mode(recipe).filter(|mode| !forbids_mode(recipe, provider, mode))
        }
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
fn codex_draft_permission_mode(recipe: &LaunchRecipe) -> Option<String> {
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
    let approval =
        explicit_approval.or_else(|| config.get("approval_policy").and_then(toml::Value::as_str));
    let sandbox =
        explicit_sandbox.or_else(|| config.get("sandbox_mode").and_then(toml::Value::as_str));
    codex_mode(approval, sandbox).map(str::to_owned)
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
        assert!(claude_forbids_mode(&recipe, &managed, "bypassPermissions"));
        assert!(!claude_forbids_mode(&recipe, &managed, "auto"));
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), other.display().to_string());
        assert!(!claude_forbids_mode(&recipe, &managed, "bypassPermissions"));

        fs::create_dir(project.join(".claude")).unwrap();
        fs::write(
            project.join(".claude/settings.local.json"),
            r#"{"permissions":{"disableAutoMode":"disable"}}"#,
        )
        .unwrap();
        assert!(claude_forbids_mode(&recipe, &managed, "auto"));
        fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
        assert!(!claude_forbids_mode(&recipe, &managed, "auto"));

        let drop_ins = managed.join("managed-settings.d");
        fs::create_dir(&drop_ins).unwrap();
        fs::write(
            drop_ins.join("policy.json"),
            r#"{"disableAutoMode":"disable"}"#,
        )
        .unwrap();
        assert!(claude_forbids_mode(&recipe, &managed, "auto"));
        assert!(!claude_forbids_mode(&recipe, &managed, "acceptEdits"));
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
}
