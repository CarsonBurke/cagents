//! OpenCode's ACP server, `opencode acp` (checked against OpenCode 1.17.13).
//!
//! An OpenCode conversation's launch is the terminal command it runs as, or
//! would resume with: `opencode [OPTIONS]`. Native chat runs `opencode acp`
//! with the server flags it accepts (`--print-logs`, `--log-level`, `--pure`)
//! and applies the launch's model, reasoning effort, and agent/mode as ACP
//! session settings.
use super::{
    Profile, Startup, auth_required,
    session_launch::{self, Options},
};
use crate::agent::Provider;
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
    appends_output: false,
    subagents: false,
    picks_names: false,
    thoughts_narrate: false,
    commands: &["init", "review", "compact"],
    skill_reach: crate::chat::SkillReach::Leading,
    tracks_timers: false,
    prefer_loaded_model: true,
    logs: None,
};

const OPTIONS: Options = Options {
    server_values: &["--log-level"],
    server_switches: &["--print-logs", "--pure"],
    terminal_values: &[],
    terminal_switches: &[],
    // `--agent` names the person's own primary agents too.
    custom_modes: true,
};

fn launch(launch: &Launch) -> Result<Startup, String> {
    session_launch::read(&PROFILE, &OPTIONS, launch)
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
        let terminal = Provider::OpenCode.acp().unwrap();
        for name in Provider::OpenCode
            .permission_modes()
            .iter()
            .chain(Provider::OpenCode.permission_mode_aliases())
        {
            let startup = launch(&launch_of("opencode", &["--agent", name], None)).unwrap();
            assert_eq!(
                startup.settings.mode.as_deref(),
                Some(PROFILE.own_mode(terminal.mode_meaning(name))),
                "{name}"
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
