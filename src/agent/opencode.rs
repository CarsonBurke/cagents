//! OpenCode, the open-source terminal coding agent. Its native chat is its
//! Agent Client Protocol server, `opencode acp` (see
//! `chat::protocol::acp::opencode`).
use super::{Provider, ProviderAdapter};
use crate::model::LaunchRecipe;
use std::path::{Path, PathBuf};

/// Environment variable that disables OpenCode's background auto-updater.
pub const DISABLE_AUTOUPDATE_ENV: &str = "OPENCODE_DISABLE_AUTOUPDATE";

/// OpenCode's primary ACP modes beside the cagents mode that means the same.
/// `build` is OpenCode's default interactive agent mode; `plan` explores and
/// plans without the editing tools, though it can still run commands. Custom
/// primary agents keep their own names.
pub const MODES: &[(&str, &str)] = &[("build", "default"), ("plan", "plan")];

/// Where OpenCode keeps its data (SQLite database and legacy storage):
/// `$XDG_DATA_HOME/opencode`, falling back to `$HOME/.local/share/opencode`.
pub fn data_root(launch: &LaunchRecipe, home: &Path) -> PathBuf {
    launch
        .environment
        .get("XDG_DATA_HOME")
        .map(PathBuf::from)
        // The XDG Base Directory Specification ignores relative paths.
        .filter(|data| data.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"))
        .join("opencode")
}

/// The database an OpenCode started by `launch` keeps its conversations in.
/// Before 1.2 it kept them in files of its own, which it moved there since.
pub fn database(launch: &LaunchRecipe) -> Option<PathBuf> {
    let root = Provider::OpenCode.session_root(launch)?;
    let named = launch.environment.get("OPENCODE_DB");
    let named = named.filter(|name| !name.is_empty());
    Some(root.join(named.map_or("opencode.db", String::as_str)))
}

/// Where OpenCode keeps its configuration and skills:
/// `$XDG_CONFIG_HOME/opencode`, falling back to `$HOME/.config/opencode`.
pub fn config_root(launch: &LaunchRecipe, home: &Path) -> PathBuf {
    launch
        .environment
        .get("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|config| config.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("opencode")
}

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::OpenCode,
    executable: "opencode",
    aliases: &[],
    packaged_program: |_| false,
    label: "OpenCode",
    recognizes_script: |_| false,
    // Servers, one-shot runs, listings, exports, and account/plugin management.
    background_command: |arg| {
        matches!(
            arg,
            "acp"
                | "agent"
                | "attach"
                | "auth"
                | "completion"
                | "db"
                | "debug"
                | "export"
                | "github"
                | "help"
                | "import"
                | "mcp"
                | "models"
                | "plug"
                | "plugin"
                | "pr"
                | "providers"
                | "run"
                | "serve"
                | "session"
                | "stats"
                | "uninstall"
                | "upgrade"
                | "web"
        )
    },
    // Sessions live in SQLite (`opencode.db`) or legacy JSON storage, not one
    // transcript file named after a session UUID.
    session_file_id: |_| None,
    session_root: |launch, home| Some(data_root(launch, home)),
    #[cfg(feature = "host")]
    session_directory: "storage",
    activity_from_title: |_| None,
    identity_options: &["-s", "--session"],
    session_environment: |name| {
        matches!(name, "OPENCODE_SESSION_ID" | "OPENCODE_PARENT_SESSION_ID")
    },
    cwd_options: &[],
    value_options: &[
        "-m",
        "--model",
        "--variant",
        "--agent",
        "--prompt",
        "--log-level",
        "--port",
        "--hostname",
        "--mdns-domain",
        "--cors",
        "--replay-limit",
    ],
    new_conversation_options: &[],
    switches: &[
        "--print-logs",
        "--pure",
        "--mdns",
        "--fork",
        "--auto",
        "--mini",
        "--no-replay",
    ],
    resume_flag: "-s",
    resume_precedes_options: false,
    resume_picker: false,
    latest_selectors: &["-c", "--continue"],
    native_chat: true,
    keeps_history_by_session_id: false,
    permission_modes: &["default", "plan"],
    permission_mode_aliases: &["build"],
    permission_sandboxes: &[],
    approves_through_questions: false,
    acp: Some(super::Acp {
        acp_program: None,
        acp_args: &["acp"],
        mode_option: "--agent",
        unassured_modes: &[],
        mode_switches: &[],
        mode_fallback_option: None,
        effort_option: "--variant",
        modes: MODES,
        default_mode: Some("build"),
        names_default_mode: true,
    }),
    chat_title: "OpenCode chat",
    family_label: "OpenCode",
    search_aliases: &["opencode", "sst", "anomaly"],
    login_args: Some(&["auth", "login"]),
    device_login_args: None,
    home_variable: None,
    preserved_env_prefixes: &["OPENCODE_"],
    ambient_root_env_vars: &[
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ],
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
    fn resolves_xdg_data_and_config_roots() {
        let mut launch = recipe("opencode", &[]);
        assert_eq!(
            Provider::OpenCode.session_root(&launch),
            Some(PathBuf::from("/home/u/.local/share/opencode"))
        );
        assert_eq!(
            config_root(&launch, Path::new("/home/u")),
            PathBuf::from("/home/u/.config/opencode")
        );
        launch
            .environment
            .insert("XDG_DATA_HOME".into(), "/tmp/xdg-data".into());
        launch
            .environment
            .insert("XDG_CONFIG_HOME".into(), "/tmp/xdg-config".into());
        assert_eq!(
            Provider::OpenCode.session_root(&launch),
            Some(PathBuf::from("/tmp/xdg-data/opencode"))
        );
        assert_eq!(
            config_root(&launch, Path::new("/home/u")),
            PathBuf::from("/tmp/xdg-config/opencode")
        );
    }

    #[test]
    fn maps_opencode_modes_and_aliases() {
        let acp = Provider::OpenCode.acp().unwrap();
        for (own, meaning) in MODES {
            assert_eq!(acp.known_meaning(own), Some(*meaning));
            assert_eq!(acp.known_meaning(meaning), Some(*meaning));
            assert!(Provider::OpenCode.check_permission_mode(own).is_ok());
            assert!(Provider::OpenCode.check_permission_mode(meaning).is_ok());
        }
        assert_eq!(acp.known_meaning("manual"), Some("default"));
        assert_eq!(acp.known_meaning("unknown"), None);
    }

    #[test]
    fn acp_descriptor_uses_opencode_acp_subcommand() {
        let acp = Provider::OpenCode.acp().expect("OpenCode speaks ACP");
        assert_eq!(acp.server_program(Provider::OpenCode), "opencode");
        assert_eq!(acp.acp_args, &["acp"]);
        assert_eq!(
            acp.resolve_program(Provider::OpenCode, "opencode", Path::new("/"), ""),
            "opencode"
        );
    }
}
