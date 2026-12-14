//! Antigravity's ACP server, `agy acp`.
//!
//! A conversation's launch is the terminal command that runs it, `agy` with
//! its own options; this turns it into `agy acp` with the options that
//! command also takes, and the session settings `agy` would have started in.
//! Telemetry is disabled for the ACP server.
use super::{Profile, Settings, Startup, antigravity_records::Records};
use crate::agent::Provider;
use crate::agent::antigravity::{
    ACP_HOME_ALIAS, BYPASS_SWITCH, HOME_OPTION, TERMINAL_STRICT_SETTINGS, ToolPermission,
    read_settings, selected_home, terminal_settings_options,
};
use crate::chat::{self, Launch};
use std::{
    fs::OpenOptions,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub static PROFILE: Profile = Profile {
    label: "Antigravity",
    launch,
    max_image_bytes: chat::ACP_MAX_IMAGE_BYTES,
    modes: crate::agent::ANTIGRAVITY_MODES,
    offers_model: |_| true,
    sign_in_required: super::auth_required,
    sign_in_advice: Some(crate::agent::antigravity::chat_sign_in_advice),
    rereads_sign_in: true,
    // As recorded from 1.5.17: a prompt sent mid-turn answers the running
    // one with `end_turn` and goes on with its work, and `session/cancel`
    // fails the background commands the turn started, which run on after
    // the model stops waiting for them.
    steers: true,
    cancel_stops_background: true,
    backgrounds_commands: true,
    subagents: true,
    // Gemini through Antigravity sends no raw reasoning, only short
    // first-person summaries of its progress between tool calls.
    thoughts_narrate: true,
};

/// What `agy acp` takes as `agy` does, with a value.
const CARRIED_VALUES: &[&str] = &["--add-dir", "--agent", "--log-file"];
fn launch(launch: &Launch) -> Result<Startup, String> {
    let mut settings = Settings::default();
    let mut arguments = vec!["acp".to_owned(), "--disable-telemetry".to_owned()];
    let mut bypass = false;
    if let Some(home) = selected_home(&launch.recipe.arguments)? {
        arguments.extend([
            HOME_OPTION.into(),
            home.to_str().expect("home came from argv").into(),
        ]);
    }
    let mut given = launch.recipe.arguments.iter();
    while let Some(argument) = given.next() {
        let (name, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(name, value)| {
                (name, Some(value))
            });
        let mut value = || -> Result<String, String> {
            match inline {
                Some(value) => Ok(value.to_owned()),
                None => given
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("Missing value for {name}")),
            }
        };
        match name {
            "--model" => settings.model = Some(value()?),
            "--effort" => settings.reasoning = Some(value()?),
            "--mode" => settings.mode = Some(value()?),
            "--settings" => {
                if !crate::agent::antigravity::is_terminal_permission_override(&value()?) {
                    return Err(
                        "Antigravity's native chat cannot carry the option \"--settings\" from `agy`; run it in a terminal instead."
                            .into(),
                    );
                }
                // ACP expresses the exact terminal handoff's Ask policy as
                // a session mode. An explicit mode still wins.
                settings.mode.get_or_insert_with(|| "default".into());
            }
            // The conversation is loaded by the launch's session ID, which
            // the command must name, under any of its documented names, so
            // none can open a different one.
            _ if Provider::Antigravity.is_identity_option(name) => {
                let named = value()?;
                if launch.session_id.as_deref() != Some(named.as_str()) {
                    return Err(format!(
                        "Antigravity's native chat cannot resume conversation {named}: it is not the conversation this chat holds."
                    ));
                }
            }
            "--continue" | "-c" => {
                return Err(
                    "Antigravity's native chat resumes a conversation by its ID, not as the most recent one."
                        .into(),
                );
            }
            HOME_OPTION | ACP_HOME_ALIAS => {
                value()?;
            }
            _ if CARRIED_VALUES.contains(&name) => {
                let value = value()?;
                arguments.extend([name.to_owned(), value]);
            }
            BYPASS_SWITCH if inline.is_none() => bypass = true,
            "--sandbox" if inline.is_none() => {
                arguments.push(name.to_owned());
            }
            _ => {
                return Err(format!(
                    "Antigravity's native chat cannot carry the option {name:?} from `agy`; run it in a terminal instead."
                ));
            }
        }
    }
    Ok(Startup {
        program: launch.recipe.program.clone(),
        arguments,
        settings,
        bypass,
    })
}

