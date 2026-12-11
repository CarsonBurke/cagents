use super::*;

pub(super) fn script(shell: clap_complete::Shell) -> String {
    let mut output = Vec::new();
    clap_complete::generate(shell, &mut Cli::grammar(), "cagents", &mut output);
    String::from_utf8(output).expect("completion generators emit UTF-8")
}

pub(super) fn execute(shell: clap_complete::Shell) -> CommandOutput {
    let script = script(shell);
    CommandOutput {
        command: "completions",
        data: json!({"shell": shell.to_string(), "script": script}),
        human: script,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_entire_command_tree_has_help_text() {
        fn visit(command: &clap::Command, path: &str, missing: &mut Vec<String>) {
            if command
                .get_about()
                .is_none_or(|text| text.to_string().trim().is_empty())
            {
                missing.push(format!("{path}: command description"));
            }
            for argument in command.get_arguments() {
                if argument
                    .get_help()
                    .is_none_or(|text| text.to_string().trim().is_empty())
                {
                    missing.push(format!("{path}: argument {}", argument.get_id()));
                }
            }
            for child in command.get_subcommands() {
                visit(child, &format!("{path} {}", child.get_name()), missing);
            }
        }
        let command = Cli::grammar();
        let mut missing = Vec::new();
        visit(&command, "cagents", &mut missing);
        assert!(missing.is_empty(), "Missing help:\n{}", missing.join("\n"));
    }
    #[test]
    fn common_shell_scripts_cover_nested_agent_commands() {
        for shell in [
            clap_complete::Shell::Fish,
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Elvish,
            clap_complete::Shell::PowerShell,
        ] {
            let output = execute(shell);
            assert!(!output.human.is_empty());
            assert!(output.human.contains("spawn"), "{shell} lacks agent spawn");
        }
    }
    /// `help` completes every command it can explain, however deep, as it
    /// would if the grammar were not deferred.
    #[test]
    fn completions_explain_nested_commands_through_help() {
        let bash = script(clap_complete::Shell::Bash);
        for path in [
            "cagents__help__agent__spawn)",
            "cagents__agent__help__spawn)",
            "cagents__help__chat__capacity__set)",
        ] {
            assert!(bash.contains(path), "bash lacks {path}");
        }
    }

    /// Subcommand help leaves the global options out, but completion still
    /// offers them after a subcommand, where they are accepted.
    #[test]
    fn completions_offer_global_options_after_a_subcommand() {
        let fish = script(clap_complete::Shell::Fish);
        for option in ["device", "json", "no-start"] {
            assert!(
                fish.lines()
                    .any(|line| line.contains("__fish_seen_subcommand_from spawn")
                        && line.contains(&format!(" -l {option} "))),
                "fish lacks --{option} after agent spawn"
            );
        }
        let bash = script(clap_complete::Shell::Bash);
        let spawn = bash
            .split("cagents__agent__spawn)")
            .nth(1)
            .and_then(|rest| rest.lines().find(|line| line.contains("opts=")))
            .expect("bash completes agent spawn");
        for option in ["--device", "--json", "--no-start"] {
            assert!(
                spawn.contains(&format!(" {option} ")),
                "bash lacks {option}: {spawn}"
            );
        }
    }
    #[test]
    fn completions_bypass_device_and_service_routing() {
        let cli = Cli::try_parse_from([
            "cagents",
            "--device",
            "missing-device",
            "completions",
            "fish",
        ])
        .unwrap();
        assert!(!staged_command_requires_daemon(&cli.command));
        assert!(!routes_to_staged_owner(&cli.command));
        assert_eq!(
            run_from([
                "cagents",
                "--device",
                "missing-device",
                "completions",
                "fish"
            ]),
            ExitCode::SUCCESS
        );
    }
    #[test]
    fn automation_page_sizes_are_explicit_and_bounded() {
        for command in ["list", "history"] {
            for limit in ["1", "100"] {
                assert!(
                    Cli::try_parse_from(["cagents", "automation", command, "--limit", limit])
                        .is_ok()
                );
            }
            for limit in ["0", "101"] {
                assert!(
                    Cli::try_parse_from(["cagents", "automation", command, "--limit", limit])
                        .is_err()
                );
            }
        }
        let help = Cli::parse_arguments(["cagents", "automation", "list", "--help"])
            .unwrap_err()
            .to_string();
        assert!(!help.contains("a cursor"));
        assert!(help.contains("--after"));
    }
    #[test]
    fn spawn_help_explains_provider_settings() {
        let help = Cli::parse_arguments(["cagents", "agent", "spawn", "--help"])
            .unwrap_err()
            .to_string();
        for text in [
            "Provider model ID",
            "provider/model",
            "acceptEdits",
            "on-request",
            "always-ask",
        ] {
            assert!(help.contains(text), "missing {text}: {help}");
        }
    }

    #[test]
    fn permission_reviewer_help_explains_session_ids_and_history_limits() {
        let help = |subcommand| {
            let error =
                Cli::parse_arguments(["cagents", "permission-reviewer", subcommand, "--help"])
                    .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            error.to_string()
        };
        let session = help("session");
        assert!(session.contains("cagents sessions --json --fields id"));
        assert!(session.contains("[possible values: on, off]"));

        let history = help("history");
        assert!(history.contains("1 through 200"));
        assert!(history.contains("[default: 20]"));
    }
}
