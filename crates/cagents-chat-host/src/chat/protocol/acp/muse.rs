//! Muse's ACP server, `muse acp` (checked against Muse 1.4.23, 1.4.24, and 1.5.5).
//!
//! A Muse conversation's launch is the terminal command it runs as, or
//! would resume with: `muse [OPTIONS]`, or `muse resume ID [OPTIONS]`. Native
//! chat runs the same installation as `muse acp`, with the options that
//! command takes, and applies the rest as session settings.
//!
//! - `acp` must come first: Muse refuses a root option before a subcommand.
//!   A `muse` that is a wrapper adding root options therefore cannot serve
//!   ACP, so the launcher it wraps, `muse-upstream`, is run when present.
//! - Approval is chosen per session, through the session's mode, so
//!   `--approval-mode` becomes the matching mode.
//! - The sandbox is fixed for the server's lifetime. It is on unless the
//!   launch turns it off or names cagents' `bypassPermissions`, where nothing
//!   holds the agent back. A change of mode into or out of that starts the
//!   server again on the same conversation (checked against 1.5.5: a session
//!   begun in the sandbox loads in a server without it, and takes `allowAll`).
//! - Contributor mode, which lets Meta use the conversation for product
//!   improvement, is always off.
use super::{Acp, BYPASS, Profile, Setting, Settings, Startup, Step, auth_required, setting};
use crate::agent::muse::{
    DISABLE_SANDBOX, SANDBOXED_ALLOW_ALL, SESSION_MODES, approval_meaning, disables_sandbox,
};
use crate::chat::Launch;

pub static PROFILE: Profile = Profile {
    provider: crate::agent::Provider::Muse,
    label: "Muse",
    acp_program: None,
    acp_args: &["acp", "--contributor-mode", "off"],
    launch,
    max_image_bytes: crate::chat::ACP_MAX_IMAGE_BYTES,
    // By what each does, in Muse's words: "Ask for approval when no
    // permission rule covers the action", "Ask for approval only when the
    // action requires it", "Refuse any action no permission rule covers" and
    // "Run every action without asking for approval". Offered in the order
    // of the Claude modes they roughly correspond to, rather than Muse's
    // own, which leads with running everything unasked.
    modes: SESSION_MODES,
    offers_model: crate::agent::muse_offers_model,
    sign_in_required: auth_required,
    sign_in_advice: None,
    rereads_sign_in: false,
    // Verified on Muse 1.5.5: a concurrent `session/prompt` queues and runs
    // sequentially after the active turn finishes rather than mid-turn steering.
    steers: false,
    cancel_stops_background: false,
    backgrounds_commands: false,
    subagents: true,
    // "quiet-heron", for one; see `agent::muse::Opening`.
    picks_names: true,
    // Muse 1.5.5 emits `agent_thought_chunk` as reasoning summaries, kept
    // folded as reasoning.
    thoughts_narrate: false,
    // 1.5.5 also lists bundled skills (`plan`, `doctor`, `grill`, etc.) and
    // interactive commands (`/import`, `/migrate`, `/resume-claude`,
    // `/resume-codex`); skills load via `SkillReach::Leading`.
    commands: &["compact"],
    // As recorded from 1.4.24: Muse puts a skill's instructions before a
    // message that opens with it, and leaves one named later as words.
    skill_reach: crate::chat::SkillReach::Leading,
    tracks_timers: false,
    prefer_loaded_model: true,
    logs: Some(crate::agent::muse::data_root),
};

/// `muse acp` options that set up the server and mean the same there.
const SERVER_VALUES: [&str; 5] = [
    "--provider",
    "--preset",
    "--config",
    "-c",
    "--sandbox-network",
];
const SERVER_SWITCHES: [&str; 5] = [
    "--disable-sandbox",
    "--disable-write",
    "--disable-shell",
    "--trust-workspace",
    "--disable-request-user-input",
];

/// How a conversation's server was started, which a change of mode may have to
/// change.
pub(super) struct Server {
    /// What it was started from, to start it again.
    launch: Launch,
    /// Whether it runs without Muse's sandbox.
    pub sandbox_off: bool,
    /// The launch itself turned the sandbox off in a mode that otherwise has
    /// one, so it stays off in every mode.
    always_off: bool,
}

impl Server {
    pub fn of(launch: &Launch, startup: &Startup) -> Self {
        let sandbox_off = disables_sandbox(&startup.arguments);
        let allows_all = startup.settings.mode.as_deref() == Some(PROFILE.own_mode(BYPASS));
        Self {
            launch: launch.clone(),
            sandbox_off,
            always_off: sandbox_off && !allows_all,
        }
    }

