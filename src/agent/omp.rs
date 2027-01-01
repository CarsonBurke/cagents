use super::{ActivityState, Provider, ProviderAdapter};
use crate::model::LaunchRecipe;
use std::path::{Path, PathBuf};

#[cfg(feature = "host")]
mod settings;
#[cfg(feature = "host")]
pub use settings::{SettingsScope, configured_approval_mode, read_approval_mode};

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Omp,
    executable: "omp",
    aliases: &[],
    packaged_program: |_| false,
    label: "Oh My Pi",
    recognizes_script: |path| {
        matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("omp" | "omp.js")
        )
    },
    background_command: |arg| super::shared_background_command(arg) || arg.starts_with("__omp_"),
    session_file_id: |stem| Some(stem.rsplit_once('_')?.1),
    session_root,
    #[cfg(feature = "host")]
    session_directory: "sessions",
    activity_from_title,
    identity_options: &["--resume", "-r"],
    // What Omp exports to the commands a session runs: its tool bridge,
    // evaluation and artifact scope, and the session and agent identity.
    session_environment: |name| {
        [
            "PI_TOOL_BRIDGE_",
            "PI_EVAL_",
            "PI_SESSION_",
            "PI_AGENT_",
            "OMP_SESSION_",
            "OMP_AGENT_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
            || name == "PI_ARTIFACTS_DIR"
    },
    cwd_options: &["--cwd"],
    value_options: &[
        "--profile",
        "--session-dir",
        "--model",
        "--provider",
        "--thinking",
        "--config",
        "--add-dir",
        "--approval-mode",
        "--smol",
        "--slow",
        "--plan",
        "--models",
        "--service-tier",
        "--tools",
        "--skills",
        "--extension",
        "-e",
        "--hook",
        "--plugin-dir",
        "--append-system-prompt",
        "--system-prompt",
    ],
    new_conversation_options: &[],
    switches: &[
        "--no-lsp",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-rules",
        "--auto-approve",
        "--yolo",
        "--no-pty",
        "--no-title",
        "--hide-thinking",
        "--advisor",
    ],
    resume_flag: "--resume",
    resume_precedes_options: false,
    resume_picker: true,
    latest_selectors: &["--continue", "-c"],
    native_chat: true,
    keeps_history_by_session_id: false,
    permission_modes: &["always-ask", "write", "yolo"],
    permission_mode_aliases: &[],
    permission_sandboxes: &[],
    // Its tool approvals arrive as extension confirmations, the same
    // requests its other questions use.
    approves_through_questions: true,
    acp: None,
    chat_title: "OMP chat",
    family_label: "Other models",
    search_aliases: &["other models", "omp"],
    login_args: None,
    device_login_args: None,
    home_variable: None,
    preserved_env_prefixes: &[],
    ambient_root_env_vars: &[
        "HOME",
        "PI_CONFIG_DIR",
        "PI_CODING_AGENT_DIR",
        "OMP_PROFILE",
        "PI_PROFILE",
        "XDG_DATA_HOME",
    ],
    #[cfg(feature = "host")]
    forwards_to_native_child: false,
};

fn session_root(launch: &LaunchRecipe, home: &Path) -> Option<PathBuf> {
    data_root(launch, home)
}

/// Where Omp keeps its data - its sessions and its agent database - for
/// `launch`.
pub(super) fn data_root(launch: &LaunchRecipe, home: &Path) -> Option<PathBuf> {
    storage_root(launch, home, "XDG_DATA_HOME")
}

pub(super) fn config_root(launch: &LaunchRecipe, home: &Path) -> Option<PathBuf> {
    storage_root(launch, home, "XDG_CONFIG_HOME")
}

#[cfg(all(feature = "host", any(target_os = "linux", test)))]
pub(super) fn state_root(launch: &LaunchRecipe, home: &Path) -> Option<PathBuf> {
    storage_root(launch, home, "XDG_STATE_HOME")
}

/// Values of an Oh My Pi launch flag, in invocation order. A standalone
/// double dash ends flag parsing in both interactive and native modes.
fn launch_values<'a>(launch: &'a LaunchRecipe, option: &'a str) -> impl Iterator<Item = &'a str> {
    launch
        .arguments
        .iter()
        .take_while(|argument| argument.as_str() != "--")
        .enumerate()
        .filter_map(move |(index, argument)| {
            if argument == option {
                launch.arguments.get(index + 1).map(String::as_str)
            } else {
                argument.strip_prefix(option)?.strip_prefix('=')
            }
        })
}

