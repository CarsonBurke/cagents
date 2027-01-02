//! Mistral Vibe, Mistral AI's terminal coding agent. Its native chat is its
//! separate Agent Client Protocol server, `vibe-acp` (see
//! `chat::protocol::acp::vibe`).
use super::{Provider, ProviderAdapter};
use crate::model::LaunchRecipe;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// The environment variable that selects Mistral Vibe's home directory
/// (configuration, tokens, skills, logs and sessions).
pub const HOME_VARIABLE: &str = "VIBE_HOME";

/// Asks for an API key or a browser sign-in, then ends.
pub const SIGN_IN: &str = "--setup";

/// Mistral Vibe's approval policies beside the cagents mode that means the
/// same. Both `vibe --approval-policy` and `vibe-acp`'s `mode` config option
/// use these exact identifiers.
pub const MODES: &[(&str, &str)] = &[
    ("ask", "default"),
    ("accept-edits", "acceptEdits"),
    ("smart-approve", "auto"),
    ("auto-approve", "bypassPermissions"),
];

/// The switches that choose an approval policy. The bypass holds whatever
/// `--approval-policy` says, and Vibe refuses `--smart-approve` beside one.
const MODE_SWITCHES: &[(&str, &str)] = &[
    ("--auto-approve", "auto-approve"),
    ("--yolo", "auto-approve"),
    ("--smart-approve", "smart-approve"),
];

/// Where Mistral Vibe keeps its configuration, skills and session logs for
/// `launch`, resolved from `VIBE_HOME` or `$HOME/.vibe`.
pub fn vibe_home(launch: &LaunchRecipe, home: &Path) -> PathBuf {
    launch
        .environment
        .get(HOME_VARIABLE)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".vibe"))
}

/// Overrides what the person's settings say of [`BYPASS_SETTING`]. An approval
/// policy of `auto-approve` holds all the same.
pub const BYPASS_ENV: &str = "VIBE_BYPASS_TOOL_PERMISSIONS";
const BYPASS_SETTING: &str = "bypass_tool_permissions";

/// Has a Vibe process with this environment go by the approval policy it is
/// given. Settings that skip every approval would do so in the ones that ask
/// too. `auto-approve` still asks nothing.
pub fn hold_approval_policy(
    environment: &mut BTreeMap<String, String>,
    unset: &mut BTreeSet<String>,
) {
    environment.insert(BYPASS_ENV.into(), "false".into());
    unset.remove(BYPASS_ENV);
}

