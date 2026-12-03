//! Antigravity's ACP server, `agy acp`.
//!
//! A conversation's launch is the terminal command that runs it, `agy` with
//! its own options; this turns it into `agy acp` with the options that
//! command also takes, and the session settings `agy` would have started in.
//! Telemetry is disabled for the ACP server.
use super::{Profile, Settings, Startup};
use crate::agent::Provider;
use crate::agent::antigravity::{ACP_HOME_ALIAS, BYPASS_SWITCH, HOME_OPTION, selected_home};
use crate::chat::{self, Launch};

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
/// What `agy acp` takes as `agy` does, alone.
const CARRIED_SWITCHES: &[&str] = &[BYPASS_SWITCH, "--sandbox"];

fn launch(launch: &Launch) -> Result<Startup, String> {
    let mut settings = Settings::default();
    let mut arguments = vec!["acp".to_owned(), "--disable-telemetry".to_owned()];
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
            _ if CARRIED_SWITCHES.contains(&name) && inline.is_none() => {
                arguments.push(name.to_owned());
            }
            _ => {
                return Err(format!(
                    "Antigravity's native chat cannot carry the option {name:?} from `agy`; run it in a terminal instead."
                ));
            }
        }
    }
    // A launch that names neither a mode nor the bypass switch runs as `agy`
    // would, by the person's own settings, which this daemon reads on the
    // machine that runs the agent. The ACP server shows `default` whatever
    // they say, and its documentation gives no way to skip prompts but the
    // switch, so the switch is how a setting that asks nothing is followed.
    if !arguments.iter().any(|argument| argument == BYPASS_SWITCH)
        && crate::chat::antigravity_configured_bypass(&launch.recipe)
    {
        arguments.push(BYPASS_SWITCH.to_owned());
    }
    Ok(Startup {
        program: launch.recipe.program.clone(),
        arguments,
        settings,
    })
}

/// Whether the command that serves a conversation has Antigravity approve
/// every tool request itself.
pub fn bypasses(startup_arguments: &[String]) -> bool {
    startup_arguments
        .iter()
        .any(|argument| argument == BYPASS_SWITCH)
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
    fn a_conversation_that_names_no_permission_follows_the_settings_of_the_home_it_runs_in() {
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
            let startup = launch(&at(arguments)).unwrap();
            let count = startup
                .arguments
                .iter()
                .filter(|argument| *argument == BYPASS_SWITCH)
                .count();
            assert!(count <= 1, "{:?}", startup.arguments);
            (count == 1, startup.settings.mode)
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
            !launch(&launch_of(&[], None))
                .unwrap()
                .arguments
                .contains(&BYPASS_SWITCH.to_owned())
        );
        std::fs::write(&path, r#"{"toolPermission":"strict"}"#).unwrap();
        assert_eq!(switches(&[]), (false, None));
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