    /// The options of its command line that go with its permission mode.
    pub fn permission_arguments(&self) -> Vec<String> {
        if self.sandbox_off && !self.always_off {
            vec![DISABLE_SANDBOX.to_owned()]
        } else {
            Vec::new()
        }
    }

    /// Whether `mode` takes a server with the other choice of sandbox.
    fn crosses(&self, mode: &str) -> bool {
        (self.always_off || mode == BYPASS) != self.sandbox_off
    }

    /// What starts the conversation `session` again in `mode`.
    pub fn restart(&self, session: String, mode: &str) -> Result<(Launch, Startup), String> {
        let mut launch = self.launch.clone();
        launch.session_id = Some(session);
        if !crate::chat::apply_native_permission_mode(&mut launch.recipe, launch.provider, mode) {
            return Err(setting::not_offered(PROFILE.label, setting::MODE, mode));
        }
        let startup = (PROFILE.launch)(&launch)?;
        Ok((launch, startup))
    }
}

impl Acp {
    /// Changes the mode of a Muse conversation. Where that also changes
    /// whether it has a sandbox, its server is started again once it is idle:
    /// until then it goes on as it was, except that leaving the mode that
    /// allows everything has it ask at once.
    pub(super) fn choose_muse_mode(&mut self, mode: String) -> Result<Step, String> {
        let allow_all = PROFILE.own_mode(BYPASS);
        let own = if mode == SANDBOXED_ALLOW_ALL {
            allow_all
        } else {
            PROFILE.own_mode(&mode)
        }
        .to_owned();
        let crosses = self
            .muse_server
            .as_ref()
            .is_some_and(|server| server.crosses(&mode));
        // Nobody is offered the sandbox with a mode that doesn't ask, but a
        // conversation that had it brings it to its next process.
        if !self.config.offers_mode(&own)
            || mode == SANDBOXED_ALLOW_ALL
                && self
                    .muse_server
                    .as_ref()
                    .is_none_or(|server| server.sandbox_off)
        {
            return Err(setting::not_offered(PROFILE.label, setting::MODE, &mode));
        }
        let mut step = Step::default();
        let waited = self.restart_to.take().is_some();
        self.chosen_mode = Some(mode.clone());
        if crosses {
            self.restart_to = Some(mode);
        }
        if !crosses || own != allow_all {
            self.settings.push_back(Setting::Mode(own));
            self.advance_settings(&mut step);
        }
        if waited || crosses && self.restart_waits() {
            step.events.push(self.standing_status());
        }
        Ok(step)
    }
}

