//! What the policy an administrator or the person set on this machine
//! forbids a provider's new conversation to start in. Read wherever a
//! conversation is started from: the desktop's draft, and the phone's start,
//! which the CLI's mobile bridge serves.
use crate::agent::Provider;
use crate::model::LaunchRecipe;
use serde_json::Value;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(super) const CODEX_REQUIREMENTS: &str = "/etc/codex/requirements.toml";

pub(super) fn claude_managed_directory() -> &'static Path {
    if cfg!(target_os = "macos") {
        Path::new("/Library/Application Support/ClaudeCode")
    } else {
        Path::new("/etc/claude-code")
    }
}

/// Where the policy for every account on this computer is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyFiles {
    /// The directory of Claude's managed settings.
    pub claude: PathBuf,
    /// Codex's requirements.
    pub codex: PathBuf,
}

impl PolicyFiles {
    /// Those the providers read.
    pub fn installed() -> Self {
        Self {
            claude: claude_managed_directory().into(),
            codex: CODEX_REQUIREMENTS.into(),
        }
    }
}

/// Whether the provider's on-disk policy forbids a mode in a new draft.
/// The provider still checks the actual launch, including organization policy
/// it can only obtain after signing in.
pub fn forbids_mode(recipe: &LaunchRecipe, provider: Provider, mode: &str) -> bool {
    forbids_mode_under(&PolicyFiles::installed(), recipe, provider, mode)
}

/// [`forbids_mode`] by the policy in `files`.
pub fn forbids_mode_under(
    files: &PolicyFiles,
    recipe: &LaunchRecipe,
    provider: Provider,
    mode: &str,
) -> bool {
    match provider {
        Provider::Claude if matches!(mode, "auto" | "bypassPermissions") => {
            ClaudeManagedPermissions::read(&files.claude).forbids(recipe, mode)
        }
        Provider::Codex => codex_forbids_mode(&files.codex, mode),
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
        let mut managed = Self::default();
        for settings in claude_managed_settings(directory) {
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

/// The policy an administrator set for Claude in `directory`: its main file,
/// then its drop-ins in the order each overrides the ones before.
pub(super) fn claude_managed_settings(directory: &Path) -> Vec<Value> {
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
    std::iter::once(directory.join("managed-settings.json"))
        .chain(drop_ins)
        .filter_map(|path| claude_policy_file(&path))
        .collect()
}

pub(super) fn claude_policy_file(path: &Path) -> Option<Value> {
    read_policy(path).and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

/// The mode Claude's policy in `managed` starts `recipe` in: its managed
/// default, else `fallback`'s, and manual when the policy forbids that one.
pub fn claude_configured_mode(
    managed: &Path,
    recipe: &LaunchRecipe,
    fallback: impl FnOnce() -> Option<String>,
) -> Option<String> {
    ClaudeManagedPermissions::read(managed).configured(recipe, fallback)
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

pub(super) fn codex_requirements(path: &Path) -> Option<toml::Table> {
    let bytes = read_policy(path)?;
    str::from_utf8(&bytes).ok()?.parse::<toml::Table>().ok()
}

pub(super) fn codex_allowlist<'a>(
    requirements: &'a toml::Table,
    key: &str,
) -> Option<&'a [toml::Value]> {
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
}