/// Resolve a missing permission selection for a real start, outside the host
/// state lock. Validation and environment comparison use `launch` alone.
/// With `follows_choice`, a saved conversation's launch also gives way to a
/// mode the person chose for it after it started, such as asking again after
/// Always proceed. A live terminal's observed launch does not.
pub(super) fn startup_following_choice(
    launch: &Launch,
    records: Option<&Records>,
    restore_confirmed: bool,
    follows_choice: bool,
) -> Result<Startup, String> {
    let mut startup = (PROFILE.launch)(launch)?;
    let named_mode = startup.settings.mode.is_some() || startup.bypass;
    if named_mode && !restore_confirmed {
        if follows_choice
            && let Some((mode, true)) = launch
                .session_id
                .as_deref()
                .and_then(|id| records?.permission_choice(id))
        {
            startup.bypass = mode == chat::ANTIGRAVITY_BYPASS;
            startup.settings.mode = (!startup.bypass).then(|| PROFILE.own_mode(&mode).into());
        }
        return Ok(startup);
    }
    // Account settings are a default for a new conversation only. A saved
    // conversation follows its own last confirmed choice, or asks if none is
    // available, even on a device that approves everything for new chats.
    // A mode the person chose for this conversation after it started, such
    // as switching an open chat to Always proceed, outranks the ceiling of
    // the card's original launch; a mode only observed from the provider
    // stays within it.
    let (mode, chosen) = match launch.session_id.as_deref() {
        Some(id) => records
            .and_then(|records| records.permission_choice(id))
            .map_or(("default".to_owned(), false), |(mode, chosen)| {
                (mode, chosen)
            }),
        None if !named_mode => {
            if !chat::antigravity_configured_bypass(&launch.recipe) {
                startup.settings.mode = Some(PROFILE.own_mode("default").into());
                return Ok(startup);
            }
            (chat::ANTIGRAVITY_BYPASS.to_owned(), false)
        }
        None => return Ok(startup),
    };
    if !named_mode || chosen || within_original_mode(&mode, &startup) {
        startup.bypass = mode == chat::ANTIGRAVITY_BYPASS;
        startup.settings.mode = (!startup.bypass).then(|| PROFILE.own_mode(&mode).into());
    }
    Ok(startup)
}

fn within_original_mode(mode: &str, startup: &Startup) -> bool {
    use crate::agent_execution::permission::Ceiling;
    let original = if startup.bypass {
        chat::ANTIGRAVITY_BYPASS
    } else {
        PROFILE.mode_meaning(startup.settings.mode.as_deref().unwrap_or("default"))
    };
    let tier = |mode| Ceiling::confirmed(Provider::Antigravity, Some(mode)).tier();
    tier(mode) <= tier(original)
}

pub(super) type SettingsDocument = serde_json::Map<String, serde_json::Value>;

/// The policy actually prepared for this actor, before the provider answers.
/// A private settings snapshot keeps the original tool rules and sandbox as
/// well as the mode. None means the bypass launch used live account settings.
#[derive(Clone)]
pub struct StartupPermissionPolicy {
    pub(super) mode: String,
    pub(super) pinned: Option<Arc<SettingsDocument>>,
}

impl StartupPermissionPolicy {
    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn preserves_tool_rules(&self) -> bool {
        self.pinned.is_some()
    }
}

pub(super) struct PermissionSettings {
    _directory: tempfile::TempDir,
    pub delegation_restriction: Option<&'static str>,
    pub(super) document: Arc<SettingsDocument>,
}

/// How Antigravity's command line and settings restrict what the agent does
/// without asking beyond its mode, which its children must not escape. Strict
/// review counts only where the settings decide approvals, as they don't once
/// its bypass switch approves everything.
fn restriction(
    arguments: &[String],
    settings: &SettingsDocument,
    reviewed: bool,
) -> Option<&'static str> {
    if reviewed && ToolPermission::from_settings(settings) == Some(ToolPermission::Strict) {
        Some("with strict review")
    } else if crate::agent::antigravity::names_sandbox(arguments)
        || settings
            .get("enableTerminalSandbox")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        Some("inside a sandbox")
    } else if let Some(rules) = settings.get("permissions")
        && ["ask", "deny"].into_iter().any(|kind| {
            rules
                .get(kind)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|rules| !rules.is_empty())
        })
    {
        Some("with additional permission restrictions")
    } else {
        None
    }
}

