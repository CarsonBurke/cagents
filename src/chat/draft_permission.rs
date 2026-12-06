//! The permission mode a draft conversation's launch starts in, as its
//! provider would choose it, read before the provider runs.
//!
//! A launch's own arguments are read wherever it is shown; the provider's
//! configuration is read on the machine that runs the agent, which for a
//! device window is the device's daemon.
use crate::agent::Provider;
use crate::model::LaunchRecipe;
use std::path::PathBuf;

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
        Provider::Codex => codex_draft_permission_mode(recipe),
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