pub(crate) fn explicit_session_directory(launch: &LaunchRecipe) -> Option<PathBuf> {
    launch_values(launch, "--session-dir")
        .last()
        .map(|directory| launch.working_directory.join(directory))
}

/// The file Omp appends conversation `id` to. Its folder is named after the
/// directory the conversation works in, by rules that changed between releases,
/// so every folder is looked through. `/move` takes one out of a folder that the
/// launch names.
#[cfg(feature = "host")]
pub(super) fn session_file(launch: &LaunchRecipe, id: &str) -> Option<PathBuf> {
    let paths = |directory: &Path| {
        let entries = std::fs::read_dir(directory).into_iter().flatten();
        entries.flatten().map(|entry| entry.path())
    };
    let sessions = Provider::Omp.session_root(launch)?.join("sessions");
    let named = explicit_session_directory(launch);
    let mut folders = named.into_iter().chain(paths(&sessions));
    folders.find_map(|folder| {
        paths(&folder).find(|file| Provider::Omp.session_file_id(file).as_deref() == Some(id))
    })
}

fn storage_profile(launch: &LaunchRecipe) -> Option<&str> {
    launch
        .arguments
        .iter()
        .enumerate()
        .find_map(|(index, arg)| {
            arg.strip_prefix("--profile=").or_else(|| {
                (arg == "--profile")
                    .then(|| launch.arguments.get(index + 1).map(String::as_str))
                    .flatten()
            })
        })
        .or_else(|| {
            launch
                .environment
                .get("OMP_PROFILE")
                .or_else(|| launch.environment.get("PI_PROFILE"))
                .map(String::as_str)
        })
        .map(str::trim)
        .filter(|profile| !profile.is_empty() && *profile != "default")
}

/// Identify the launch settings that select Oh My Pi storage. A caller
/// viewing a Device must keep these inputs without checking local paths.
pub fn prompt_namespace(launch: &LaunchRecipe) -> Option<[u8; 32]> {
    let explicit = |name: &str| {
        launch
            .environment
            .get(name)
            .filter(|_| !launch.unset_environment.contains(name))
    };
    let home = explicit("HOME").filter(|home| !home.is_empty())?;
    let profile = storage_profile(launch);
    if profile
        .is_some_and(|profile| profile == "." || profile == ".." || profile.contains(['/', '\\']))
    {
        return None;
    }
    let settings = [
        Some(home.as_str()),
        profile,
        explicit("OMP_PROFILE").map(String::as_str),
        explicit("PI_PROFILE").map(String::as_str),
        explicit("PI_CONFIG_DIR").map(String::as_str),
        explicit("PI_CODING_AGENT_DIR").map(String::as_str),
        explicit("XDG_DATA_HOME").map(String::as_str),
        explicit("XDG_CONFIG_HOME").map(String::as_str),
        explicit("XDG_STATE_HOME").map(String::as_str),
    ];
    let session_directory = explicit_session_directory(launch);
    let config: Vec<_> = launch_values(launch, "--config").collect();
    let profile_flags: Vec<_> = launch_values(launch, "--profile").collect();
    let cwd = launch_values(launch, "--cwd").last();
    let encoded =
        serde_json::to_vec(&(settings, session_directory, config, profile_flags, cwd)).ok()?;
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"cagents Oh My Pi recovered prompt storage v1\0");
    hasher.update(encoded);
    Some(hasher.finalize().into())
}

fn storage_root(launch: &LaunchRecipe, home: &Path, category: &str) -> Option<PathBuf> {
    let profile = storage_profile(launch);
    let config = home.join(
        launch
            .environment
            .get("PI_CONFIG_DIR")
            .map(String::as_str)
            .unwrap_or(".omp"),
    );
    let default = if let Some(profile) = profile {
        if profile == "." || profile == ".." || profile.contains(['/', '\\']) {
            return None;
        }
        config.join("profiles").join(profile).join("agent")
    } else {
        config.join("agent")
    };
    let root = if profile.is_none() {
        launch
            .environment
            .get("PI_CODING_AGENT_DIR")
            .filter(|value| !value.is_empty())
            .map(|value| launch.working_directory.join(value))
            .unwrap_or_else(|| default.clone())
    } else {
        default.clone()
    };
    if root == default
        && let Some(xdg) = launch
            .environment
            .get(category)
            .filter(|value| !value.is_empty())
    {
        let mut path = launch.working_directory.join(xdg).join("omp");
        if let Some(profile) = profile {
            path = path.join("profiles").join(profile);
        }
        if path.is_dir() {
            return Some(path);
        }
    }
    Some(root)
}

