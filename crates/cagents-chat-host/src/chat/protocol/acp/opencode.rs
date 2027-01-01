//! OpenCode's ACP server, `opencode acp` (checked against OpenCode 1.17.13).
//!
//! An OpenCode conversation's launch is the terminal command it runs as, or
//! would resume with: `opencode [OPTIONS]`. Native chat runs `opencode acp`
//! with the server flags it accepts (`--print-logs`, `--log-level`, `--pure`)
//! and applies the launch's model, reasoning effort, and agent/mode as ACP
//! session settings.
use super::{Profile, Settings, Startup, auth_required};
use crate::agent::Provider;
use crate::agent::opencode::approval_meaning;
use crate::chat::Launch;

pub static PROFILE: Profile = Profile {
    provider: Provider::OpenCode,
    label: "OpenCode",
    acp_program: None,
    acp_args: &["acp"],
    launch,
    max_image_bytes: crate::chat::ACP_MAX_IMAGE_BYTES,
    modes: crate::agent::OPENCODE_MODES,
    offers_model: |_| true,
    sign_in_required: auth_required,
    sign_in_advice: None,
    rereads_sign_in: false,
    steers: false,
    cancel_stops_background: false,
    backgrounds_commands: false,
    subagents: false,
    picks_names: false,
    thoughts_narrate: false,
    commands: &["init", "review", "compact"],
    skill_reach: crate::chat::SkillReach::Leading,
    tracks_timers: false,
    prefer_loaded_model: true,
    logs: None,
};

/// `opencode acp` options that apply to the server process itself.
const SERVER_VALUES: [&str; 1] = ["--log-level"];
const SERVER_SWITCHES: [&str; 2] = ["--print-logs", "--pure"];

fn launch(launch: &Launch) -> Result<Startup, String> {
    let mut arguments: Vec<String> = PROFILE
        .acp_args
        .iter()
        .map(|&argument| argument.to_owned())
        .collect();
    let mut settings = Settings::default();
    let mut given = launch.recipe.arguments.iter();
    while let Some(argument) = given.next() {
        let (name, inline) = match argument.split_once('=') {
            Some((name, value)) if name.starts_with('-') => (name, Some(value)),
            _ => (argument.as_str(), None),
        };
        let mut value = || -> Result<String, String> {
            match inline {
                Some(value) => Ok(value.to_owned()),
                None => given
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("OpenCode's {name} option is missing its value.")),
            }
        };
        match name {
            "-m" | "--model" => settings.model = Some(value()?),
            "--variant" => settings.reasoning = Some(value()?),
            "--agent" => settings.mode = Some(mode(&value()?)),
            _ if Provider::OpenCode.is_identity_option(name) => {
                let named = value()?;
                if launch.session_id.as_deref() != Some(named.as_str()) {
                    return Err(format!(
                        "OpenCode's native chat cannot resume conversation {named}: it is not the conversation this chat holds."
                    ));
                }
            }
            "-c" | "--continue" => {
                return Err(
                    "OpenCode's native chat resumes a conversation by its ID, not as the most recent one."
                        .into(),
                );
            }
            _ if SERVER_VALUES.contains(&name) => {
                let value = value()?;
                arguments.extend([name.to_owned(), value]);
            }
            _ if SERVER_SWITCHES.contains(&name) && inline.is_none() => {
                arguments.push(name.to_owned());
            }
            _ if name.starts_with('-') => {
                return Err(format!(
                    "A native OpenCode chat can't use the launch option {name}. Run OpenCode in a terminal to use it."
                ));
            }
            _ => {
                return Err(
                    "A native OpenCode chat can't start from a positional argument on OpenCode's \
                     command line. Start the chat, then send the prompt."
                        .into(),
                );
            }
        }
    }
    Ok(Startup {
        bypass: false,
        program: PROFILE.resolve_program(&launch.recipe),
        arguments,
        settings,
    })
}

/// Maps cagents canonical names (`default`/`manual` -> `build`, `plan` -> `plan`)
/// and passes custom OpenCode primary agent names through unchanged.
fn mode(agent: &str) -> String {
    match approval_meaning(agent) {
        Some(meaning) => PROFILE.own_mode(meaning).to_owned(),
        None => agent.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LaunchRecipe;

    fn launch_of(program: &str, arguments: &[&str], session: Option<&str>) -> Launch {
        Launch {
            provider: Provider::OpenCode,
            recipe: LaunchRecipe {
                program: program.into(),
                arguments: arguments
                    .iter()
                    .map(|argument| (*argument).into())
                    .collect(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: session.map(str::to_owned),
            draft_model: None,
        }
    }

    #[test]
    fn every_permission_mode_cagents_accepts_is_one_of_its_sessions() {
        let mut meanings: Vec<_> = PROFILE.modes.iter().map(|(_, meaning)| *meaning).collect();
        let mut accepted = Provider::OpenCode.permission_modes().to_vec();
        meanings.sort_unstable();
        accepted.sort_unstable();
        assert_eq!(meanings, accepted);
        for name in Provider::OpenCode.permission_modes() {
            assert_eq!(mode(name), PROFILE.own_mode(name));
        }
        let terminal = Provider::OpenCode.acp().unwrap();
        for alias in Provider::OpenCode.permission_mode_aliases() {
            assert_eq!(
                mode(alias),
                PROFILE.own_mode(terminal.mode_meaning(alias)),
                "{alias}"
            );
        }
    }

    #[test]
    fn translates_model_mode_variant_and_server_flags() {
        let startup = launch(&launch_of(
            "opencode",
            &[
                "-m",
                "openai/gpt-5",
                "--variant",
                "high",
                "--agent",
                "plan",
                "--pure",
            ],
            None,
        ))
        .unwrap();
        assert_eq!(startup.program, "opencode");
        assert_eq!(startup.arguments, ["acp", "--pure"]);
        assert_eq!(startup.settings.model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(startup.settings.reasoning.as_deref(), Some("high"));
        assert_eq!(startup.settings.mode.as_deref(), Some("plan"));
    }

    #[test]
    fn preserves_custom_primary_agents_and_validates_resume_session() {
        let id = "ses_0195f1a2b3c4";
        let startup = launch(&launch_of(
            "opencode",
            &["--agent", "architect", "-s", id],
            Some(id),
        ))
        .unwrap();
        assert_eq!(startup.settings.mode.as_deref(), Some("architect"));
        assert!(launch(&launch_of("opencode", &["-s", id], None)).is_err());
        assert!(launch(&launch_of("opencode", &["-c"], Some(id))).is_err());
    }
}