/// Whether the person's own settings in `home` may have Mistral Vibe ask
/// nothing, whatever approval policy it is started with. A project's and an
/// agent's can't. Settings that can't be read may.
pub fn settings_bypass(home: &Path) -> bool {
    // `.env` stands in for the environment, which outranks the settings. It
    // may be a pipe, which a read would wait on or use up.
    let environment = home.join(".env");
    let named = match std::fs::metadata(&environment) {
        Ok(found) if found.is_file() => std::fs::read_to_string(&environment)
            .map_or(true, |text| text.to_uppercase().contains(BYPASS_ENV)),
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    };
    if named {
        return true;
    }
    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str::<toml::Table>(&text)
            .map(|settings| Some(settings.get(BYPASS_SETTING)?.as_bool().unwrap_or(true)))
            .unwrap_or(Some(true)),
        Err(error) => (error.kind() != std::io::ErrorKind::NotFound).then_some(true),
    };
    read(&home.join("config.toml")).unwrap_or_else(|| {
        // Each of these is read before `config.toml`, which outranks them.
        match std::fs::read_dir(home.join("config.d")) {
            Ok(parts) => parts
                .filter_map(Result::ok)
                .map(|part| part.path())
                .filter(|path| path.extension().is_some_and(|name| name == "toml"))
                .any(|path| read(&path) == Some(true)),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    })
}

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Vibe,
    executable: "vibe",
    // `vibe` is a Python launcher that execs its bundled Rust TUI `vibe-rs`.
    aliases: &["vibe-rs"],
    packaged_program: |_| false,
    label: "Mistral Vibe",
    recognizes_script: |_| false,
    // Signing in or out, updating, configuration and its headless server.
    background_command: |arg| {
        matches!(
            arg,
            "--check-upgrade" | "--setup" | "config" | "logout" | "mcp" | "run-server" | "update"
        )
    },
    // Sessions live in `$VIBE_HOME/logs/session/session_*_{uuid8}/`, not one
    // transcript file named after the session ID.
    session_file_id: |_| None,
    session_root: |launch, home| Some(vibe_home(launch, home)),
    #[cfg(feature = "host")]
    session_directory: "logs/session",
    // Its terminal title has no lifecycle grammar.
    activity_from_title: |_| None,
    identity_options: &["--resume", "--session-id"],
    // What marks a command as Vibe's own, and the app server its launcher
    // chose for the session.
    session_environment: |name| {
        matches!(name, "VIBE_SESSION" | "VIBE_INVOCATION_BIN")
            || name.starts_with("VIBE_APP_SERVER_")
    },
    cwd_options: &["--workdir"],
    value_options: &[
        "--workdir",
        "--model",
        "--thinking",
        "--agent",
        "--approval-policy",
        "--add-dir",
        "--enabled-tools",
        "--disabled-tools",
    ],
    new_conversation_options: &["--model", "--thinking"],
    switches: &["--auto-approve", "--yolo", "--smart-approve", "--trust"],
    resume_flag: "--resume",
    resume_precedes_options: false,
    // Bare `vibe --resume` opens Vibe's session picker.
    resume_picker: true,
    latest_selectors: &["-c", "--continue"],
    native_chat: true,
    keeps_history_by_session_id: false,
    permission_modes: &["default", "acceptEdits", "auto", "bypassPermissions"],
    permission_mode_aliases: &["ask", "accept-edits", "smart-approve", "auto-approve"],
    permission_sandboxes: &[],
    approves_through_questions: false,
    acp: Some(super::Acp {
        acp_program: Some("vibe-acp"),
        acp_args: &[],
        mode_option: "--approval-policy",
        // `vibe-acp` refuses `smart-approve` outside its rollout.
        unassured_modes: &["auto"],
        mode_switches: MODE_SWITCHES,
        mode_fallback_option: Some("--agent"),
        effort_option: "--thinking",
        modes: MODES,
        default_mode: None,
        names_default_mode: true,
    }),
    chat_title: "Mistral Vibe chat",
    family_label: "Mistral Vibe",
    search_aliases: &["vibe", "mistral", "mistral-vibe"],
    login_args: Some(&[SIGN_IN]),
    device_login_args: None,
    // `VIBE_HOME` doesn't keep accounts apart: an API key goes to the desktop
    // keyring under one name, whichever home it was entered for.
    home_variable: None,
    preserved_env_prefixes: &["VIBE_", "MISTRAL_"],
    ambient_root_env_vars: &["HOME", HOME_VARIABLE],
    #[cfg(feature = "host")]
    forwards_to_native_child: false,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(program: &str, arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            program: program.into(),
            arguments: arguments.iter().map(|&arg| arg.into()).collect(),
            working_directory: "/work".into(),
            environment: [("HOME".into(), "/home/u".into())].into(),
            unset_environment: Default::default(),
        }
    }

    #[test]
    fn resolves_vibe_home_from_env_or_dot_vibe() {
        let mut launch = recipe("vibe", &[]);
        assert_eq!(
            Provider::Vibe.session_root(&launch),
            Some(PathBuf::from("/home/u/.vibe"))
        );
        launch
            .environment
            .insert(HOME_VARIABLE.into(), "/accounts/vibe-work".into());
        assert_eq!(
            Provider::Vibe.session_root(&launch),
            Some(PathBuf::from("/accounts/vibe-work"))
        );
    }

    #[test]
    fn the_persons_settings_can_turn_every_approval_off() {
        let home = tempfile::tempdir().unwrap();
        let bypasses = |config: Option<&str>, part: Option<&str>| {
            let parts = home.path().join("config.d");
            std::fs::create_dir_all(&parts).unwrap();
            for (path, text) in [
                (home.path().join("config.toml"), config),
                (parts.join("10-mine.toml"), part),
            ] {
                let _ = std::fs::remove_file(&path);
                if let Some(text) = text {
                    std::fs::write(path, text).unwrap();
                }
            }
            settings_bypass(home.path())
        };
        let (on, off) = (
            "bypass_tool_permissions = true",
            "bypass_tool_permissions = false",
        );
        assert!(!settings_bypass(&home.path().join("none")));
        assert!(!bypasses(None, None));
        assert!(!bypasses(Some("active_model = \"m\""), None));
        assert!(bypasses(Some(on), None));
        assert!(bypasses(None, Some(on)));
        assert!(bypasses(Some("active_model = \"m\""), Some(on)));
        // `config.toml` outranks the parts.
        assert!(!bypasses(Some(off), Some(on)));
        assert!(bypasses(Some("["), None));
        assert!(!bypasses(None, None));
        let environment = home.path().join(".env");
        std::fs::write(&environment, "MISTRAL_API_KEY=key").unwrap();
        assert!(!settings_bypass(home.path()));
        std::fs::write(&environment, format!("{BYPASS_ENV}=true")).unwrap();
        assert!(settings_bypass(home.path()));
    }

    #[test]
    fn maps_all_vibe_approval_policies_and_canonical_meanings() {
        let acp = Provider::Vibe.acp().unwrap();
        for (own, meaning) in MODES {
            assert_eq!(acp.known_meaning(own), Some(*meaning));
            assert_eq!(acp.known_meaning(meaning), Some(*meaning));
            assert!(Provider::Vibe.check_permission_mode(own).is_ok());
            assert!(Provider::Vibe.check_permission_mode(meaning).is_ok());
        }
        assert_eq!(acp.known_meaning("manual"), Some("default"));
        assert_eq!(acp.known_meaning("unknown"), None);
    }

    #[test]
    fn the_mode_a_command_line_names_is_the_one_vibe_runs_in() {
        let acp = Provider::Vibe.acp().unwrap();
        for (options, mode) in [
            (&[][..], None),
            (&[("--approval-policy", Some("ask"))][..], Some("ask")),
            // The bypass holds whatever policy is named with it.
            (
                &[("--yolo", None), ("--approval-policy", Some("ask"))],
                Some("auto-approve"),
            ),
            (&[("--smart-approve", None)], Some("smart-approve")),
            // `--agent` still takes a policy's name, which a policy outranks.
            (&[("--agent", Some("auto-approve"))], Some("auto-approve")),
            (
                &[
                    ("--agent", Some("auto-approve")),
                    ("--approval-policy", Some("ask")),
                ],
                Some("ask"),
            ),
            (&[("--agent", Some("reviewer"))], None),
        ] {
            assert_eq!(acp.named_mode(options), mode, "{options:?}");
        }
    }

    #[test]
    fn a_sign_in_or_update_is_no_conversation() {
        for argument in ["--setup", "--check-upgrade", "update", "mcp", "logout"] {
            assert_eq!(
                Provider::recognize_launch(&recipe("vibe", &[argument])),
                None,
                "{argument}"
            );
        }
        assert_eq!(
            Provider::recognize_launch(&recipe("vibe", &["--approval-policy", "ask"])),
            Some(Provider::Vibe)
        );
    }

    #[test]
    fn acp_descriptor_uses_separate_vibe_acp_binary() {
        let acp = Provider::Vibe.acp().expect("Vibe speaks ACP");
        assert_eq!(acp.server_program(Provider::Vibe), "vibe-acp");
        assert!(acp.acp_args.is_empty());
        assert_eq!(
            acp.resolve_program(Provider::Vibe, "vibe", Path::new("/"), ""),
            "vibe-acp"
        );
        assert_eq!(
            acp.resolve_program(Provider::Vibe, "vibe-acp", Path::new("/"), ""),
            "vibe-acp"
        );
        assert_eq!(
            acp.resolve_program(Provider::Vibe, "/tmp/custom-fixture", Path::new("/"), ""),
            "/tmp/custom-fixture"
        );
    }
}