fn activity_from_title(title: &str) -> Option<ActivityState> {
    // title-generator.ts buildTerminalTitleWithState: exact Linux lifecycle
    // separator, optionally followed by a space and label. Disabled/custom
    // titles have no recognized separator. Never search the session label.
    let mut suffix = title.strip_prefix("π ")?.chars();
    let state = match suffix.next()? {
        '>' => ActivityState::Idle,
        '!' => ActivityState::Waiting,
        '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏' | '○' | '◔' | '◑' | '◕' | '●'
        | '⠁' | '⠂' | '⠄' | '⠠' | '⠐' | '⠈' | '-' | '\\' | '|' | '/' => {
            ActivityState::Working
        }
        _ => return None,
    };
    match suffix.next() {
        None | Some(' ') => Some(state),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_uses_the_observed_xdg_profile_and_respects_explicit_agent_override() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let data = home.join("data/omp");
        let state = home.join("state/omp");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let mut recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "omp".into(),
            arguments: Vec::new(),
            working_directory: home.into(),
            environment: std::collections::BTreeMap::from([
                ("HOME".into(), home.to_string_lossy().into_owned()),
                (
                    "XDG_DATA_HOME".into(),
                    home.join("data").to_string_lossy().into_owned(),
                ),
                (
                    "XDG_STATE_HOME".into(),
                    home.join("state").to_string_lossy().into_owned(),
                ),
            ]),
        };
        assert_eq!(session_root(&recipe, home), Some(data.clone()));
        // Only the host resolves a state root; the UI lane compiles it out.
        #[cfg(feature = "host")]
        assert_eq!(state_root(&recipe, home), Some(state));
        recipe.arguments = vec!["--profile".into(), "work".into()];
        assert_eq!(
            session_root(&recipe, home),
            Some(home.join(".omp/profiles/work/agent"))
        );
        std::fs::create_dir_all(data.join("profiles/work")).unwrap();
        assert_eq!(
            session_root(&recipe, home),
            Some(data.join("profiles/work"))
        );
        recipe.arguments.clear();
        recipe
            .environment
            .insert("PI_CODING_AGENT_DIR".into(), "custom-agent".into());
        assert_eq!(session_root(&recipe, home), Some(home.join("custom-agent")));
    }

    #[test]
    fn prompt_namespaces_keep_explicit_session_stores_and_ordered_overlays_distinct() {
        let mut launch = LaunchRecipe {
            program: "omp".into(),
            arguments: vec!["--session-dir".into(), "owner".into()],
            working_directory: "/fixture".into(),
            environment: [("HOME".into(), "/fixture/home".into())].into(),
            unset_environment: Default::default(),
        };
        let original = prompt_namespace(&launch).unwrap();
        launch.arguments = vec!["--session-dir=/fixture/owner".into()];
        assert_eq!(prompt_namespace(&launch).unwrap(), original);
        launch.arguments.push("--session-dir=other".into());
        assert_ne!(prompt_namespace(&launch).unwrap(), original);
        launch.arguments = vec![
            "--session-dir=owner".into(),
            "--".into(),
            "--session-dir=other".into(),
        ];
        assert_eq!(prompt_namespace(&launch).unwrap(), original);

        launch.arguments = vec![
            "--session-dir=owner".into(),
            "--config".into(),
            "one.yml".into(),
            "--config=two.yml".into(),
        ];
        let overlay = prompt_namespace(&launch).unwrap();
        assert_ne!(overlay, original);
        launch.arguments = vec![
            "--session-dir=owner".into(),
            "--config=two.yml".into(),
            "--config".into(),
            "one.yml".into(),
        ];
        assert_ne!(prompt_namespace(&launch).unwrap(), overlay);
    }

    #[test]
    fn lifecycle_separator_owns_state_not_label_content() {
        assert_eq!(
            Provider::Omp.activity_from_title("π > ⠋ processing !"),
            Some(ActivityState::Idle)
        );
        assert_eq!(
            Provider::Omp.activity_from_title("π !"),
            Some(ActivityState::Waiting)
        );
        for frame in "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏○◔◑◕●⠁⠂⠄⠠⠐⠈-\\|/".chars()
        {
            assert_eq!(
                Provider::Omp.activity_from_title(&format!("π {frame} waiting >")),
                Some(ActivityState::Working)
            );
        }
        for title in [
            "π",
            "π: ⠋ task",
            "custom π ⠋ task",
            "π >task",
            "π ◕task",
            "π  ⠋ task",
            "working",
        ] {
            assert_eq!(Provider::Omp.activity_from_title(title), None);
        }
    }
}