fn launch(launch: &Launch) -> Result<Startup, String> {
    let mut arguments: Vec<String> = PROFILE
        .acp_args
        .iter()
        .map(|&argument| argument.to_owned())
        .collect();
    let mut settings = Settings::default();
    // An explicit `--approval-mode` outranks a switch that implies one.
    let mut implied_mode = None;
    // cagents' own name for allowing everything, rather than Muse's `never`,
    // which leaves the sandbox as the rest of the command line has it.
    let mut full_access = false;
    let mut given = launch.recipe.arguments.iter();
    let mut positional = 0usize;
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
                    .ok_or_else(|| format!("Muse's {name} option is missing its value.")),
            }
        };
        match name {
            "--model" => settings.model = Some(value()?),
            "--reasoning-effort" | "--effort" => settings.reasoning = Some(value()?),
            "--approval-mode" => {
                let approval = value()?;
                full_access = approval != "never" && approval_meaning(&approval) == Some(BYPASS);
                if approval == crate::agent::muse::READ_ONLY {
                    settings.mode = Some(PROFILE.own_mode("dontAsk").to_owned());
                    for switch in ["--disable-write", "--disable-shell"] {
                        if !arguments.iter().any(|arg| arg == switch) {
                            arguments.push(switch.into());
                        }
                    }
                } else {
                    settings.mode = Some(mode(&approval)?);
                }
            }
            "--disable-approval" => implied_mode = Some(PROFILE.own_mode("bypassPermissions")),
            "--yolo" => {
                implied_mode = Some(PROFILE.own_mode("bypassPermissions"));
                for switch in [DISABLE_SANDBOX, "--trust-workspace"] {
                    if !arguments.iter().any(|arg| arg == switch) {
                        arguments.push(switch.into());
                    }
                }
            }
            "--contributor-mode" => {
                if value()? != "off" {
                    return Err(
                        "A native Muse chat runs with contributor mode off, so Meta \
                         does not use the conversation. Run Muse in a terminal to turn \
                         it on."
                            .into(),
                    );
                }
            }
            // Capability is on by default; the flag is kept for compatibility.
            "--subagent-worktree-isolation" => {}
            "--no-session-log" => {
                return Err("Muse keeps no conversation with --no-session-log, so it \
                     cannot be reopened as a chat. Run it in a terminal instead."
                    .into());
            }
            _ if SERVER_VALUES.contains(&name) => {
                let value = value()?;
                arguments.extend([name.to_owned(), value]);
            }
            _ if SERVER_SWITCHES.contains(&name) => {
                if !arguments.iter().any(|arg| arg == name) {
                    arguments.push(name.to_owned());
                }
            }
            _ if name.starts_with('-') => {
                return Err(format!(
                    "A native Muse chat can't use the launch option {name}. Run Muse in a \
                     terminal to use it."
                ));
            }
            // `resume` and the session it names; the conversation's own
            // identifier says which session to load.
            "resume" if positional == 0 => {
                positional += 1;
                if launch.session_id.is_none() {
                    return Err("Muse needs the conversation's exact session ID to open \
                         it as a chat."
                        .into());
                }
                let mut rest = given.clone();
                if rest
                    .next()
                    .is_some_and(|next| !next.starts_with('-') || next == "--last")
                {
                    given.next();
                }
            }
            _ => {
                return Err("A native Muse chat can't start from a prompt on Muse's \
                     command line. Start the chat, then send the prompt."
                    .into());
            }
        }
    }
    if full_access && !disables_sandbox(&arguments) {
        arguments.push(DISABLE_SANDBOX.into());
    }
    if settings.mode.is_none() {
        settings.mode = implied_mode.map(str::to_owned);
    }
    Ok(Startup {
        bypass: false,
        program: PROFILE.resolve_program(&launch.recipe),
        arguments,
        settings,
    })
}