/// What restricts a conversation started with the bypass switch, which keeps
/// the account's own settings rather than a pinned copy: its sandbox and
/// permission rules still apply, so a child must not escape them. Settings
/// that can't be read count as restricting it.
pub(super) fn bypass_restriction(launch: &Launch, arguments: &[String]) -> Option<&'static str> {
    let settings = match Provider::Antigravity
        .session_root(&launch.recipe)
        .filter(|path| path.is_absolute())
    {
        Some(root) => match read_settings(&root.join("settings.json")) {
            Ok(settings) => settings.unwrap_or_default(),
            Err(_) => return Some("with account settings cagents couldn't read"),
        },
        None => SettingsDocument::default(),
    };
    restriction(arguments, &settings, false)
}

/// ACP's Default mode can still follow a looser `toolPermission` from the
/// account. Give the process a private settings document with the permission
/// policy pinned for its whole lifetime. `--cli_dir_name` changes settings
/// and logs only. The provider still reads credentials, conversation data
/// and MCP configuration from the selected account.
pub(super) fn pin_permission_settings(
    launch: &Launch,
    arguments: &mut Vec<String>,
    previous: Option<&SettingsDocument>,
) -> Result<PermissionSettings, String> {
    let root = Provider::Antigravity
        .session_root(&launch.recipe)
        .filter(|path| path.is_absolute())
        .ok_or(
            "Antigravity needs an absolute account directory to keep the chosen permission mode.",
        )?;
    let settings = match previous {
        Some(previous) => previous.clone(),
        None => {
            let mut settings = read_settings(&root.join("settings.json"))
                .map_err(|error| {
                    format!("Antigravity's account settings could not be read safely: {error}. The conversation was not started.")
                })?
                .unwrap_or_default();
            let carries_strict = terminal_settings_options(&launch.recipe.arguments)
                .last()
                .is_some_and(|(_, value)| value == Some(TERMINAL_STRICT_SETTINGS));
            let permission = if carries_strict
                || ToolPermission::from_settings(&settings) == Some(ToolPermission::Strict)
            {
                "strict"
            } else {
                "request-review"
            };
            settings.insert("toolPermission".into(), permission.into());
            settings.insert("agentMode".into(), "".into());
            settings
        }
    };
    let delegation_restriction = restriction(arguments, &settings, true);

    let create_overlay = || -> std::io::Result<_> {
        let mut builder = tempfile::Builder::new();
        builder
            .prefix("cagents-agy-settings-")
            .permissions(std::fs::Permissions::from_mode(0o700));
        let directory = if cfg!(test) || crate::test_binary::is_test_binary() {
            builder.tempdir()?
        } else {
            builder.tempdir_in(crate::instance::runtime_directory()?)?
        };
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.path().join("settings.json"))?;
        serde_json::to_writer(file, &settings)?;
        let path = settings_directory_argument(&root, &directory.path().canonicalize()?);
        let name = path
            .into_os_string()
            .into_string()
            .map_err(|_| std::io::Error::other("the private settings path is not text"))?;
        Ok((directory, name))
    };
    let (directory, name) = create_overlay().map_err(|error| {
        format!("Cannot preserve Antigravity's chosen permission mode: {error}. The conversation was not started.")
    })?;
    arguments.extend(["--cli_dir_name".into(), name]);
    Ok(PermissionSettings {
        _directory: directory,
        delegation_restriction,
        document: Arc::new(settings),
    })
}

