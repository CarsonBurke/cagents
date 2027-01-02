//! Mistral Vibe's ACP server, `vibe-acp` (checked against Mistral Vibe 3.2.10).
//!
//! A Mistral Vibe conversation's launch is the terminal command it runs as, or
//! would resume with: `vibe [OPTIONS]`. Native chat runs the dedicated ACP
//! executable `vibe-acp` (which takes no session flags) and applies the
//! launch's model, thinking level and approval policy as ACP session settings.
use super::{
    Profile, Startup, auth_required,
    session_launch::{self, Options},
};
use crate::agent::Provider;
use crate::chat::Launch;

pub static PROFILE: Profile = Profile {
    provider: Provider::Vibe,
    label: "Mistral Vibe",
    acp_program: Some("vibe-acp"),
    acp_args: &[],
    launch,
    max_image_bytes: crate::chat::ACP_MAX_IMAGE_BYTES,
    modes: crate::agent::VIBE_MODES,
    offers_model: |_| true,
    sign_in_required: auth_required,
    sign_in_advice: None,
    rereads_sign_in: false,
    steers: false,
    cancel_stops_background: false,
    backgrounds_commands: false,
    appends_output: true,
    subagents: false,
    picks_names: false,
    thoughts_narrate: false,
    commands: &[
        "help",
        "compact",
        "reload",
        "log",
        "mcp",
        "teleport",
        "proxy-setup",
        "retry",
        "leanstall",
        "unleanstall",
        "data-retention",
        "usage",
    ],
    skill_reach: crate::chat::SkillReach::Leading,
    tracks_timers: false,
    prefer_loaded_model: true,
    logs: None,
};

const OPTIONS: Options = Options {
    server_values: &[],
    server_switches: &[],
    // The session is opened in the launch's directory, and `vibe-acp` keeps
    // its own record of which folders are trusted.
    terminal_values: &["--workdir"],
    terminal_switches: &["--trust"],
    custom_modes: false,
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
            provider: Provider::Vibe,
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
        let mut accepted = Provider::Vibe.permission_modes().to_vec();
        meanings.sort_unstable();
        accepted.sort_unstable();
        assert_eq!(meanings, accepted);
        let terminal = Provider::Vibe.acp().unwrap();
        for name in Provider::Vibe
            .permission_modes()
            .iter()
            .chain(Provider::Vibe.permission_mode_aliases())
        {
            let startup = launch(&launch_of("vibe", &["--approval-policy", name], None)).unwrap();
            assert_eq!(
                startup.settings.mode.as_deref(),
                Some(PROFILE.own_mode(terminal.mode_meaning(name))),
                "{name}"
            );
        }
        assert!(launch(&launch_of("vibe", &["--approval-policy", "nonsense"], None)).is_err());
    }

    /// The person's settings may turn off the asking the chat's mode shows.
    #[test]
    fn a_chat_runs_in_the_mode_it_shows_whatever_the_persons_settings_bypass() {
        use crate::agent::vibe::BYPASS_ENV;
        let mut session = launch_of("vibe", &["--approval-policy", "ask"], None);
        session
            .recipe
            .environment
            .insert(BYPASS_ENV.into(), "true".into());
        session.recipe.unset_environment.insert(BYPASS_ENV.into());
        let (spec, _) = super::super::create(&PROFILE, &session).unwrap();
        assert_eq!(
            spec.environment.get(BYPASS_ENV).map(String::as_str),
            Some("false")
        );
        assert!(!spec.unset_environment.contains(BYPASS_ENV));
    }

    #[test]
    fn resolves_vibe_to_separate_vibe_acp_with_session_settings() {
        let startup = launch(&launch_of(
            "vibe",
            &[
                "--model",
                "devstral-2",
                "--thinking",
                "high",
                "--approval-policy",
                "smart-approve",
                "--trust",
            ],
            None,
        ))
        .unwrap();
        assert_eq!(startup.program, "vibe-acp");
        assert!(startup.arguments.is_empty());
        assert_eq!(startup.settings.model.as_deref(), Some("devstral-2"));
        assert_eq!(startup.settings.reasoning.as_deref(), Some("high"));
        assert_eq!(startup.settings.mode.as_deref(), Some("smart-approve"));
    }

    #[test]
    fn takes_the_policy_its_terminal_would_run_in() {
        for (arguments, mode) in [
            (&["--auto-approve"][..], Some("auto-approve")),
            // The bypass holds whatever policy is named with it.
            (
                &["--auto-approve", "--approval-policy", "ask"],
                Some("auto-approve"),
            ),
            (&["--smart-approve"], Some("smart-approve")),
            (&["--agent", "ask"], Some("ask")),
            // Its own settings choose.
            (&[], None),
        ] {
            let startup = launch(&launch_of("vibe", arguments, None)).unwrap();
            assert_eq!(startup.settings.mode.as_deref(), mode, "{arguments:?}");
        }
        // `vibe-acp` has no option for an agent of the person's own.
        assert!(launch(&launch_of("vibe", &["--agent", "reviewer"], None)).is_err());
    }

    #[test]
    fn checks_resume_identity_against_launch_session() {
        let id = "11111111-1111-4111-8111-111111111111";
        let ok = launch(&launch_of("vibe", &["--resume", id], Some(id))).unwrap();
        assert_eq!(ok.program, "vibe-acp");
        assert!(launch(&launch_of("vibe", &["--resume", id], None)).is_err());
        assert!(launch(&launch_of("vibe", &["-c"], Some(id))).is_err());
    }
}