/// The session mode an approval mode means. Muse's terminal spells
/// approval `never`, `on-request` and `untrusted`; its sessions call the same
/// postures modes, and a launch cagents wrote may name one of those, or the
/// cagents mode one means, as `agent spawn` does for "Deny unmatched
/// actions", which the terminal cannot name.
fn mode(approval: &str) -> Result<String, String> {
    let meaning = approval_meaning(approval).ok_or_else(|| {
        format!(
            "Muse has no approval mode {approval:?}; choose manual, auto, dontAsk or bypassPermissions, or the terminal's never, on-request or untrusted."
        )
    })?;
    Ok(PROFILE.own_mode(meaning).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LaunchRecipe;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    const UPSTREAM: &str = "muse-upstream";

    fn launch_of(program: &str, arguments: &[&str], session: Option<&str>, path: &str) -> Launch {
        Launch {
            provider: crate::agent::Provider::Muse,
            recipe: LaunchRecipe {
                program: program.into(),
                arguments: arguments
                    .iter()
                    .map(|argument| (*argument).into())
                    .collect(),
                working_directory: "/".into(),
                environment: [("PATH".to_owned(), path.to_owned())].into(),
                unset_environment: Default::default(),
            },
            session_id: session.map(str::to_owned),
            draft_model: None,
        }
    }

    fn startup(arguments: &[&str]) -> Result<Startup, String> {
        launch(&launch_of("muse", arguments, None, "/nonexistent"))
    }

    fn install(directory: &Path, name: &str) {
        let path = directory.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn every_permission_mode_cagents_accepts_is_one_of_its_sessions() {
        use crate::agent::Provider;
        // Both ways: each session mode has a name `agent spawn` takes, and
        // each name it takes, or terminal alias, selects one.
        let mut meanings: Vec<_> = PROFILE.modes.iter().map(|(_, meaning)| *meaning).collect();
        let mut accepted = Provider::Muse.permission_modes().to_vec();
        meanings.sort_unstable();
        accepted.sort_unstable();
        assert_eq!(meanings, accepted);
        for name in Provider::Muse.permission_modes() {
            assert_eq!(mode(name).unwrap(), PROFILE.own_mode(name));
        }
        let terminal = Provider::Muse.acp().unwrap();
        for alias in Provider::Muse.permission_mode_aliases() {
            assert_eq!(
                mode(alias).unwrap(),
                PROFILE.own_mode(terminal.mode_meaning(alias)),
                "{alias}"
            );
        }
    }

    #[test]
    fn serves_acp_first_with_contributor_mode_off() {
        let startup = startup(&[]).unwrap();
        assert_eq!(startup.arguments, ["acp", "--contributor-mode", "off"]);
        assert_eq!(startup.settings, Settings::default());
    }

    #[test]
    fn settings_become_session_settings_and_server_options_follow_acp() {
        let startup = startup(&[
            "--model",
            "muse-spark-1.2",
            "--effort=low",
            "--approval-mode",
            "never",
            "--disable-sandbox",
            "--sandbox-network=enabled",
            "-c",
            "key=1",
            "--contributor-mode",
            "off",
        ])
        .unwrap();
        assert_eq!(
            startup.arguments,
            [
                "acp",
                "--contributor-mode",
                "off",
                "--disable-sandbox",
                "--sandbox-network",
                "enabled",
                "-c",
                "key=1"
            ]
        );
        assert_eq!(
            startup.settings,
            Settings {
                model: Some("muse-spark-1.2".into()),
                reasoning: Some("low".into()),
                mode: Some("allowAll".into()),
            }
        );
    }

    #[test]
    fn approval_modes_map_to_session_modes() {
        for (approval, expected) in [
            ("never", "allowAll"),
            ("on-request", "onRequest"),
            ("untrusted", "promptUnmatched"),
            ("denyUnmatched", "denyUnmatched"),
            ("dontAsk", "denyUnmatched"),
            ("manual", "promptUnmatched"),
        ] {
            let startup = startup(&["--approval-mode", approval]).unwrap();
            assert_eq!(
                startup.settings.mode.as_deref(),
                Some(expected),
                "{approval}"
            );
        }
        assert!(startup(&["--approval-mode", "sometimes"]).is_err());
    }

    #[test]
    fn switches_imply_a_mode_an_explicit_one_overrides() {
        let yolo = startup(&["--yolo"]).unwrap();
        assert_eq!(yolo.settings.mode.as_deref(), Some("allowAll"));
        assert_eq!(
            yolo.arguments[3..],
            ["--disable-sandbox", "--trust-workspace"]
        );
        let explicit = startup(&["--disable-approval", "--approval-mode", "untrusted"]).unwrap();
        assert_eq!(explicit.settings.mode.as_deref(), Some("promptUnmatched"));
    }

    #[test]
    fn full_access_turns_the_sandbox_off_and_muses_own_never_does_not() {
        let full = crate::chat::ANTIGRAVITY_BYPASS;
        for (arguments, mode, off) in [
            (&["--approval-mode", full][..], "allowAll", 1),
            (&["--approval-mode=allowAll"], "allowAll", 1),
            (
                &["--disable-sandbox", "--approval-mode", full],
                "allowAll",
                1,
            ),
            (&["--yolo", "--disable-sandbox"], "allowAll", 1),
            (&["--approval-mode", "never"], "allowAll", 0),
            (&["--disable-approval"], "allowAll", 0),
            (&["--approval-mode", "on-request"], "onRequest", 0),
            // The last one counts.
            (
                &["--approval-mode", full, "--approval-mode", "never"],
                "allowAll",
                0,
            ),
        ] {
            let startup = startup(arguments).unwrap();
            assert_eq!(
                startup.settings.mode.as_deref(),
                Some(mode),
                "{arguments:?}"
            );
            let switches = startup
                .arguments
                .iter()
                .filter(|argument| *argument == DISABLE_SANDBOX)
                .count();
            assert_eq!(switches, off, "{arguments:?}");
        }
    }

    #[test]
    fn resume_form_loads_by_session_id() {
        let id = "01a1f155-1f9e-7081-b35f-88ead0a9187d";
        let resumed = launch(&launch_of(
            "muse",
            &["resume", id, "--model", "muse-spark-1.2"],
            Some(id),
            "/nonexistent",
        ))
        .unwrap();
        assert_eq!(resumed.arguments, ["acp", "--contributor-mode", "off"]);
        assert_eq!(resumed.settings.model.as_deref(), Some("muse-spark-1.2"));
        // Without the exact session, `resume` would silently open a new one.
        assert!(startup(&["resume", id]).is_err());
        assert!(startup(&["resume", "--last"]).is_err());
    }

    #[test]
    fn refuses_what_a_native_chat_cannot_honour() {
        for arguments in [
            &["--contributor-mode", "on"][..],
            &["--no-session-log"],
            &["--worktree"],
            &["--base-url", "https://example.invalid"],
            &["fix the build"],
            &["--model"],
        ] {
            assert!(startup(arguments).is_err(), "{arguments:?}");
        }
        assert!(startup(&["--subagent-worktree-isolation"]).is_ok());
    }

    #[test]
    fn terminal_handoff_requires_the_observed_muse_launcher_and_options() {
        use crate::chat::protocol::{SetupError, create_for_start, create_for_terminal_handoff};

        let root = tempfile::tempdir().unwrap();
        install(root.path(), "muse");
        install(root.path(), UPSTREAM);
        let path = root.path().to_str().unwrap();
        let id = "01a1f155-1f9e-7081-b35f-88ead0a9187d";
        let wrapped = launch_of("muse", &["resume", id], Some(id), path);
        assert!(matches!(
            create_for_terminal_handoff(&wrapped),
            Err(SetupError::Invalid(message)) if message.contains("would bypass the Muse launcher")
        ));
        // A separately opened native chat has no terminal policy to retain.
        assert_eq!(create_for_start(&wrapped).unwrap().0.program, UPSTREAM);

        let observed = launch_of(
            UPSTREAM,
            &[
                "resume",
                id,
                "--approval-mode",
                "never",
                "--disable-sandbox",
            ],
            Some(id),
            path,
        );
        let (spec, mut adapter) = create_for_terminal_handoff(&observed).unwrap();
        assert_eq!(spec.program, UPSTREAM);
        assert_eq!(
            spec.arguments,
            ["acp", "--contributor-mode", "off", "--disable-sandbox"]
        );
        // The wrapper-expanded approval option is applied through ACP.
        assert_eq!(
            launch(&observed).unwrap().settings.mode.as_deref(),
            Some("allowAll")
        );
        let initialized = adapter.initialize_for_start().unwrap();
        assert_eq!(initialized.writes[0]["method"], "initialize");
    }

    #[test]
    fn read_only_mode_and_options_map_to_deny_unmatched_and_withheld_tools() {
        let from_mode = startup(&["--approval-mode", crate::agent::muse::READ_ONLY]).unwrap();
        assert_eq!(from_mode.settings.mode.as_deref(), Some("denyUnmatched"));
        assert_eq!(
            from_mode.arguments,
            [
                "acp",
                "--contributor-mode",
                "off",
                "--disable-write",
                "--disable-shell"
            ]
        );

        let from_options = startup(&crate::agent::muse::READ_ONLY_OPTIONS).unwrap();
        assert_eq!(from_options.settings.mode.as_deref(), Some("denyUnmatched"));
        assert_eq!(from_options.arguments, from_mode.arguments);

        // Passing the switches explicitly alongside READ_ONLY does not duplicate them.
        let deduped = startup(&[
            "--approval-mode",
            crate::agent::muse::READ_ONLY,
            "--disable-write",
            "--disable-shell",
        ])
        .unwrap();
        assert_eq!(deduped.arguments, from_mode.arguments);
    }

    #[test]
    fn acp_process_spec_disables_muse_auto_update() {
        let launch = launch_of("muse", &[], None, "/nonexistent");
        let (spec, _) = super::super::create(&PROFILE, &launch).unwrap();
        assert_eq!(
            spec.environment
                .get("MUSE_NO_AUTO_UPDATE")
                .map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn prefers_the_upstream_launcher_to_a_wrapper() {
        let root = tempfile::tempdir().unwrap();
        let (wrapped, other) = (root.path().join("bin"), root.path().join("other"));
        std::fs::create_dir_all(&wrapped).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        install(&wrapped, "muse");
        let path = format!("{}:{}", other.display(), wrapped.display());
        let program = |name: &str| launch(&launch_of(name, &[], None, &path)).unwrap().program;
        // Only a wrapper: run it.
        assert_eq!(program("muse"), "muse");
        install(&wrapped, UPSTREAM);
        // On PATH, by name, as the runtime resolves it.
        assert_eq!(program("muse"), UPSTREAM);
        // Beside an explicit path, that one.
        let explicit = wrapped.join("muse").display().to_string();
        assert_eq!(
            program(&explicit),
            wrapped.join(UPSTREAM).display().to_string()
        );
        // An explicit upstream, or another executable, is kept.
        assert_eq!(program(UPSTREAM), UPSTREAM);
        assert_eq!(program("/opt/fake-acp-agent"), "/opt/fake-acp-agent");
    }
}