fn settings_directory_argument(account_root: &Path, directory: &Path) -> PathBuf {
    // agy joins and cleans the two paths lexically before opening them. Use
    // the spelled account path, including any symlinks in the user's HOME.
    let depth = account_root
        .components()
        .fold(0_usize, |depth, component| match component {
            Component::Normal(_) => depth + 1,
            Component::ParentDir => depth.saturating_sub(1),
            _ => depth,
        });
    std::iter::repeat_n(Component::ParentDir.as_os_str(), depth)
        .chain(
            directory
                .components()
                .filter_map(|component| match component {
                    Component::Normal(name) => Some(name),
                    _ => None,
                }),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch_of(arguments: &[&str], session: Option<&str>) -> Launch {
        Launch {
            provider: crate::agent::Provider::Antigravity,
            recipe: crate::model::LaunchRecipe {
                program: "/usr/bin/agy".into(),
                arguments: arguments
                    .iter()
                    .map(|argument| (*argument).into())
                    .collect(),
                working_directory: "/work".into(),
                // Tests never read the settings of whoever runs them.
                environment: [("HOME".into(), "/nonexistent-home".into())].into(),
                unset_environment: Default::default(),
            },
            session_id: session.map(str::to_owned),
            draft_model: None,
        }
    }

    #[test]
    fn new_and_resumed_chats_pass_the_selected_home_to_acp() {
        let id = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        let expected = [
            "acp",
            "--disable-telemetry",
            "--gemini_dir",
            "/homes/work account",
        ];
        assert_eq!(
            launch(&launch_of(&["--gemini_dir", "/homes/work account"], None))
                .unwrap()
                .arguments,
            expected,
        );
        for selector in ["--conversation", "--resume", "-r"] {
            let launch = launch_of(
                &["--gemini-dir=/homes/work account", selector, id],
                Some(id),
            );
            let run = |launch: &Launch| super::launch(launch).unwrap().arguments;
            assert_eq!(run(&launch), expected);
            let from_terminal = Launch {
                recipe: launch.terminal_recipe().unwrap(),
                ..launch
            };
            assert_eq!(run(&from_terminal), expected);
        }
    }

    #[test]
    fn a_terminal_command_becomes_the_acp_server_with_telemetry_off() {
        let startup = launch(&launch_of(
            &[
                "--model",
                "gemini-3.8-flash",
                "--effort=low",
                "--mode",
                "accept-edits",
                "--add-dir",
                "/more",
                "--sandbox",
                "--conversation",
                "98608bab-5eb6-4cf5-8f9b-46019bf29df7",
            ],
            Some("98608bab-5eb6-4cf5-8f9b-46019bf29df7"),
        ))
        .unwrap();
        assert_eq!(startup.program, "/usr/bin/agy");
        assert_eq!(
            startup.arguments,
            [
                "acp",
                "--disable-telemetry",
                "--add-dir",
                "/more",
                "--sandbox"
            ]
        );
        assert_eq!(
            startup.settings,
            Settings {
                model: Some("gemini-3.8-flash".into()),
                reasoning: Some("low".into()),
                mode: Some("accept-edits".into()),
            }
        );
        assert!(
            !startup
                .arguments
                .iter()
                .any(|argument| argument.contains("user_agent")),
            "cagents never disguises itself"
        );
    }

    #[test]
    fn a_protected_terminal_returns_to_native_chat_with_its_explicit_mode() {
        let id = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        for mode in ["default", "accept-edits", "auto", "plan"] {
            let native = launch_of(&["--mode", mode], Some(id));
            let from_terminal = Launch {
                recipe: native.terminal_recipe_with_permission_mode(None).unwrap(),
                ..native
            };
            let startup = launch(&from_terminal).unwrap();
            assert_eq!(startup.settings.mode.as_deref(), Some(mode));
            assert_eq!(startup.arguments, ["acp", "--disable-telemetry"]);
        }
    }

    #[test]
    fn a_new_conversation_follows_the_settings_of_the_home_it_runs_in() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::agent::antigravity::settings_path(None, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        let at = |arguments: &[&str]| {
            let mut launch = launch_of(arguments, None);
            launch
                .recipe
                .environment
                .insert("HOME".into(), home.path().to_string_lossy().into_owned());
            launch
        };
        let switches = |arguments: &[&str]| {
            let startup = startup_following_choice(&at(arguments), None, false, false).unwrap();
            (startup.bypass, startup.settings.mode)
        };
        assert_eq!(switches(&[]), (true, None));
        assert_eq!(switches(&["--model", "m"]), (true, None));
        // The launch's own choice wins, and a switch is carried once.
        assert_eq!(
            switches(&["--mode", "default"]),
            (false, Some("default".into()))
        );
        assert_eq!(switches(&["--mode=plan"]), (false, Some("plan".into())));
        assert_eq!(switches(&[BYPASS_SWITCH]), (true, None));
        // The recipe's own home is the one read, not the daemon's.
        assert!(
            !startup_following_choice(&launch_of(&[], None), None, false, false)
                .unwrap()
                .bypass
        );
        std::fs::write(&path, r#"{"toolPermission":"strict"}"#).unwrap();
        assert_eq!(switches(&[]), (false, Some("default".into())));
    }

    #[test]
    fn a_narrower_chat_pins_its_settings_without_changing_the_account() {
        use serde_json::json;
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let account = home.path().join("other/account");
        let alias = home.path().join("linked-account");
        let root = account.join("antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        symlink(&account, &alias).unwrap();
        let launch = launch_of(
            &[HOME_OPTION, alias.to_str().unwrap(), "--mode", "default"],
            None,
        );
        let source = root.join("settings.json");
        for (ambient, expected) in [("always-proceed", "request-review"), ("strict", "strict")] {
            let original = json!({"toolPermission": ambient, "permissions":{"deny":["command(example)"]}, "agentMode":"auto", "modelProvider":"gemini"});
            std::fs::write(&source, original.to_string()).unwrap();
            let mut arguments = vec!["acp".into()];
            let PermissionSettings {
                _directory: keeper,
                delegation_restriction,
                ..
            } = pin_permission_settings(&launch, &mut arguments, None).unwrap();
            assert_eq!(
                delegation_restriction,
                Some(if ambient == "strict" {
                    "with strict review"
                } else {
                    "with additional permission restrictions"
                })
            );
            let local = keeper.path().join("settings.json");
            let mut pinned = original.clone();
            pinned["toolPermission"] = expected.into();
            pinned["agentMode"] = "".into();
            let read = |path: &Path| {
                serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap()
            };
            assert_eq!(read(&local), pinned);
            assert_eq!(read(&source), original);
            assert_eq!(
                std::fs::metadata(&local).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let logical_root = alias.join("antigravity-cli");
            assert_eq!(arguments[1], "--cli_dir_name");
            assert_eq!(
                Path::new(&arguments[2]),
                settings_directory_argument(&logical_root, &keeper.path().canonicalize().unwrap())
            );
            assert_ne!(
                arguments[2],
                settings_directory_argument(&root, &keeper.path().canonicalize().unwrap())
                    .to_str()
                    .unwrap()
            );
            drop(keeper);
            assert!(!local.exists());
        }
        std::fs::write(source, b"{").unwrap();
        let mut arguments = vec!["acp".into()];
        assert!(pin_permission_settings(&launch, &mut arguments, None).is_err());
        assert_eq!(arguments, ["acp"]);
        assert!(super::launch(&launch_of(&["--cli_dir_name", "other"], None)).is_err());
    }

    /// A conversation with permissions bypassed keeps the account's own
    /// settings, whose sandbox and rules still bind it, so a child it
    /// starts must not escape them; strict review no longer applies.
    #[test]
    fn a_bypassed_chat_is_still_restricted_by_its_account_settings() {
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let launch = launch_of(
            &[HOME_OPTION, home.path().to_str().unwrap(), BYPASS_SWITCH],
            None,
        );
        let arguments: Vec<String> = vec!["acp".into(), BYPASS_SWITCH.into()];
        let source = root.join("settings.json");
        assert_eq!(bypass_restriction(&launch, &arguments), None);
        for (settings, expected) in [
            (json!({"toolPermission": "strict"}), None),
            (
                json!({"enableTerminalSandbox": true}),
                Some("inside a sandbox"),
            ),
            (
                json!({"permissions": {"deny": ["command(rm)"]}}),
                Some("with additional permission restrictions"),
            ),
        ] {
            std::fs::write(&source, settings.to_string()).unwrap();
            assert_eq!(
                bypass_restriction(&launch, &arguments),
                expected,
                "{settings}"
            );
        }
        std::fs::write(&source, b"{").unwrap();
        assert_eq!(
            bypass_restriction(&launch, &arguments),
            Some("with account settings cagents couldn't read")
        );
        std::fs::remove_file(&source).unwrap();
        let sandboxed: Vec<String> = vec!["acp".into(), "--sandbox".into()];
        assert_eq!(
            bypass_restriction(&launch, &sandboxed),
            Some("inside a sandbox")
        );
    }

    #[test]
    fn login_recovery_keeps_the_pinned_rules_when_account_settings_change() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::agent::antigravity::settings_path(None, home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"toolPermission":"strict","permissions":{"deny":["command(example)"]}}"#,
        )
        .unwrap();
        let mut launch = launch_of(&["--mode", "plan"], None);
        launch
            .recipe
            .environment
            .insert("HOME".into(), home.path().to_str().unwrap().into());
        let original = pin_permission_settings(&launch, &mut Vec::new(), None).unwrap();
        std::fs::write(&path, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        let recovered =
            pin_permission_settings(&launch, &mut Vec::new(), Some(original.document.as_ref()))
                .unwrap();
        assert_eq!(recovered.document, original.document);
        assert_eq!(recovered.delegation_restriction, Some("with strict review"));
        assert_eq!(
            read_settings(&recovered._directory.path().join("settings.json"))
                .unwrap()
                .as_ref(),
            Some(original.document.as_ref())
        );
    }

    #[test]
    fn a_switch_spelling_used_as_a_log_file_is_not_a_permission_choice() {
        let setup = launch(&launch_of(&["--log-file", BYPASS_SWITCH], None)).unwrap();
        assert!(!setup.bypass);
        assert_eq!(
            setup.arguments,
            ["acp", "--disable-telemetry", "--log-file", BYPASS_SWITCH]
        );
    }

    #[test]
    fn every_conversation_keeps_its_sign_in_in_a_file_whatever_its_recipe_says() {
        let pinned = (
            crate::agent::antigravity::FILE_TOKEN_STORAGE.to_owned(),
            crate::agent::antigravity::FILE_TOKEN_STORAGE_ON.to_owned(),
        );
        // A new conversation's recipe names nothing; one saved by a daemon
        // that did not set it, or a reader's own setting, may say otherwise.
        let mut overridden = launch_of(&[], None);
        overridden
            .recipe
            .environment
            .insert(pinned.0.clone(), "0".into());
        let mut removed = launch_of(&[], None);
        removed.recipe.unset_environment.insert(pinned.0.clone());
        for launch in [launch_of(&[], None), overridden, removed] {
            for (spec, _) in [
                crate::chat::protocol::create(&launch).unwrap(),
                crate::chat::protocol::create_for_start(&launch).unwrap(),
            ] {
                assert_eq!(
                    spec.environment.get_key_value(&pinned.0),
                    Some((&pinned.0, &pinned.1))
                );
                assert!(!spec.unset_environment.contains(&pinned.0));
            }
        }
    }

    #[test]
    fn what_a_native_conversation_cannot_honour_is_refused() {
        for arguments in [
            &["--continue"][..],
            &["-c"],
            &["--print", "hi"],
            &["--settings", "{}"],
            &["--override_user_agent_name", "other"],
            &["--model"],
            &["a prompt"],
        ] {
            assert!(
                launch(&launch_of(arguments, None)).is_err(),
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn a_conversation_the_chat_does_not_hold_is_never_opened_in_its_place() {
        const ID: &str = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        for selector in ["--conversation", "--resume", "-r"] {
            for named in [
                vec![selector.to_owned(), ID.to_owned()],
                vec![format!("{selector}={ID}")],
            ] {
                let named = named.iter().map(String::as_str).collect::<Vec<_>>();
                for session in [None, Some("4b1f2c56-0d1e-4f4c-9a55-0f1e2d3c4b5a")] {
                    assert!(
                        launch(&launch_of(&named, session)).is_err(),
                        "{named:?} {session:?}"
                    );
                }
                let startup = launch(&launch_of(&named, Some(ID)))
                    .unwrap_or_else(|error| panic!("{named:?}: {error}"));
                assert_eq!(startup.arguments, ["acp", "--disable-telemetry"]);
            }
        }
    }
}
