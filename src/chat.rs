//! Structured native-agent conversations. Provider JSON stays behind adapters;
//! the UI and daemon exchange bounded, typed messages rather than terminal text.
use crate::agent::{ActivityState, Provider};
use crate::model::LaunchRecipe;
use serde::{Deserialize, Serialize};
pub mod acp_levels;
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub mod command_reading;
pub mod compose;
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub mod coordination;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod draft_permission;
pub mod failure;
pub mod fresh;
pub mod notification;
pub mod permission_mode;
#[cfg(any(test, feature = "ui", feature = "host", feature = "test-support"))]
pub mod plan;
pub mod presentation;
pub mod pricing;
pub mod prompt_cache;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod readable;
mod request_answer;
mod request_summary;
pub mod schedule;
#[cfg(any(test, feature = "ui", feature = "host", feature = "test-support"))]
pub(crate) mod shell;
pub use request_answer::{AnswerError, PlainAnswer, QUICK_CHOICES, QUICK_LABEL_CHARS, QuickAnswer};
pub use request_summary::{
    ApprovalLine, ApprovalTarget, CLAUDE_QUESTION_WAITING, CODEX_OPTIONAL_QUESTION,
    CODEX_QUESTION_WAITING, QUESTION_WAITING, RequestReading, RequestSummary, SUMMARY_CHARS,
};
pub use schedule::{Schedule, ScheduledJob, Wakeup};

/// Grace periods shared with clients that must wait for confirmed teardown.
pub const INTERRUPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub const TERMINATE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Time for each frame of a native holder's startup exchange.
#[cfg(any(feature = "host", target_os = "macos", test))]
pub const NATIVE_HOLDER_START_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(any(
    feature = "ui",
    all(any(test, feature = "test-support"), feature = "host")
))]
pub mod client;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod skills;
mod work_hold;
pub use work_hold::{BackgroundStops, Held, HeldSubagent, WorkHold};

// The ACP adapter puts the permission kind in the option description, since
// option IDs and names are assigned by the provider.
pub const ACP_ALLOW_ONCE_DESCRIPTION: &str = "Allow this time";
pub const ACP_REJECT_ONCE_DESCRIPTION: &str = "Refuse this time";

/// Whether answering a request with `action` turns its work down rather than
/// authorizing it.
pub fn declines(action: &str) -> bool {
    matches!(action, "deny" | "decline" | "reject" | "cancel" | "abort")
}

/// Whether a provider-level failure requires the reader to renew the login.
/// Only explicit authentication failures qualify: a bare HTTP 401 can describe
/// a tool or service unrelated to the conversation's provider account.
pub fn requires_sign_in(provider: Provider, message: &str) -> bool {
    // An ACP conversation words every sign-in failure the same way, from the
    // protocol's own `auth_required` error.
    if provider.speaks_acp() {
        return message.starts_with(ACP_SIGN_IN_PREFIX);
    }
    if provider != Provider::Codex {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    [
        "access token could not be refreshed",
        "refresh token has already been used",
        "refresh token has been revoked",
        "refresh token has expired",
        "refresh token is expired",
        "not logged in",
        "authentication required",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
        || (["sign in again", "signing in again", "log in again"]
            .iter()
            .any(|phrase| lower.contains(phrase))
            && ["token", "authentication", "logged out"]
                .iter()
                .any(|phrase| lower.contains(phrase)))
}

/// Whether a sign-in failure comes from an agent that keeps its sign-in where
/// the agents cagents starts can't read it while the desktop keyring is
/// locked: an Antigravity too old to keep it in a file. Signing in again
/// cannot help until it is updated.
pub fn sign_in_needs_update(provider: Provider, message: &str) -> bool {
    provider == Provider::Antigravity
        && message.contains(crate::agent::antigravity::KEYRING_SIGN_IN)
}

/// How an ACP conversation's sign-in failure begins.
pub const ACP_SIGN_IN_PREFIX: &str = "Authentication required";

/// How an ACP conversation's failure begins when the provider refused a
/// turn because the login has no usage allowance, such as Muse's 402 for a
/// login without a subscription. The provider's own reason follows.
pub const ACP_NO_ALLOWANCE_PREFIX: &str = "No usage allowance: ";

/// The provider's reason, when `message` is an ACP conversation's report of
/// a login with no usage allowance: only the adapter's own words begin one.
pub fn no_allowance_reason(provider: Provider, message: &str) -> Option<&str> {
    if !provider.speaks_acp() {
        return None;
    }
    message
        .strip_prefix(ACP_NO_ALLOWANCE_PREFIX)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
}

const SIGN_IN_VERIFICATION_MARKER: &str = "\nSign-in verification: ";

pub fn sign_in_verification_detail(message: &str) -> Option<&str> {
    message
        .split_once(SIGN_IN_VERIFICATION_MARKER)
        .map(|(_, detail)| detail)
}

pub fn sign_in_verification_failure(failure: &str, detail: &str) -> String {
    let original = failure
        .split_once(SIGN_IN_VERIFICATION_MARKER)
        .map_or(failure, |(original, _)| original);
    let mut chars = detail.chars().map(|character| {
        if character.is_whitespace() {
            ' '
        } else {
            character
        }
    });
    let mut bounded: String = chars.by_ref().take(512).collect();
    if chars.next().is_some() {
        bounded.pop();
        bounded.push('…');
    }
    format!("{original}{SIGN_IN_VERIFICATION_MARKER}{}", bounded.trim())
}

#[cfg(test)]
mod authentication_tests {
    use super::*;

    #[test]
    fn sign_in_recovery_requires_an_explicit_codex_authentication_failure() {
        for message in [
            "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
            "Codex RPC error: refresh token has already been used",
            "Authentication token expired. Please sign in again.",
            "Codex RPC error: Not logged in",
        ] {
            assert!(requires_sign_in(Provider::Codex, message), "{message}");
        }
        for message in [
            "HTTP 401 from the deployment tool",
            "Connection refused",
            "Permission denied",
            "Please sign in again to the database",
            "Token budget exhausted",
        ] {
            assert!(!requires_sign_in(Provider::Codex, message), "{message}");
        }
        assert!(!requires_sign_in(Provider::Claude, "Not logged in"));
        assert!(!requires_sign_in(Provider::Omp, "Not logged in"));
    }

    #[test]
    fn an_acp_provider_needs_sign_in_only_for_its_adapter_s_own_words() {
        let failure =
            format!("{ACP_SIGN_IN_PREFIX}: sign in to Antigravity, then try again. (log in first)");
        assert!(requires_sign_in(Provider::Antigravity, &failure));
        // The words a tool's output may quote are not the protocol's signal.
        for message in [
            "Not logged in",
            "The deployment said: Authentication required",
            "Please sign in again",
        ] {
            assert!(
                !requires_sign_in(Provider::Antigravity, message),
                "{message}"
            );
        }
    }
}

#[cfg(test)]
mod acp_permission_tests {
    use super::*;

    fn recipe(arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            program: "agy".into(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect(),
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        }
    }

    #[test]
    fn an_acp_terminal_names_its_mode_in_its_own_words() {
        let provider = Provider::Antigravity;
        let mut launch = recipe(&["--model", "m", "--mode=plan"]);
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("plan")
        );
        assert!(apply_acp_permission_mode(
            &mut launch,
            provider,
            "acceptEdits"
        ));
        assert_eq!(launch.arguments, ["--model", "m", "--mode", "accept-edits"]);
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("acceptEdits")
        );
        // Its default is the absence of the option, which `agy` requires.
        assert!(apply_acp_permission_mode(&mut launch, provider, "default"));
        assert_eq!(launch.arguments, ["--model", "m"]);
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("default")
        );
        // A mode never hides the conversation the command resumes.
        let mut resume = recipe(&["--model", "m", "--conversation", "c"]);
        assert!(apply_acp_permission_mode(&mut resume, provider, "plan"));
        assert_eq!(
            resume.arguments,
            ["--model", "m", "--mode", "plan", "--conversation", "c"]
        );
        assert_eq!(provider.resume_id(&resume.arguments), Some("c"));
        // Approving everything is a switch, not a mode, and replaces any mode.
        assert!(apply_acp_permission_mode(
            &mut launch,
            provider,
            "bypassPermissions"
        ));
        assert_eq!(
            launch.arguments,
            ["--model", "m", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("bypassPermissions")
        );
        // A mode the agent does not have changes nothing.
        launch.arguments = ["--model", "m"].map(String::from).to_vec();
        assert!(!apply_acp_permission_mode(
            &mut launch,
            provider,
            "nonsense"
        ));
        assert_eq!(launch.arguments, ["--model", "m"]);
        assert!(!apply_acp_permission_mode(
            &mut launch,
            Provider::Codex,
            "plan"
        ));
        assert_eq!(acp_permission_mode(&launch, Provider::Codex), None);
    }

    /// A recipe that runs as the person whose home is `home`.
    #[cfg(any(feature = "host", feature = "ui"))]
    fn recipe_at(home: &std::path::Path, arguments: &[&str]) -> LaunchRecipe {
        let mut launch = recipe(arguments);
        launch
            .environment
            .insert("HOME".into(), home.to_string_lossy().into_owned());
        launch
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    fn save_settings(home: &std::path::Path, settings: &str) {
        let path = crate::agent::antigravity::settings_path(None, home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, settings).unwrap();
    }

    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn an_account_home_replaces_the_users_for_antigravity_settings() {
        let user = tempfile::tempdir().unwrap();
        let account = tempfile::tempdir().unwrap();
        save_settings(user.path(), r#"{"toolPermission":"always-proceed"}"#);
        let account_arguments = ["--gemini_dir", account.path().to_str().unwrap()];
        // The user's own settings are not the account's.
        let launch = recipe_at(user.path(), &account_arguments);
        assert!(!antigravity_configured_bypass(&launch));
        let path = crate::agent::antigravity::settings_path(Some(account.path()), user.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        assert!(antigravity_configured_bypass(&launch));
        // An account home that cannot be read keeps asking.
        let relative = recipe_at(user.path(), &["--gemini_dir", "relative"]);
        assert!(!antigravity_configured_bypass(&relative));
    }

    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn a_launch_that_names_nothing_follows_the_persons_antigravity_settings() {
        let home = tempfile::tempdir().unwrap();
        let unnamed = recipe_at(home.path(), &["--model", "m"]);
        // No settings file asks.
        assert!(!antigravity_configured_bypass(&unnamed));
        for (settings, bypass) in [
            (r#"{"toolPermission":"always-proceed"}"#, true),
            (r#"{"toolPermission":"request-review"}"#, false),
            (r#"{"toolPermission":"strict"}"#, false),
            (r#"{"toolPermission":"proceed-in-sandbox"}"#, false),
            (r#"{"toolPermission":"someday"}"#, false),
            (r#"{"toolPermission":"always-proceed""#, false),
            (r#"{"agentMode":"accept-edits"}"#, false),
        ] {
            save_settings(home.path(), settings);
            assert_eq!(
                antigravity_configured_bypass(&unnamed),
                bypass,
                "{settings}"
            );
        }
        save_settings(home.path(), r#"{"toolPermission":"always-proceed"}"#);
        // What the launch names wins: a mode, whichever it is, or the switch.
        for explicit in [
            &["--mode", "default"][..],
            &["--mode=plan"],
            &["--mode", "accept-edits", "--model", "m"],
        ] {
            let named = recipe_at(home.path(), explicit);
            assert!(antigravity_names_permissions(&named), "{explicit:?}");
            assert!(!antigravity_configured_bypass(&named), "{explicit:?}");
        }
        let switched = recipe_at(home.path(), &["--dangerously-skip-permissions"]);
        assert!(antigravity_bypasses(&switched));
        assert!(antigravity_names_permissions(&switched));
        // Another account's home is that account's settings, and a home that
        // is not an absolute path is none.
        let mut elsewhere = unnamed.clone();
        elsewhere
            .environment
            .insert("HOME".into(), "relative".into());
        assert!(!antigravity_configured_bypass(&elsewhere));
        let other = tempfile::tempdir().unwrap();
        elsewhere
            .environment
            .insert("HOME".into(), other.path().to_string_lossy().into_owned());
        assert!(!antigravity_configured_bypass(&elsewhere));
    }

    #[test]
    fn a_native_launch_names_the_default_the_terminal_leaves_out() {
        let provider = Provider::Antigravity;
        let mut launch = recipe(&["--model", "m", "--conversation", "c"]);
        // Choosing to ask, over settings that would not.
        assert!(apply_native_permission_mode(
            &mut launch,
            provider,
            "default"
        ));
        assert_eq!(
            launch.arguments,
            ["--model", "m", "--mode", "default", "--conversation", "c"]
        );
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("default")
        );
        // Choosing to ask nothing names the switch and no mode.
        assert!(apply_native_permission_mode(
            &mut launch,
            provider,
            "bypassPermissions"
        ));
        assert_eq!(
            launch.arguments,
            [
                "--model",
                "m",
                "--dangerously-skip-permissions",
                "--conversation",
                "c"
            ]
        );
        assert!(antigravity_bypasses(&launch));
        // Asking is again explicit, and the switch is gone.
        assert!(apply_native_permission_mode(
            &mut launch,
            provider,
            "default"
        ));
        assert!(!antigravity_bypasses(&launch));
        assert_eq!(
            launch.arguments,
            ["--model", "m", "--mode", "default", "--conversation", "c"]
        );
        // A mode that is not the default is its own explicit choice.
        assert!(apply_native_permission_mode(&mut launch, provider, "plan"));
        assert_eq!(
            launch.arguments,
            ["--model", "m", "--mode", "plan", "--conversation", "c"]
        );
        // The TUI takes the default mode through a settings override.
        let mut asking = recipe(&["--model", "m"]);
        assert!(apply_native_permission_mode(
            &mut asking,
            provider,
            "default"
        ));
        let native = Launch {
            provider,
            recipe: asking,
            session_id: Some("98608bab-5eb6-4cf5-8f9b-46019bf29df7".into()),
            draft_model: None,
        };
        let terminal = native.terminal_recipe_with_permission_mode(None).unwrap();
        assert!(
            !terminal
                .arguments
                .iter()
                .any(|argument| argument == "--mode")
        );
        let mut bypassing = recipe(&["--model", "m"]);
        assert!(apply_native_permission_mode(
            &mut bypassing,
            provider,
            "bypassPermissions"
        ));
        let native = Launch {
            recipe: bypassing,
            ..native
        };
        let terminal = native
            .terminal_recipe_with_permission_mode(Some("bypassPermissions"))
            .unwrap();
        assert!(antigravity_bypasses(&terminal), "{terminal:?}");
        assert!(native.resumes_in_terminal(&terminal));
        // Other agents have no such switch.
        assert!(!apply_native_permission_mode(
            &mut launch,
            Provider::Codex,
            "bypassPermissions"
        ));
    }

    #[test]
    fn antigravity_permission_rewrites_preserve_option_values_and_the_prompt() {
        use crate::agent::antigravity::BYPASS_SWITCH;
        let provider = Provider::Antigravity;
        let mut launch = recipe(&[
            "--log-file",
            BYPASS_SWITCH,
            "--agent",
            "--mode",
            "--",
            BYPASS_SWITCH,
        ]);
        assert!(!antigravity_bypasses(&launch));
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("default")
        );
        assert!(apply_native_permission_mode(
            &mut launch,
            provider,
            ANTIGRAVITY_BYPASS
        ));
        assert_eq!(
            launch.arguments,
            [
                "--log-file",
                BYPASS_SWITCH,
                "--agent",
                "--mode",
                BYPASS_SWITCH,
                "--",
                BYPASS_SWITCH
            ]
        );
        assert!(antigravity_bypasses(&launch));
        assert!(apply_native_permission_mode(&mut launch, provider, "plan"));
        assert_eq!(
            launch.arguments,
            [
                "--log-file",
                BYPASS_SWITCH,
                "--agent",
                "--mode",
                "--mode",
                "plan",
                "--",
                BYPASS_SWITCH
            ]
        );
        assert!(!antigravity_bypasses(&launch));
        assert_eq!(
            acp_permission_mode(&launch, provider).as_deref(),
            Some("plan")
        );
    }

    #[test]
    fn a_conversation_returned_to_its_terminal_in_any_mode_is_recognized() {
        use crate::agent::antigravity::{
            TERMINAL_REVIEW_SETTINGS, TERMINAL_STRICT_SETTINGS, terminal_permission_override,
        };

        let launch = Launch {
            provider: Provider::Antigravity,
            recipe: recipe(&["--mode", "plan", "--model", "m"]),
            session_id: Some("98608bab-5eb6-4cf5-8f9b-46019bf29df7".into()),
            draft_model: None,
        };
        for (mode, expected) in [
            (None, "plan"),
            (Some("default"), "default"),
            (Some("acceptEdits"), "acceptEdits"),
            (Some("plan"), "plan"),
            (Some("auto"), "auto"),
        ] {
            let terminal = launch.terminal_recipe_with_permission_mode(mode).unwrap();
            assert_eq!(
                Provider::Antigravity.resume_id(&terminal.arguments),
                launch.session_id.as_deref(),
                "{mode:?}"
            );
            assert_eq!(
                acp_permission_mode(&terminal, Provider::Antigravity).as_deref(),
                Some(expected),
            );
            assert!(launch.resumes_in_terminal(&terminal), "{mode:?}");
            let range = terminal_permission_override(&terminal.arguments).unwrap();
            assert_eq!(
                terminal.arguments[range.clone()],
                ["--settings", TERMINAL_REVIEW_SETTINGS]
            );
            let mut strict = terminal.clone();
            strict.arguments[range.end - 1] = TERMINAL_STRICT_SETTINGS.into();
            assert!(launch.resumes_in_terminal(&strict), "{mode:?}");

            if expected != "default" {
                let mut legacy = terminal;
                legacy.arguments.drain(range);
                assert!(launch.resumes_in_terminal(&legacy), "{mode:?}");
            }
        }
        assert!(!launch.resumes_in_terminal(&recipe(&["--model", "m"])));
    }
    #[test]
    fn an_antigravity_terminal_resume_keeps_ask_over_the_account_settings() {
        use crate::agent::antigravity::{TERMINAL_REVIEW_SETTINGS, TERMINAL_STRICT_SETTINGS};

        let launch = Launch {
            provider: Provider::Antigravity,
            recipe: recipe(&["--mode", "default", "--model", "m"]),
            session_id: Some("98608bab-5eb6-4cf5-8f9b-46019bf29df7".into()),
            draft_model: None,
        };
        for mode in [None, Some("provider-specific"), Some("default")] {
            let terminal = launch.terminal_recipe_with_permission_mode(mode).unwrap();
            assert_eq!(
                terminal.arguments,
                [
                    "--model",
                    "m",
                    "--settings",
                    TERMINAL_REVIEW_SETTINGS,
                    "--conversation",
                    launch.session_id.as_deref().unwrap()
                ]
            );
            assert!(launch.resumes_in_terminal(&terminal));
            let mut strict = terminal.clone();
            strict.arguments[3] = TERMINAL_STRICT_SETTINGS.into();
            assert!(launch.resumes_in_terminal(&strict));
            let mut permissive = terminal;
            permissive.arguments[3] =
                r#"{"agentMode":"","toolPermission":"always-proceed"}"#.into();
            assert!(!launch.resumes_in_terminal(&permissive));
        }

        let mut before_ask = launch.clone();
        before_ask.recipe.arguments = recipe(&["--dangerously-skip-permissions"]).arguments;
        let asking = before_ask
            .terminal_recipe_with_permission_mode(Some("default"))
            .unwrap();
        assert!(!antigravity_bypasses(&asking));
        assert!(before_ask.resumes_in_terminal(&asking));
    }

    #[test]
    fn changing_a_returned_antigravity_chats_mode_replaces_only_the_ask_override() {
        use crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS;

        let mut returned = recipe(&["--settings", TERMINAL_REVIEW_SETTINGS, "--model", "m"]);
        assert!(apply_native_permission_mode(
            &mut returned,
            Provider::Antigravity,
            "plan"
        ));
        assert_eq!(returned.arguments, ["--model", "m", "--mode", "plan"]);

        let mut custom = recipe(&["--settings", "/custom.json"]);
        assert!(
            apply_terminal_permission_mode(&mut custom, Provider::Antigravity, Some("default"))
                .is_err()
        );
        assert_eq!(custom.arguments, ["--settings", "/custom.json"]);
    }

    #[test]
    fn choosing_muses_default_pins_it_in_the_launch_recipe() {
        let mut launch = recipe(&["--approval-mode=never", "--disable-write"]);
        launch.program = "muse".into();
        assert!(apply_acp_permission_mode(
            &mut launch,
            Provider::Muse,
            "auto"
        ));
        assert_eq!(
            launch.arguments,
            ["--disable-write", "--approval-mode", "on-request"]
        );
    }

    #[test]
    fn muse_terminal_handoff_requires_a_representable_approval_mode() {
        let id = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
        let mut launch = Launch {
            provider: Provider::Muse,
            recipe: recipe(&["--approval-mode=dontAsk", "--disable-write", "--model", "m"]),
            session_id: Some(id.into()),
            draft_model: None,
        };
        launch.recipe.program = "/bin/muse-upstream".into();

        let mut bare = launch.clone();
        bare.recipe.arguments.clear();
        let terminal = bare
            .terminal_recipe_with_permission_mode(Some("manual"))
            .unwrap();
        assert_eq!(
            terminal.arguments,
            ["resume", id, "--approval-mode", "untrusted"]
        );
        assert!(bare.resumes_in_terminal(&terminal));

        let mut issued_by_older_daemon = terminal;
        issued_by_older_daemon.arguments = ["--approval-mode", "untrusted", "resume", id]
            .map(str::to_owned)
            .into();
        assert!(bare.resumes_in_terminal(&issued_by_older_daemon));

        for mode in [None, Some("dontAsk"), Some("denyUnmatched")] {
            let failure = launch
                .terminal_recipe_with_permission_mode(mode)
                .unwrap_err();
            assert!(failure.contains("no equivalent for Deny unmatched actions"));
        }
        // Native resume keeps its recorded mode. A terminal cannot use it.
        assert!(!launch.resumes_in_terminal(&launch.terminal_recipe().unwrap()));

        for (mode, approval) in [
            ("manual", "untrusted"),
            ("auto", "on-request"),
            ("bypassPermissions", "never"),
        ] {
            let terminal = launch
                .terminal_recipe_with_permission_mode(Some(mode))
                .unwrap();
            assert_eq!(terminal.program, launch.recipe.program);
            assert_eq!(
                terminal.arguments,
                [
                    "resume",
                    id,
                    "--disable-write",
                    "--model",
                    "m",
                    "--approval-mode",
                    approval
                ]
            );
            assert!(launch.resumes_in_terminal(&terminal));
        }
        let mut issued_by_older_daemon = launch.terminal_recipe().unwrap();
        issued_by_older_daemon.arguments = ["resume", id, "--disable-write", "--model", "m"]
            .map(str::to_owned)
            .into();
        assert!(launch.resumes_in_terminal(&issued_by_older_daemon));
        issued_by_older_daemon
            .arguments
            .push("--disable-shell".into());
        assert!(!launch.resumes_in_terminal(&issued_by_older_daemon));

        launch.recipe.arguments[0] = "--approval-mode=untrusted".into();
        let mut issued_by_older_daemon = launch.terminal_recipe().unwrap();
        assert!(apply_acp_permission_mode(
            &mut issued_by_older_daemon,
            Provider::Muse,
            "manual"
        ));
        assert!(launch.resumes_in_terminal(&issued_by_older_daemon));

        // The live policy can also be stricter than the original launch.
        launch.recipe.arguments[0] = "--approval-mode=never".into();
        assert!(
            launch
                .terminal_recipe_with_permission_mode(Some("dontAsk"))
                .is_err()
        );
        assert!(
            launch.terminal_recipe_with_permission_mode(None).is_ok(),
            "an existing terminal spelling is valid before the chat reports a mode"
        );

        launch
            .recipe
            .arguments
            .insert(0, "--approval-mode=dontAsk".into());
        let terminal = launch.terminal_recipe_with_permission_mode(None).unwrap();
        assert_eq!(
            terminal.arguments,
            [
                "resume",
                id,
                "--disable-write",
                "--model",
                "m",
                "--approval-mode",
                "never"
            ]
        );
    }
}

/// Local wall-clock time for a conversation stamp, as `14:32`.
///
/// A transcript is read while the work is happening, so the hour and minute
/// are what place an entry; the date would be noise in a conversation that
/// lasts an afternoon. `localtime_r` is used because the reader's own
/// timezone is the only one that answers "when did this happen", and the
/// daemon that writes a stamp runs on the same machine as the surface that
/// reads it.
pub fn clock_label(unix_ms: u64) -> String {
    let seconds = i64::try_from(unix_ms / 1000).unwrap_or(i64::MAX);
    local_time(seconds).map_or_else(String::new, |time| time.clock())
}

/// The reader's local calendar position of a unix time.
pub struct LocalTime {
    pub day_of_year: i32,
    /// Years since 1900, as `struct tm` counts them.
    pub year: i32,
    /// Days since Sunday.
    pub weekday: usize,
    /// Months since January.
    pub month: usize,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
}

impl LocalTime {
    /// The time of day, as `14:32`.
    pub fn clock(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }
}

/// Where `unix_seconds` falls on the reader's local calendar, or `None` for a
/// time the platform cannot represent.
pub fn local_time(unix_seconds: i64) -> Option<LocalTime> {
    let seconds = unix_seconds as libc::time_t;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` writes into the caller's `tm` and reads only the
    // time it is given, so it is sound for any `time_t` value.
    if unsafe { libc::localtime_r(&seconds, &mut parts) }.is_null() {
        return None;
    }
    Some(LocalTime {
        day_of_year: parts.tm_yday,
        year: parts.tm_year,
        weekday: parts.tm_wday.clamp(0, 6) as usize,
        month: parts.tm_mon.clamp(0, 11) as usize,
        day: parts.tm_mday,
        hour: parts.tm_hour,
        minute: parts.tm_min,
    })
}

/// Unix milliseconds now, or `None` from a clock set before the epoch.
///
/// The daemon stamps every item it observes with this, and the surface
/// measures how long a stretch of work has been running against it, so both
/// sides have to read the same clock: an elapsed time taken from a different
/// one would report the difference between two clocks rather than the time the
/// agent spent.
pub fn now_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Launch {
    pub provider: Provider,
    /// The original agent executable, launch options, working directory and environment.
    pub recipe: LaunchRecipe,
    /// An exact provider conversation identifier, never a latest-session selector.
    pub session_id: Option<String>,
    /// The model and effort chosen for an unstarted draft's first message, so
    /// that every window showing the draft shows and starts it on them. It
    /// applies only to the draft it was chosen in (see
    /// [`ChatDraftModel::applies_to`]) and never reaches the provider's
    /// process. Absent from an older record or peer, which kept the choice
    /// with the window, and from a started chat's launch. Boxed because it is
    /// rarely present and every launch carries the slot.
    #[serde(default)]
    pub draft_model: Option<Box<crate::model::ChatDraftModel>>,
}

/// As derived, except that a peer from before [`Launch::draft_model`] is sent
/// the fields it decodes. A saved launch without a choice is written as it
/// was before the field, so a record an older release digested, such as an
/// update's census, digests alike.
impl Serialize for Launch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let before =
            crate::terminal_ipc::encoding_before(crate::terminal_ipc::DRAFT_MODEL_IN_LAUNCH)
                || (serializer.is_human_readable() && self.draft_model.is_none());
        if !before {
            return Self::serialize(self, serializer);
        }
        #[derive(Serialize)]
        #[serde(rename = "Launch")]
        struct Before<'a> {
            provider: &'a Provider,
            recipe: &'a LaunchRecipe,
            session_id: &'a Option<String>,
        }
        Before {
            provider: &self.provider,
            recipe: &self.recipe,
            session_id: &self.session_id,
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a peer before [`Launch::draft_model`]
/// carries no draft choice.
impl<'de> Deserialize<'de> for Launch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::DRAFT_MODEL_IN_LAUNCH) {
            return Self::deserialize(deserializer);
        }
        #[derive(Deserialize)]
        #[serde(rename = "Launch")]
        struct Before {
            provider: Provider,
            recipe: LaunchRecipe,
            session_id: Option<String>,
        }
        let Before {
            provider,
            recipe,
            session_id,
        } = Before::deserialize(deserializer)?;
        Ok(Self {
            provider,
            recipe,
            session_id,
            draft_model: None,
        })
    }
}

impl Launch {
    /// Whether the Muse launch names an approval policy in its arguments.
    #[cfg(feature = "ui")]
    pub fn has_explicit_muse_approval_mode(&self) -> bool {
        self.provider == Provider::Muse
            && self.provider.acp().is_some_and(|acp| {
                named_acp_permission_modes(&self.recipe, acp)
                    .next()
                    .is_some()
            })
    }

    /// Claude's exact saved transcript remains readable after its working
    /// directory is removed, without starting a provider in another directory.
    pub fn needs_read_only_history(&self) -> bool {
        self.reads_history_once_gone()
            && matches!(std::fs::metadata(&self.recipe.working_directory), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    }

    /// Whether its saved transcript stays readable once its working directory
    /// is gone, wherever that directory was: on this computer, or on a
    /// device that reported it gone.
    pub fn reads_history_once_gone(&self) -> bool {
        self.provider == Provider::Claude
            && self
                .session_id
                .as_ref()
                .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
            && self.recipe.working_directory.is_absolute()
            && !self.recipe.working_directory.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
    }

    /// Resume with the last provider-confirmed policy, when the terminal
    /// can express it. The original launch only supplies an unreported mode.
    pub fn terminal_recipe_with_permission_mode(
        &self,
        mode: Option<&str>,
    ) -> Result<LaunchRecipe, &'static str> {
        let mut recipe = self.terminal_recipe().ok_or(
            "Cannot form a safe terminal resume command for this conversation's exact ID.",
        )?;
        apply_terminal_permission_mode(&mut recipe, self.provider, mode)?;
        Ok(recipe)
    }

    /// Whether `recipe` is a terminal this conversation may hand off to: its
    /// exact resume, either as launched or under one valid permission mode. The
    /// mode comes from the live session, which storage does not hold, so this
    /// cannot prove which mode was confirmed; it proves the recipe differs from
    /// the resume by nothing else.
    pub fn resumes_in_terminal(&self, recipe: &LaunchRecipe) -> bool {
        let mode = if self.provider.speaks_acp() {
            // An exact resume can leave its original mode unnamed.
            if self.terminal_recipe_with_permission_mode(None).as_ref() == Ok(recipe) {
                return true;
            }
            acp_permission_mode(recipe, self.provider)
        } else {
            match recipe.arguments.as_slice() {
                [.., flag, mode] if flag == "--permission-mode" => Some(mode.clone()),
                _ => None,
            }
        };
        let confirmed = self.terminal_recipe_with_permission_mode(mode.as_deref());
        if confirmed.as_ref() == Ok(recipe) {
            return true;
        }
        if self.provider == Provider::Antigravity {
            if let Some(range) =
                crate::agent::antigravity::terminal_permission_override(&recipe.arguments)
            {
                // The terminal worker keeps a strict home strict. Recognize the
                // observed process without reading mutable account settings here.
                let mut observed = recipe.clone();
                observed.arguments.splice(
                    range,
                    [
                        "--settings".into(),
                        crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS.into(),
                    ],
                );
                return confirmed.as_ref() == Ok(&observed);
            }
            // Older daemons issued exact receipts with only the non-default
            // mode option. Recognize those relationships in saved workspaces
            // while preparing the protected recipe for new handoffs.
            return mode.as_deref().is_some_and(|mode| {
                mode != "default"
                    && self.provider.permission_modes().contains(&mode)
                    && self.terminal_recipe().is_some_and(|mut legacy| {
                        if legacy != *recipe {
                            apply_acp_permission_mode(&mut legacy, self.provider, mode);
                        }
                        legacy == *recipe
                    })
            });
        }
        if self.provider != Provider::Muse {
            return false;
        }
        // Older daemons left on-request unnamed and placed a non-default
        // mode before a bare resume subcommand. Recognize exact receipts
        // already issued that way while emitting the corrected argv.
        if mode.as_deref() == Some("auto") {
            return self.terminal_recipe().is_some_and(|mut legacy| {
                let acp = self.provider.acp().expect("Muse has an ACP adapter");
                write_acp_permission_mode(&mut legacy, self.provider, acp, None);
                legacy == *recipe
            });
        }
        confirmed.is_ok_and(|mut legacy| {
            if legacy.arguments.len() != 4 {
                return false;
            }
            legacy.arguments.rotate_right(2);
            legacy == *recipe
        })
    }

    /// Return to the CLI using the current provider-confirmed identity, not a
    /// stale ID from the original argv before a native /clear or session switch.
    /// Native resumes also use this shape. To start a terminal from a chat,
    /// validate its approval mode with `terminal_recipe_with_permission_mode`.
    pub fn terminal_recipe(&self) -> Option<LaunchRecipe> {
        let id = self.session_id.as_deref()?;
        if id.len() != 36
            || uuid::Uuid::parse_str(id).is_err()
            || Provider::from_program(&self.recipe.program) != Some(self.provider)
        {
            return None;
        }
        let mut recipe = self.recipe.clone();
        let mut arguments = Vec::with_capacity(recipe.arguments.len() + 2);
        let mut original = recipe.arguments.iter();
        while let Some(argument) = original.next() {
            let (flag, inline) = argument
                .split_once('=')
                .map_or((argument.as_str(), None), |(flag, value)| {
                    (flag, Some(value))
                });
            if self.provider.is_identity_option(flag) {
                if inline.is_none() {
                    original.next()?;
                }
            } else {
                arguments.push(argument.clone());
                if inline.is_none()
                    && (self.provider.is_cwd_option(flag) || self.provider.is_value_option(flag))
                {
                    arguments.push(original.next()?.clone());
                }
            }
        }
        self.provider.append_resume(&mut arguments, id.into());
        recipe.arguments = arguments;
        crate::model::agent_recovery::resume_recipe(&recipe)
    }
}

pub fn apply_claude_permission_mode(recipe: &mut LaunchRecipe, mode: &str) -> bool {
    if !matches!(
        mode,
        "default" | "manual" | "auto" | "acceptEdits" | "plan" | "dontAsk" | "bypassPermissions"
    ) {
        return false;
    }
    clear_claude_permission_mode(recipe);
    recipe
        .arguments
        .extend(["--permission-mode".into(), mode.into()]);
    true
}

pub fn clear_claude_permission_mode(recipe: &mut LaunchRecipe) {
    recipe.environment.remove("CLAUDE_CODE_PERMISSION_MODE");
    let mut arguments = Vec::with_capacity(recipe.arguments.len());
    let mut original = std::mem::take(&mut recipe.arguments).into_iter();
    while let Some(argument) = original.next() {
        match argument.as_str() {
            "--permission-mode" => {
                original.next();
            }
            "--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions" => {}
            value if value.starts_with("--permission-mode=") => {}
            _ => arguments.push(argument),
        }
    }
    recipe.arguments = arguments;
}

/// Apply a native chat's mode to a terminal launch, or check the recorded
/// mode when the chat has yet to report one.
pub fn apply_terminal_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    mode: Option<&str>,
) -> Result<(), &'static str> {
    if provider == Provider::Muse {
        let acp = provider.acp().expect("Muse has an ACP adapter");
        let confirmed = mode.is_some();
        let Some(mode) = mode.or_else(|| named_acp_permission_modes(recipe, acp).last()) else {
            return Ok(());
        };
        let Some(meaning) = crate::agent::muse::approval_meaning(mode) else {
            return Err(
                "Muse's approval mode is unknown. Choose a supported mode in chat before switching to terminal.",
            );
        };
        let terminal = acp.own_mode(meaning);
        if terminal == "dontAsk" {
            return Err(
                "Muse's terminal has no equivalent for Deny unmatched actions. Change the permission mode in chat before switching to terminal.",
            );
        }
        // A confirmed mode must be explicit even when it is the default.
        // Muse can otherwise take its policy from configuration or switches.
        if confirmed || !named_acp_permission_modes(recipe, acp).eq([terminal]) {
            write_acp_permission_mode(recipe, provider, acp, Some(terminal));
        }
    } else if provider == Provider::Claude {
        if let Some(mode) = mode {
            apply_claude_permission_mode(recipe, mode);
        }
    } else if provider == Provider::Antigravity {
        apply_antigravity_terminal_permission_mode(recipe, mode)?;
    }
    Ok(())
}

fn apply_antigravity_terminal_permission_mode(
    recipe: &mut LaunchRecipe,
    mode: Option<&str>,
) -> Result<(), &'static str> {
    use crate::agent::antigravity::{
        TERMINAL_REVIEW_SETTINGS, is_terminal_permission_override, permission_insertion_index,
        remove_bypass_options, terminal_permission_override, terminal_settings_options,
    };

    let provider = Provider::Antigravity;
    let acp = provider.acp().expect("Antigravity has an ACP adapter");
    let chosen = mode
        .filter(|mode| *mode == ANTIGRAVITY_BYPASS || provider.permission_modes().contains(mode))
        .map(|mode| acp.own_mode(mode));
    let recorded = || {
        if antigravity_bypasses(recipe) {
            Some(ANTIGRAVITY_BYPASS)
        } else {
            let named = antigravity_mode(recipe)?;
            acp.modes
                .iter()
                .find_map(|(own, _)| (*own == named).then_some(*own))
        }
    };
    let Some(mode) = chosen.or_else(recorded) else {
        return Ok(());
    };
    if mode == ANTIGRAVITY_BYPASS {
        apply_native_permission_mode(recipe, provider, ANTIGRAVITY_BYPASS);
        return Ok(());
    }

    // Arbitrary session settings can override permissions and may refer to
    // an external file. Unlike the exact cagents setting, they cannot be
    // converted or silently replaced.
    if terminal_settings_options(&recipe.arguments)
        .any(|(_, value)| !value.is_some_and(is_terminal_permission_override))
    {
        return Err(
            "Antigravity's custom session settings cannot keep the chat's permission mode in a terminal. Remove the custom settings before switching.",
        );
    }
    let terminal_mode = (mode != acp.default_mode).then_some(mode);
    write_acp_permission_mode(recipe, provider, acp, terminal_mode);
    remove_bypass_options(&mut recipe.arguments);
    if terminal_permission_override(&recipe.arguments).is_none() {
        let position = permission_insertion_index(&recipe.arguments);
        recipe.arguments.splice(
            position..position,
            ["--settings".into(), TERMINAL_REVIEW_SETTINGS.into()],
        );
    }
    Ok(())
}

/// Names the cagents permission mode `meaning` on an ACP agent's terminal
/// command line, in the agent's own words, in place of any mode it named.
/// Returns whether `provider` serves ACP and has such a mode.
pub fn apply_acp_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    meaning: &str,
) -> bool {
    let Some(acp) = provider.acp() else {
        return false;
    };
    // Antigravity approves everything with a switch beside its modes, which
    // then name nothing the conversation does differently.
    if provider == Provider::Antigravity && meaning == ANTIGRAVITY_BYPASS {
        write_acp_permission_mode(recipe, provider, acp, None);
        if !antigravity_bypasses(recipe) {
            let at = crate::agent::antigravity::permission_insertion_index(&recipe.arguments);
            recipe
                .arguments
                .insert(at, crate::agent::antigravity::BYPASS_SWITCH.into());
        }
        return true;
    }
    let own = if provider == Provider::Muse {
        let Some(meaning) = crate::agent::muse::approval_meaning(meaning) else {
            return false;
        };
        acp.own_mode(meaning)
    } else {
        let own = acp.own_mode(meaning);
        if !acp.modes.iter().any(|(mode, _)| *mode == own) {
            return false;
        }
        own
    };
    // Muse accepts an explicit default, which pins the chosen policy over
    // configuration and switches. Antigravity's CLI requires it to be omitted.
    let mode = (provider == Provider::Muse || own != acp.default_mode).then_some(own);
    write_acp_permission_mode(recipe, provider, acp, mode);
    true
}

/// The cagents mode of Antigravity's `--dangerously-skip-permissions`.
pub const ANTIGRAVITY_BYPASS: &str = "bypassPermissions";

/// Apply the mode a person chose for a native conversation, or one it last
/// confirmed, so that nothing else decides it. This is
/// [`apply_acp_permission_mode`], except that Antigravity's default is named
/// (`--mode default`, which only its ACP server takes) rather than left out:
/// a launch that names nothing follows the person's Antigravity settings, as
/// its terminal does, which could say to ask nothing. A mode other than
/// bypass also drops the switch, which a mode does not override.
pub fn apply_native_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    meaning: &str,
) -> bool {
    if !apply_acp_permission_mode(recipe, provider, meaning) {
        return false;
    }
    if provider == Provider::Antigravity {
        crate::agent::antigravity::remove_terminal_permission_overrides(&mut recipe.arguments);
    }
    if provider == Provider::Antigravity && meaning != ANTIGRAVITY_BYPASS {
        crate::agent::antigravity::remove_bypass_options(&mut recipe.arguments);
        if let Some(acp) = provider.acp()
            && antigravity_mode(recipe).is_none()
        {
            write_acp_permission_mode(recipe, provider, acp, Some(acp.default_mode));
        }
    }
    true
}

fn write_acp_permission_mode(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    acp: crate::agent::Acp,
    mode: Option<&str>,
) {
    if provider == Provider::Antigravity {
        use crate::agent::antigravity::{mode_options, permission_insertion_index};
        let ranges = mode_options(&recipe.arguments)
            .map(|(range, _)| range)
            .collect::<Vec<_>>();
        for range in ranges.into_iter().rev() {
            recipe.arguments.drain(range);
        }
        if let Some(mode) = mode {
            let at = permission_insertion_index(&recipe.arguments);
            recipe
                .arguments
                .splice(at..at, [acp.mode_option.into(), mode.into()]);
        }
        return;
    }
    let mut arguments = Vec::with_capacity(recipe.arguments.len() + 2);
    let mut original = std::mem::take(&mut recipe.arguments).into_iter();
    let inline = format!("{}=", acp.mode_option);
    while let Some(argument) = original.next() {
        if argument == acp.mode_option {
            original.next();
        } else if !argument.starts_with(&inline) {
            arguments.push(argument);
        }
    }
    // Keep the provider's selector at the end when its CLI expects it there.
    // Muse places the resume subcommand and ID before its options.
    if let Some(mode) = mode {
        let at = match arguments.as_slice() {
            [.., flag, _]
                if !provider.resume_precedes_options() && flag == provider.resume_flag() =>
            {
                arguments.len() - 2
            }
            _ => arguments.len(),
        };
        arguments.splice(at..at, [acp.mode_option.into(), mode.into()]);
    }
    recipe.arguments = arguments;
}

/// The cagents permission mode an ACP agent's terminal command line starts
/// it in, for a provider that serves ACP.
pub fn acp_permission_mode(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    let acp = provider.acp()?;
    let mode = if provider == Provider::Antigravity {
        if antigravity_bypasses(recipe) {
            return Some(ANTIGRAVITY_BYPASS.to_owned());
        }
        antigravity_mode(recipe)
    } else {
        named_acp_permission_modes(recipe, acp).last()
    }
    .unwrap_or(acp.default_mode);
    Some(acp.mode_meaning(mode).to_owned())
}

fn antigravity_mode(recipe: &LaunchRecipe) -> Option<&str> {
    crate::agent::antigravity::mode_options(&recipe.arguments)
        .filter_map(|(_, value)| value)
        .last()
}

fn named_acp_permission_modes(
    recipe: &LaunchRecipe,
    acp: crate::agent::Acp,
) -> impl Iterator<Item = &str> {
    let inline = format!("{}=", acp.mode_option);
    let mut arguments = recipe.arguments.iter();
    std::iter::from_fn(move || {
        while let Some(argument) = arguments.next() {
            if argument == acp.mode_option {
                return arguments.next().map(String::as_str);
            }
            if let Some(mode) = argument.strip_prefix(&inline) {
                return Some(mode);
            }
        }
        None
    })
}

/// What a card is asking the daemon to do with a conversation.
///
/// The distinction is not "spawn or attach": a saved card cannot know which of
/// those is possible, because only the daemon's live proof says whether the
/// incarnation that hosted the conversation is still running. The card states
/// its intent and the connection works out how to honour it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Begin this launch. A conversation the launch names by id is resumed by
    /// the provider's own argv rather than by attaching to a daemon writer.
    Start,
    /// Mount the selected saved transcript without launching its provider.
    OpenHistory,
    /// Retry an exact, explicitly requested named launch. Resolve any existing
    /// owner first so a lost start reply cannot create a second provider.
    RetryStart,
    /// Put a saved card back on the conversation it was showing, by whichever
    /// route the live daemon still supports.
    Restore,
    /// Reattach a recovered pane only to an existing daemon-owned chat or its
    /// exact retained history. Failure never prepares or starts a provider.
    RestoreExisting,
    /// Start a new provider on the conversation of a card whose provider
    /// exited, in place of the ended actor the daemon still holds. The daemon
    /// retires that actor and proves it gone before the successor starts, and
    /// nothing it held is resubmitted.
    Resume,
}

/// A conversation that could not be put on screen, and the one thing left that
/// would recover it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailure {
    /// The provider's, the adapter's or the daemon's own words. A card renders
    /// this verbatim, because a summary of a failure the reader has to act on
    /// is worth less than the sentence that named it.
    pub message: String,
    pub recovery: Recovery,
}

/// What the reader can still do about a conversation that did not come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The account is unavailable. For an unlisted managed account, the
    /// daemon reports whether its home can be checked for restoration.
    Account(Option<crate::terminal_ipc::RemovedAccount>),
    /// Running the same start again is a real next step, because what refused
    /// it - a stopped daemon, a busy writer, a provider that failed to launch -
    /// can succeed on the next attempt.
    Retry,
    /// The daemon was finishing another operation and refused this start
    /// before admitting it ([`crate::terminal_ipc::DAEMON_BUSY`]). Unlike
    /// [`Self::Retry`], this proves the request changed nothing: the card
    /// keeps whatever it held, including a live conversation an account
    /// switch was about to move, and the same request may be sent again.
    Busy,
    /// The daemon took the connection but did not answer its handshake in
    /// time, so nothing was asked of it. As with [`Self::Busy`], the request
    /// changed nothing and may be sent again, but nothing says the daemon is
    /// finishing another operation: it may be hung.
    Unresponsive,
    /// An account switch could not reach a daemon to ask anything of it: the
    /// socket could not be found or connected, the connection closed before
    /// its handshake, or the daemon speaks another protocol. Nothing was
    /// requested, so the conversation it would have moved is untouched.
    /// An attach-only restore that reached no daemon says so too: what it
    /// waits on is the daemon, or the device that hosts it.
    Unreached,
    /// An attach-only restore reached the device, but no cagents daemon runs
    /// there, as after the device restarted or was updated. Nothing was
    /// started, and attaching again can only find the same: the daemon has
    /// to be started, which only the reader's own Reconnect does.
    DaemonStopped,
    /// The daemon refused an account switch, or the client gave it up before
    /// asking, for the reason the message gives, before anything changed
    /// ([`crate::terminal_ipc::ProtocolErrorCode::NotAdmitted`]). As with
    /// [`Self::Busy`], the conversation it would have moved is untouched.
    NotAdmitted,
    /// The original actor stopped before account history publication failed.
    /// Its exact conversation can be resumed without sending the draft.
    AccountSwitchSourceClosed,
    /// Terminal handoff closed the source, which can be resumed explicitly.
    TerminalHandoffSourceClosed,
    /// The daemon refused this start and reported that repeating it cannot help.
    /// Keep the saved conversation and diagnostic without offering a retry.
    Blocked,
    /// A [`Self::Blocked`] refusal that a restart of this computer lifts: the
    /// daemon cannot prove that an earlier process of this boot no longer
    /// holds the conversation, and a new boot proves every such process gone.
    /// Nothing reopens it before then, so it is offered no retry either.
    AfterRestart,
    /// The daemon has no free resident chat slots. Retrying preserves this
    /// conversation; capacity must become available before it can start.
    Capacity,
    /// The saved conversation cannot be reached by any retry. Only a new
    /// conversation in the same place is left, and the reader has to ask for
    /// it rather than find one started on their behalf.
    ///
    /// Asking for it destroys nothing. A provider keeps one conversation per
    /// file, named after its own identifier, and a new conversation takes a
    /// new identifier and therefore a new file; the session directory is a
    /// multi-conversation store that every native card of the same provider
    /// already shares. What the reader gives up is this card's pointer to the
    /// old conversation, because no surface re-opens a conversation by
    /// identifier afterwards except the Codex binding panel. So a card
    /// offering this says the old conversation isn't deleted and that it will
    /// stop being the way back to it, rather than implying either a deletion
    /// or a round trip that is not there.
    Fresh,
    /// The daemon is still restoring the conversations an update carried
    /// over, or holds that restore for recovery
    /// ([`STARTUP_RECOVERY_REFUSAL`]), and refused this before starting
    /// anything. Nothing about this conversation is wrong: the same request
    /// is admitted once the daemon's startup recovery has finished, which the
    /// client learns by asking the daemon's startup state.
    UpdateRecovery,
    /// The update's restore restarted this conversation, the restart failed,
    /// and the daemon stopped it again ([`UPDATE_RESTART_STOPPED`]). Nothing of
    /// it runs and nothing was resent. Attaching to it again, which is all a
    /// restore does, only meets the same refusal; an explicit start of the
    /// saved conversation reopens it, and the reader has to ask for that.
    UpdateStopped,
    /// The daemon that hosted the saved conversation is gone. The reader can
    /// ask to reopen it after checking for an exact current owner.
    DaemonLost,
}

impl Recovery {
    /// Whether repeating the same start cannot help until something outside
    /// this card changes.
    pub fn is_blocked(self) -> bool {
        matches!(
            self,
            Self::Blocked
                | Self::AfterRestart
                | Self::UpdateRecovery
                | Self::UpdateStopped
                | Self::DaemonLost
        )
    }
}

/// The daemon's refusal of a retained Claude conversation whose earlier
/// process ended without recording its close. Only a later boot proves that
/// process gone.
pub const UNPROVEN_OWNER_REFUSAL: &str = "This conversation's earlier Claude process ended without recording its close, and cagents cannot prove that nothing else still holds the conversation, so nothing was started in its place. It can be reopened after you restart this computer.";

/// How the daemon's refusal begins for a conversation whose restart after an
/// update failed and was stopped again. Nothing of it runs and nothing was
/// resent, so an ordinary start of its saved conversation reopens it.
pub const UPDATE_RESTART_STOPPED: &str =
    "This conversation could not be restarted after the update";

/// The daemon's full refusal for [`UPDATE_RESTART_STOPPED`], naming the
/// provider's own reason.
pub fn update_restart_stopped(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    format!("{UPDATE_RESTART_STOPPED}. {reason}. It isn't running, and nothing was resent.")
}

/// How the daemon's refusal under startup recovery's hold on original
/// ownership begins.
pub const STARTUP_RECOVERY_REFUSAL: &str = "Startup recovery retained original ownership";

impl StartFailure {
    pub fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recovery: Recovery::Retry,
        }
    }
    pub fn fresh(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recovery: Recovery::Fresh,
        }
    }
}

/// Every bare string error on the start path is a condition that can pass, so
/// `?` classifies one as retryable without each call site saying so.
impl From<String> for StartFailure {
    fn from(message: String) -> Self {
        Self::retry(message)
    }
}

impl From<&str> for StartFailure {
    fn from(message: &str) -> Self {
        Self::retry(message)
    }
}

/// A conversation on a device that isn't connected to the window waits on
/// that device. Nothing was asked of any daemon.
impl From<crate::device::DeviceUnavailable> for StartFailure {
    fn from(unavailable: crate::device::DeviceUnavailable) -> Self {
        Self {
            message: unavailable.to_string(),
            recovery: Recovery::Unreached,
        }
    }
}

/// A cagents-owned immutable image identity. The UUID receipt is authority;
/// the device-wide number is only its stable, human-readable label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageReference {
    pub id: uuid::Uuid,
    pub number: u64,
    pub device: uuid::Uuid,
    pub name: String,
    pub sha256: String,
    pub extension: String,
}

impl ImageReference {
    pub fn label(&self) -> String {
        format!("Image {}", self.number)
    }

    pub fn token(&self) -> String {
        format!("[{}]", self.label())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.id.is_nil() || self.device.is_nil() || self.number == 0 {
            return Err("The image reference has no valid identity.".into());
        }
        if !matches!(self.extension.as_str(), "png" | "jpg" | "gif" | "webp")
            || self.name.len() > 256
            || self.name.chars().any(char::is_control)
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err("The image reference metadata is invalid.".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub path: std::path::PathBuf,
    /// Absent on files the person chose that are not images, which a draft
    /// keeps by path, and on legacy provider files such as images a provider
    /// names by a path cagents does not own. Legacy text that happens to say
    /// `[Image N]` never manufactures an image reference.
    #[serde(default)]
    pub reference: Option<ImageReference>,
}

impl Attachment {
    pub fn file(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            reference: None,
        }
    }

    pub fn label(&self) -> String {
        self.reference
            .as_ref()
            .map(ImageReference::label)
            .unwrap_or_else(|| {
                self.path
                    .file_name()
                    .unwrap_or(self.path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
    }
}

pub mod attachment_assets;

/// The file extensions every provider's image input recognises.
pub const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

const MIB: u64 = 1024 * 1024;

/// What a provider's native transport takes as an attachment.
///
/// The provider drivers enforce these when a prompt is sent. The composer
/// checks a dropped file against them before attaching it, so a file the
/// provider would refuse becomes its path in the draft rather than an error
/// waiting at send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentRules {
    /// Whether the provider takes images and nothing else.
    pub images_only: bool,
    /// The most attachments one prompt may carry, if there is a limit.
    pub max_count: Option<usize>,
    /// The largest image the provider takes.
    pub max_image_bytes: u64,
    /// The largest file of any other kind the provider takes, if it limits
    /// them.
    pub max_file_bytes: Option<u64>,
}

impl AttachmentRules {
    pub const fn for_provider(provider: Provider) -> Self {
        match provider {
            Provider::Claude => Self {
                images_only: false,
                max_count: Some(8),
                max_image_bytes: 5 * MIB,
                max_file_bytes: Some(20 * MIB),
            },
            // Codex is given the image's path and reads it itself.
            Provider::Codex => Self {
                images_only: true,
                max_count: None,
                max_image_bytes: u64::MAX,
                max_file_bytes: None,
            },
            // OMP sends images inline and names any other file in the prompt.
            Provider::Omp => Self {
                images_only: false,
                max_count: None,
                max_image_bytes: 16 * MIB,
                max_file_bytes: None,
            },
            // An ACP agent is sent an image inline, when it says it reads
            // them, and is pointed at any other file, which it reads itself.
            Provider::Antigravity | Provider::Muse => Self {
                images_only: false,
                max_count: None,
                max_image_bytes: ACP_MAX_IMAGE_BYTES,
                max_file_bytes: None,
            },
        }
    }

    /// The size of a file the provider would take as an attachment, as far
    /// as its name and metadata tell. Reads the local filesystem.
    pub fn accepted_size(&self, path: &std::path::Path) -> Option<u64> {
        // Every driver passes or prints the path as text somewhere.
        path.to_str()?;
        let image = is_image_path(path);
        if self.images_only && !image {
            return None;
        }
        let metadata = std::fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let size = metadata.len();
        let fits = if image {
            size <= self.max_image_bytes
        } else {
            self.max_file_bytes.is_none_or(|limit| size <= limit)
        };
        fits.then_some(size)
    }
}

/// Whether `path` names an image by its extension.
pub fn is_image_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|image| extension.eq_ignore_ascii_case(image))
        })
}

/// The largest image an ACP prompt carries inline.
pub const ACP_MAX_IMAGE_BYTES: u64 = 16 * MIB;

/// A provider's [`Event::Status`] detail while its turn waits only on
/// commands the agent left running in the background, having said all it
/// will until they finish. The turn is still open, and a message sent now
/// waits for it.
pub const WAITING_ON_BACKGROUND_WORK: &str = "Waiting on background work";

/// Inline tool images are spooled to private files before entering a snapshot.
pub const MAX_INLINE_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_INLINE_IMAGE_URL_BYTES: usize = (MAX_INLINE_IMAGE_BYTES.div_ceil(3) * 4) + 128;

/// Whether `path` names an inline image the host's transcript store decoded
/// into a conversation's private cache (`chat-<uuid>/image-<sha256>.<ext>`).
/// Such a file lives only as long as that cache, so it is no path to hand to
/// anyone else.
#[cfg(any(
    feature = "ui",
    all(any(test, feature = "test-support"), feature = "host")
))]
pub fn is_cached_inline_image(path: &std::path::Path) -> bool {
    let name = |part: Option<&std::ffi::OsStr>, prefix: &str| {
        part.and_then(|part| part.to_str())
            .and_then(|part| part.strip_prefix(prefix))
            .map(str::to_owned)
    };
    let image = name(path.file_name(), "image-").is_some_and(|name| {
        name.split_once('.').is_some_and(|(digest, extension)| {
            digest.len() == 64
                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                && matches!(extension, "png" | "jpg" | "webp" | "gif")
        })
    });
    image
        && name(path.parent().and_then(|parent| parent.file_name()), "chat-")
            .is_some_and(|id| uuid::Uuid::parse_str(&id).is_ok())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: crate::model::TerminalId,
    pub launch: Launch,
    pub proof: Option<crate::model::HostSessionProof>,
    /// Original terminal identity for an explicit return to the CLI view.
    /// Boxed because it is rarely present and would otherwise more than double
    /// every session, and every enum that carries one.
    #[serde(default)]
    pub terminal: Option<Box<crate::model::TerminalSession>>,
    /// Daemon-issued allocation evidence, independent of the reader's TMPDIR.
    #[serde(default)]
    pub owned_codex_listener: Option<OwnedCodexListener>,
    /// Promoted only after the private owner acknowledges a verified server
    /// and exact conversation. A durable source may never silently relaunch.
    #[serde(default)]
    pub native_continuity: NativeContinuity,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeContinuity {
    #[default]
    ReconnectOnly,
    Durable {
        provider_version: String,
    },
    /// The exact Claude reducer, Store and pipes remain in an authenticated
    /// helper, including before the provider reports a conversation ID.
    RetainedClaudeActor {
        protocol: u32,
    },
}

impl NativeContinuity {
    pub fn retains_provider(&self) -> bool {
        matches!(
            self,
            Self::Durable { .. } | Self::RetainedClaudeActor { .. }
        )
    }
}

impl Session {
    /// A holder or listener outside the daemon's actors can answer a close of
    /// this session. Anything else has only a lost actor, which proves nothing.
    pub fn closes_without_hosted_actor(&self) -> bool {
        self.owned_codex_listener.is_some()
            || matches!(self.native_continuity, NativeContinuity::Durable { .. })
    }
}

/// Account recovery changes only account selection. It never changes the
/// provider, conversation, executable, working directory, or launch options.
/// Runtime identities and daemon-allocated listener paths may be refreshed.
pub fn is_account_recovery(source: &Session, replacement: &Session) -> bool {
    if source.id == replacement.id
        || source.launch.session_id.is_none()
        || source.launch.session_id != replacement.launch.session_id
        || source.launch.provider != replacement.launch.provider
        || replacement.terminal.is_some()
    {
        return false;
    }
    let names = crate::account::credential_overrides(source.launch.provider);
    if replacement
        .launch
        .recipe
        .environment
        .keys()
        .any(|name| names.contains(&name.as_str()))
    {
        return false;
    }
    let mut original = source.clone();
    let mut candidate = replacement.clone();
    original.reset_owned_codex_listener();
    candidate.reset_owned_codex_listener();
    let original = &mut original.launch.recipe;
    let candidate = &mut candidate.launch.recipe;
    if source.launch.provider == Provider::Antigravity {
        use crate::agent::antigravity::{bind_home, selected_home};

        let (Ok(old_home), Ok(new_home)) = (
            selected_home(&original.arguments),
            selected_home(&candidate.arguments),
        ) else {
            return false;
        };
        if old_home == new_home
            || bind_home(&mut original.arguments, None).is_err()
            || bind_home(&mut candidate.arguments, None).is_err()
        {
            return false;
        }
    } else if let Some(home) = crate::account::home_variable(source.launch.provider) {
        if original.environment.get(home) == candidate.environment.get(home) {
            return false;
        }
        for recipe in [&mut *original, &mut *candidate] {
            recipe.environment.remove(home);
            // The system Claude login binds its home by leaving it unset.
            recipe.unset_environment.remove(home);
        }
    } else {
        return false;
    }
    for recipe in [&mut *original, &mut *candidate] {
        recipe
            .environment
            .retain(|name, _| !names.contains(&name.as_str()));
        recipe
            .unset_environment
            .retain(|name| !names.contains(&name.as_str()));
    }
    original == candidate
}

/// The narrow descriptor change an authenticated daemon upgrade may commit.
/// This predicate is not provenance: callers must also have resolved the exact
/// source through ResolveUpgradeChat and attached its confirmed replacement.
pub fn is_upgrade_recovery(source: &Session, replacement: &Session) -> bool {
    if source.id != replacement.id
        || source.proof == replacement.proof
        || !replacement
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
    {
        return false;
    }
    if crate::upgrade::floor::load()
        .is_ok_and(|ledger| ledger.history_replacement(source, replacement))
    {
        return true;
    }
    let Some((old, new)) = source.proof.as_ref().zip(replacement.proof.as_ref()) else {
        return false;
    };
    let unnamed_retained = source.has_unnamed_retained_claude_actor()
        && replacement.has_unnamed_retained_claude_actor();
    if !old.is_complete()
        || !new.is_complete()
        || old == new
        || source.id != replacement.id
        || source.launch.provider != replacement.launch.provider
        || source.launch.session_id != replacement.launch.session_id
        || (matches!(
            source.native_continuity,
            NativeContinuity::RetainedClaudeActor { .. }
        ) && old.boot_id != new.boot_id)
        || !upgrade_recipe_matches(source, replacement)
        || source.owned_codex_listener != replacement.owned_codex_listener
        || (source.native_continuity != replacement.native_continuity
            && !matches!(source.native_continuity, NativeContinuity::ReconnectOnly))
        || !replacement.has_valid_native_continuity()
        || (!unnamed_retained
            && !source
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && id.len() <= 1024))
        || (!unnamed_retained
            && !replacement
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && id.len() <= 1024))
    {
        return false;
    }
    match (&source.terminal, &replacement.terminal) {
        (None, None) => true,
        (Some(old), Some(new)) if old.id == source.id && new.id == replacement.id => {
            let mut normalized = new.clone();
            normalized.continuity = old.continuity.clone();
            &normalized == old
        }
        _ => false,
    }
}

/// Whether `successor` is exactly the daemon's prepared resume of the stranded
/// retained Claude card `source`: the same conversation, launch and account
/// under a new allocation with no ownership proof yet. This shape is
/// no authority by itself; only an authenticated `ChatPrepareResume` answer on
/// the same daemon stream may produce one.
pub fn is_retained_resume_successor(source: &Session, successor: &Session) -> bool {
    // Only a named source can be an upgrade's resume source; check that
    // before reading the ledger from disk.
    if source.launch.session_id.is_some()
        && crate::upgrade::floor::load().is_ok_and(|ledger| ledger.resume_source(source).is_some())
    {
        let mut expected = source.clone();
        expected.reset_owned_codex_listener();
        expected.id = successor.id;
        expected.proof = None;
        expected.terminal = None;
        return source.id != successor.id && expected == *successor;
    }
    let valid = |id: &String| uuid::Uuid::parse_str(id).is_ok();
    // A pane whose actor never reported its conversation resumes the one the
    // daemon proved that actor confirmed, or, when it confirmed none, starts
    // one: either way nothing else of its launch changes.
    let launch = if source.has_unnamed_retained_claude_actor()
        && successor.launch.session_id.as_ref().is_none_or(valid)
    {
        Launch {
            session_id: None,
            ..successor.launch.clone()
        }
    } else {
        successor.launch.clone()
    };
    matches!(
        source.native_continuity,
        NativeContinuity::RetainedClaudeActor { protocol: 2 }
    ) && source.has_valid_native_continuity()
        && source.launch.provider == Provider::Claude
        && (source.launch.session_id.as_ref().is_some_and(valid)
            || source.has_unnamed_retained_claude_actor())
        && successor.id != source.id
        && launch == source.launch
        && successor.proof.is_none()
        && successor.terminal.is_none()
        && successor.owned_codex_listener.is_none()
        && successor.native_continuity == NativeContinuity::ReconnectOnly
}

/// Whether `started` is the daemon's started form of a prepared resume
/// successor of `source`: started under a complete ownership proof, on the
/// exact saved conversation, with only the continuity it learned on install.
pub fn is_retained_resume_commit(source: &Session, started: &Session) -> bool {
    let mut prepared = started.clone();
    prepared.proof = None;
    prepared.native_continuity = NativeContinuity::ReconnectOnly;
    is_retained_resume_successor(source, &prepared)
        && started
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
        && started.has_valid_native_continuity()
}

/// Whether `prepared` is an answer the daemon's resume preparation may give
/// for `source`: the source itself, when a live owner keeps it or a shared
/// Codex server may already serve it; the reconnect-only successor of an
/// ended retained Claude actor; or a durable conversation under a new
/// allocation with nothing changed but how it reaches its provider.
/// Shape validation only: it grants no provider ownership, and the start
/// that follows still runs the daemon's normal admission.
pub fn is_prepared_resume(source: &Session, prepared: &Session) -> bool {
    if source == prepared || is_retained_resume_successor(source, prepared) {
        return true;
    }
    if !source.has_valid_native_continuity()
        || source.launch.session_id.is_none()
        || prepared.id == source.id
    {
        return false;
    }
    let mut expected = source.clone();
    expected.reset_owned_codex_listener();
    expected.id = prepared.id;
    expected.proof = None;
    expected.terminal = None;
    &expected == prepared
}

/// Whether `session` is a Claude resume successor the daemon prepared but that
/// never started: it names its conversation, yet no host has proved it ran.
/// It must be prepared again rather than started in place, since preparing is
/// what refuses while an earlier process may still write that conversation,
/// and what keeps the lineage, and the agent, it was prepared to take over.
pub fn is_unstarted_resume_successor(session: &Session) -> bool {
    session.launch.provider == Provider::Claude
        && session.native_continuity == NativeContinuity::ReconnectOnly
        && session.proof.is_none()
        && session.terminal.is_none()
        && session.launch.session_id.is_some()
}

/// The opaque conversation ID accepted by ACP's session/load.
pub fn valid_acp_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.contains(char::is_control)
}

/// An identity-only projection: `replacement` is `source` with nothing changed
/// but the conversation ID and native continuity its provider confirmed.
/// Callers must authenticate the exact source lineage before updating an
/// agent or pane.
pub fn is_confirmed_identity_update(source: &Session, replacement: &Session) -> bool {
    let Some(id) = replacement.launch.session_id.as_deref() else {
        return false;
    };
    let learns = match source.launch.provider {
        Provider::Claude => {
            uuid::Uuid::parse_str(id).is_ok()
                && matches!(
                    source.native_continuity,
                    NativeContinuity::RetainedClaudeActor { protocol: 2 }
                )
        }
        // Only a thread on its own listener belongs to this hosted chat.
        Provider::Codex => {
            uuid::Uuid::parse_str(id).is_ok()
                && source.launch.session_id.is_none()
                && source.owns_codex_listener()
                && source.native_continuity == NativeContinuity::ReconnectOnly
        }
        // An ACP connection serves one conversation for its entire lifetime.
        Provider::Antigravity | Provider::Muse => {
            valid_acp_session_id(id)
                && source.launch.session_id.is_none()
                && source.owned_codex_listener.is_none()
                && source.native_continuity == NativeContinuity::ReconnectOnly
        }
        Provider::Omp => false,
    };
    if !learns
        || !source.has_valid_native_continuity()
        || !replacement.has_valid_native_continuity()
        || !source
            .proof
            .as_ref()
            .is_some_and(|proof| proof.is_complete())
    {
        return false;
    }
    let mut projected = source.clone();
    projected.launch.session_id = replacement.launch.session_id.clone();
    if source.launch.provider == Provider::Codex
        && matches!(
            replacement.native_continuity,
            NativeContinuity::Durable { .. }
        )
    {
        projected.native_continuity = replacement.native_continuity.clone();
    }
    projected == *replacement
}

/// First identity for a daemon-owned Codex thread or an ACP conversation.
/// Their adapters keep the same conversation throughout each actor's lifetime,
/// so a stale copy without an ID can safely learn it from the saved copy.
pub fn is_first_stable_identity_update(source: &Session, replacement: &Session) -> bool {
    matches!(
        source.launch.provider,
        Provider::Codex | Provider::Antigravity | Provider::Muse
    ) && is_confirmed_identity_update(source, replacement)
}

/// A formerly hosted pane may never have observed its first provider identity.
/// This narrow transition is usable only after authenticated upgrade resolution,
/// exact attachment and snapshot confirmation, followed by a writer receipt.
/// It does not authorize an ordinary snapshot to change saved ownership.
pub fn is_upgrade_identity_learning(source: &Session, replacement: &Session) -> bool {
    if source.launch.session_id.is_some()
        || (matches!(
            replacement.native_continuity,
            NativeContinuity::RetainedClaudeActor { .. }
        ) && !source.has_unnamed_retained_claude_actor())
        || source.launch.recipe != replacement.launch.recipe
        || !source.has_valid_native_continuity()
        || source.owned_codex_listener.is_some() && !source.owns_codex_listener()
        || source
            .proof
            .as_ref()
            .zip(replacement.proof.as_ref())
            .is_none_or(|(old, new)| old.boot_id != new.boot_id)
        || source.terminal.as_ref().is_some_and(|terminal| {
            terminal.continuity.live_proof().as_ref() != source.proof.as_ref()
        })
        || replacement.terminal.as_ref().is_some_and(|terminal| {
            terminal.continuity.live_proof().as_ref() != replacement.proof.as_ref()
        })
    {
        return false;
    }
    let Some(identity) = replacement
        .launch
        .session_id
        .as_ref()
        .filter(|id| !id.is_empty() && id.len() <= 1024)
    else {
        return false;
    };
    let mut confirmed = source.clone();
    confirmed.launch.session_id = Some(identity.clone());
    is_upgrade_recovery(&confirmed, replacement)
}

/// A retained Codex holder may have issued the same confirmed thread with an
/// explicit resume prefix after its original fresh-thread descriptor. Only
/// that prefix can change; the endpoint and all execution settings stay exact.
fn upgrade_recipe_matches(source: &Session, replacement: &Session) -> bool {
    if source.launch.recipe == replacement.launch.recipe {
        return true;
    }
    if source.launch.provider != Provider::Codex
        || source.launch.session_id != replacement.launch.session_id
        || !matches!(source.native_continuity, NativeContinuity::Durable { .. })
        || !source.owns_codex_listener()
        || !replacement.owns_codex_listener()
        || source
            .launch
            .recipe
            .arguments
            .iter()
            .any(|argument| argument == "resume")
    {
        return false;
    }
    let mut normalized = replacement.launch.recipe.clone();
    let Some(conversation) = replacement.launch.session_id.as_ref() else {
        return false;
    };
    let arguments = &normalized.arguments;
    if arguments.first().map(String::as_str) != Some("resume")
        || arguments.get(1) != Some(conversation)
    {
        return false;
    }
    normalized.arguments.drain(..2);
    normalized == source.launch.recipe
}

/// The exact endpoint a daemon allocated for one native Codex conversation.
/// The allocator remains unchanged when the current host proof rotates.
/// This is durable provenance, not authority for an arbitrary client to claim
/// a socket: the daemon also checks its retained/checkpointed state or its exact
/// allocation namespace before acting on client-supplied evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedCodexListener {
    pub socket: std::path::PathBuf,
    pub allocator: crate::model::HostSessionProof,
}

impl OwnedCodexListener {
    pub fn matches(&self, id: crate::model::TerminalId, recipe: &LaunchRecipe) -> bool {
        use std::path::Component;
        self.allocator.is_complete()
            && self.socket.is_absolute()
            && self
                .socket
                .components()
                .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
            && self
                .socket
                .file_name()
                .is_some_and(|name| name == "control.sock")
            && self
                .socket
                .parent()
                .and_then(std::path::Path::file_name)
                .is_some_and(|name| name == format!("cagents-codex-{id}").as_str())
            && codex_remote_argument(&recipe.arguments)
                .is_some_and(|(_, remote)| remote == format!("unix://{}", self.socket.display()))
    }
}

/// Index and value of the first remote argument, in either CLI spelling.
fn codex_remote_argument(arguments: &[String]) -> Option<(usize, &str)> {
    arguments.iter().enumerate().find_map(|(index, argument)| {
        if argument == "--remote" {
            arguments
                .get(index + 1)
                .map(|value| (index, value.as_str()))
        } else {
            argument
                .strip_prefix("--remote=")
                .map(|value| (index, value))
        }
    })
}

fn set_codex_remote(arguments: &mut [String], index: usize, address: String) {
    if arguments[index] == "--remote" {
        arguments[index + 1] = address;
    } else {
        arguments[index] = format!("--remote={address}");
    }
}

/// The local endpoint recorded by a Codex launch recipe. This is execution
/// evidence only; ownership and replacement admission are checked separately.
pub fn recorded_codex_socket(recipe: &LaunchRecipe) -> Option<std::path::PathBuf> {
    let (_, address) = codex_remote_argument(&recipe.arguments)?;
    let path = address
        .strip_prefix("unix://")
        .filter(|path| !path.is_empty())?;
    let path = std::path::PathBuf::from(path);
    Some(if path.is_absolute() {
        path
    } else {
        recipe.working_directory.join(path)
    })
}

impl Session {
    /// Compare a read-only projection with its saved source. The daemon still
    /// verifies that the saved source ended before admitting history access.
    pub fn is_saved_history_projection_of(&self, source: &Self) -> bool {
        if self.id != source.id
            || self.native_continuity != NativeContinuity::ReconnectOnly
            || !self
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
            || !source
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
        {
            return false;
        }
        let mut reader = source.clone();
        reader.proof = self.proof.clone();
        reader.native_continuity = NativeContinuity::ReconnectOnly;
        reader == *self
    }

    /// Whether no daemon has ever held this conversation: it has no provider
    /// identity, no proof of a host that ran it, and no terminal it came
    /// from. A conversation is proven the moment its start is answered, which
    /// is before anything can be sent to it, so nothing a reader wrote can be
    /// in one that is still unstarted.
    pub fn is_unstarted(&self) -> bool {
        self.launch.session_id.is_none()
            && self.proof.is_none()
            && self.terminal.is_none()
            && self.owned_codex_listener.is_none()
            && self.native_continuity == NativeContinuity::ReconnectOnly
    }

    /// An endpoint allocated for this exact cagents thread, retained in both views.
    pub fn owns_codex_listener(&self) -> bool {
        self.launch.provider == Provider::Codex
            && self
                .owned_codex_listener
                .as_ref()
                .is_some_and(|owned| owned.matches(self.id, &self.launch.recipe))
    }

    /// The endpoint in the saved launch, including panes predating allocator
    /// records. Reading it grants no authority to replace an external server.
    pub fn recorded_codex_socket(&self) -> Option<std::path::PathBuf> {
        if self.launch.provider != Provider::Codex {
            return None;
        }
        recorded_codex_socket(&self.launch.recipe)
    }

    /// A typed descriptor shape, never proof of an authenticated live helper.
    /// Adoption and persistence callers must also resolve its exact actor owner.
    pub fn has_unnamed_retained_claude_actor(&self) -> bool {
        self.launch.session_id.is_none()
            && matches!(
                self.native_continuity,
                NativeContinuity::RetainedClaudeActor { protocol: 2 }
            )
            && self.has_valid_native_continuity()
            && std::path::Path::new(&self.launch.recipe.program)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(Provider::Claude.executable())
    }

    pub fn has_valid_native_continuity(&self) -> bool {
        self.valid_native_continuity(&self.native_continuity)
    }

    /// A saved transcript is eligible for the forced, read-only history API.
    /// This shape is never authority to launch, close or resume a provider.
    pub fn is_saved_claude_history(&self) -> bool {
        (self.launch.provider == Provider::Claude
            || crate::upgrade::floor::load().is_ok_and(|ledger| ledger.source(self.id).is_some()))
            && matches!(self.native_continuity, NativeContinuity::ReconnectOnly)
            && self.terminal.is_none()
            && self.owned_codex_listener.is_none()
            && self
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
            && (self
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
                || crate::upgrade::floor::load().is_ok_and(|ledger| {
                    ledger
                        .resume_source(self)
                        .is_some_and(|source| source.launch.session_id == self.launch.session_id)
                }))
    }

    /// Import an installed capability observed on this exact authenticated
    /// attachment. A missing capability never revokes one already recorded.
    /// Validation applies to the resulting descriptor, including pre-ID
    /// Claude actors; a valid ReconnectOnly source alone grants nothing.
    pub(crate) fn learn_native_continuity(&mut self, observed: &NativeContinuity) {
        if observed.retains_provider() && self.valid_native_continuity(observed) {
            self.native_continuity = observed.clone();
        }
    }

    /// Runtime projections may learn provider identity/capability, but may
    /// never borrow it from another allocation, account or daemon epoch.
    pub fn learn_native_continuity_from(&mut self, observed: &Self) {
        if self.id == observed.id
            && self.proof == observed.proof
            && self.launch.provider == observed.launch.provider
            && self.launch.recipe == observed.launch.recipe
            && self.terminal == observed.terminal
            && self.owned_codex_listener == observed.owned_codex_listener
        {
            self.learn_native_continuity(&observed.native_continuity);
        }
    }

    fn valid_native_continuity(&self, continuity: &NativeContinuity) -> bool {
        match continuity {
            NativeContinuity::ReconnectOnly => true,
            NativeContinuity::RetainedClaudeActor { protocol } => {
                *protocol == 2
                    && self.launch.provider == Provider::Claude
                    && self.owned_codex_listener.is_none()
                    && self
                        .proof
                        .as_ref()
                        .is_some_and(crate::model::HostSessionProof::is_complete)
                    && self
                        .launch
                        .session_id
                        .as_ref()
                        .is_none_or(|id| uuid::Uuid::parse_str(id).is_ok())
            }
            NativeContinuity::Durable { provider_version } => {
                self.owns_codex_listener()
                    && self
                        .proof
                        .as_ref()
                        .is_some_and(crate::model::HostSessionProof::is_complete)
                    && self
                        .launch
                        .session_id
                        .as_ref()
                        .is_some_and(|id| !id.is_empty() && id.len() <= 1024)
                    && !provider_version.is_empty()
                    && provider_version.len() <= 64
                    && provider_version
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'.')
            }
        }
    }

    /// Authenticated native adoption rotates only daemon ownership. Its paired
    /// terminal has its own holder lineage and keeps the same logical recipe.
    pub fn retains_native_pair_from(&self, previous: &Self) -> bool {
        let (Some(old), Some(new)) = (&previous.terminal, &self.terminal) else {
            return false;
        };
        previous.native_continuity.retains_provider()
            && self.native_continuity == previous.native_continuity
            && previous.has_valid_native_continuity()
            && self.has_valid_native_continuity()
            && previous
                .proof
                .as_ref()
                .zip(self.proof.as_ref())
                .is_some_and(|(old, new)| old.boot_id == new.boot_id)
            && old.id == new.id
            && new.id == self.id
            && old.launch == new.launch
            && old.owned_codex_listener == new.owned_codex_listener
            && old.continuity.live_proof().as_ref() == previous.proof.as_ref()
            && new.continuity.live_proof().as_ref() == self.proof.as_ref()
    }

    /// Give up the allocation when an unnamed, lost conversation returns to a
    /// draft. Its next start receives a fresh identity and asks the daemon for
    /// a new listener rather than reusing the abandoned conversation's socket.
    pub fn reset_owned_codex_listener(&mut self) {
        // The picker also reopens legacy panes, whose launch records their
        // pane-specific endpoint but predates owned listener provenance.
        let pane_endpoint = self.recorded_codex_socket().is_some_and(|socket| {
            socket
                .file_name()
                .is_some_and(|name| name == "control.sock")
                && socket
                    .parent()
                    .and_then(std::path::Path::file_name)
                    .is_some_and(|name| name == format!("cagents-codex-{}", self.id).as_str())
        });
        if self.owns_codex_listener() || pane_endpoint {
            let (index, _) = codex_remote_argument(&self.launch.recipe.arguments)
                .expect("pane listener has a remote argument");
            set_codex_remote(&mut self.launch.recipe.arguments, index, "unix://".into());
        }
        self.owned_codex_listener = None;
        self.native_continuity = NativeContinuity::ReconnectOnly;
    }

    /// Whether `started` resolved this Codex pane's requested allocation.
    ///
    /// A new or resumed pane asks for a listener with a bare `unix://`
    /// remote, which the daemon resolves to its reported owned endpoint
    /// before it launches anything; that resolution is the one change the
    /// launch undergoes, and the rest of the recipe is exactly as asked.
    pub fn resolved_to_owned_codex_listener(&self, started: &Self) -> bool {
        if self.launch.session_id.is_some() && self.launch.session_id != started.launch.session_id
            || self.terminal.is_some()
            || started.id != self.id
            || !started.owns_codex_listener()
            || !started
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
        {
            return false;
        }
        let mut recipe = self.launch.recipe.clone();
        let Some((index, remote)) = codex_remote_argument(&recipe.arguments) else {
            return false;
        };
        if self.launch.provider != Provider::Codex || remote != "unix://" {
            return false;
        }
        let address = format!(
            "unix://{}",
            started
                .owned_codex_listener
                .as_ref()
                .unwrap()
                .socket
                .display()
        );
        set_codex_remote(&mut recipe.arguments, index, address);
        recipe == started.launch.recipe
    }

    /// Point this Codex thread's first `--remote` at its own listener.
    /// A new thread's bare `unix://` requests an allocation. Begun threads
    /// require the daemon's separate shared-service and writer checks.
    ///
    /// Only the daemon chooses `root`. Existing evidence must have come from
    /// trusted retained/checkpointed state before invoking this method. Legacy
    /// recipes can be promoted only at this daemon's exact allocation path.
    pub fn claim_owned_codex_listener(
        &mut self,
        root: &std::path::Path,
        allocator: &crate::model::HostSessionProof,
    ) -> bool {
        let new_thread = self.launch.session_id.is_none();
        self.claim_codex_listener(root, allocator, new_thread)
    }

    /// Point this existing Codex thread's bare `unix://` at its own listener.
    ///
    /// A begun thread's bare remote names the account's shared daemon, which
    /// owns the thread whenever it is running. Only the daemon calls this,
    /// after finding the shared endpoint unserved and checking for another
    /// process writing the thread. This method only assigns the listener;
    /// the caller remains responsible for those launch checks.
    pub fn claim_owned_codex_listener_for_unserved_thread(
        &mut self,
        root: &std::path::Path,
        allocator: &crate::model::HostSessionProof,
    ) -> bool {
        self.launch.session_id.is_some()
            && self.terminal.is_none()
            && self.claim_codex_listener(root, allocator, true)
    }

    fn claim_codex_listener(
        &mut self,
        root: &std::path::Path,
        allocator: &crate::model::HostSessionProof,
        allocate: bool,
    ) -> bool {
        if self.launch.provider != Provider::Codex {
            return false;
        }
        if self.owns_codex_listener() {
            return true;
        }
        if !root.is_absolute() || !allocator.is_complete() {
            return false;
        }
        let socket = root
            .join(format!("cagents-codex-{}", self.id))
            .join("control.sock");
        let owned = format!("unix://{}", socket.display());
        let arguments = &mut self.launch.recipe.arguments;
        let Some((index, remote)) = codex_remote_argument(arguments) else {
            return false;
        };
        if remote != owned && !(allocate && remote == "unix://") {
            return false;
        }
        set_codex_remote(arguments, index, owned);
        self.owned_codex_listener = Some(OwnedCodexListener {
            socket,
            allocator: allocator.clone(),
        });
        true
    }
}

/// Read-only provider metadata plus an expiring, single-use daemon capability.
/// The token binds explicit user confirmation to the observed source process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingPreview {
    pub token: String,
    pub session_id: String,
    pub title: String,
    pub working_directory: std::path::PathBuf,
}

/// One conversation a Codex account's shared server is currently holding open.
/// Listing carries no token because enumeration authorizes nothing; an attach
/// still requires the separate confirmed preview capability.
///
/// `title` is the thread's own name where it has one and the server's own
/// preview of the conversation where it does not, because an unnamed thread
/// has nothing else to tell one conversation from another by. Listing
/// therefore carries a little conversation text, within the same account and
/// the same user, in exchange for being choosable at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingCandidate {
    pub session_id: String,
    pub title: String,
    pub working_directory: std::path::PathBuf,
}

/// An optional next prompt from the current provider process. This is not a
/// draft or transcript entry and is never sent until the user accepts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSuggestion {
    pub session_id: String,
    pub source: String,
    pub turn_generation: u64,
    pub text: String,
}

impl PromptSuggestion {
    pub const MAX_BYTES: usize = 4096;

    pub fn valid_text(text: &str) -> bool {
        !text.trim().is_empty()
            && text.len() <= Self::MAX_BYTES
            && !text
                .chars()
                .any(|character| character.is_control() && character != '\n' && character != '\t')
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Snapshot {
    /// Resident live-turn excerpt; never transcript serialization or wire state.
    #[serde(skip)]
    #[doc(hidden)]
    pub notification_preview: std::sync::Arc<notification::Preview>,
    /// Daemon wall-clock milliseconds sampled for this publication. Clients
    /// advance this with their monotonic clock instead of comparing timestamps
    /// from two machines. Absent only in older data and synthetic snapshots.
    #[serde(default)]
    pub sampled_at: Option<u64>,
    pub generation: u64,
    /// Turn starts observed by this provider process. Unlike publication
    /// generation, this changes only at a turn boundary, including queued
    /// and autonomous turns, even when publications coalesce the idle state.
    #[serde(default)]
    pub turn_generation: u64,
    /// Whether that generation still has an unsettled parent turn.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub parent_turn_active: bool,
    /// How the provider said the parent's last turn ended, until the next
    /// one starts. A conversation at rest says it in its `detail`, whatever
    /// the provider's own idle status reads; see [`TURN_OUTCOME_UNKNOWN`].
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub turn_outcome: Option<crate::notifications::Kind>,
    /// Whether a parent turn has started and not yet said how it ended:
    /// only such a turn's outcome is said, not that of a message withdrawn
    /// before it started.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub turn_awaits_outcome: bool,
    /// The provider accepted a reader Stop for this parent turn.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub reader_stop_accepted: bool,
    /// The provider's own last status detail, which `detail` returns to
    /// once no outcome is said in its place. Absent until the provider has
    /// given one in this process.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub provider_detail: Option<String>,
    /// Daemon wall-clock time when a provider-confirmed turn and its delegated
    /// work finished. Historical imports without an observed turn have no time.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Immutable payloads are shared by daemon, client and retained UI snapshots.
    /// Updating one answer must not copy the finished transcript around it.
    pub items: Vec<std::sync::Arc<Item>>,
    #[serde(default)]
    pub text_copy_sources: TextCopySources,
    pub requests: Vec<Request>,
    /// How the provider reads each pending request, by request ID, kept by
    /// the conversation that reads them; a request without one offers no
    /// answer in one tap. See [`RequestReading`].
    #[serde(skip)]
    #[doc(hidden)]
    pub request_readings: std::collections::BTreeMap<String, RequestReading>,
    pub capabilities: Capabilities,
    pub models: Vec<Model>,
    pub selected_model: Option<String>,
    /// Provider-confirmed model status arrives independently of the frozen
    /// snapshot wire layout, including when this chat is hidden.
    #[serde(skip)]
    pub active_model: Option<ActiveModel>,
    #[serde(skip)]
    #[doc(hidden)]
    pub active_model_revision: u64,
    pub reasoning: Option<String>,
    #[serde(default)]
    pub fast_mode: Option<FastMode>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub permissions: Option<PermissionSettings>,
    #[serde(default)]
    pub permission_denials: Vec<PermissionDenial>,
    pub commands: Vec<SlashCommand>,
    pub skills: Vec<Skill>,
    pub usage: Usage,
    pub busy: bool,
    pub detail: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub native_continuity: NativeContinuity,
    pub title: Option<String>,
    /// Whether the current conversation's provider explicitly cleared its name.
    #[cfg(feature = "host")]
    #[serde(skip)]
    pub provider_title_cleared: bool,
    /// The first meaningful user prompt, kept independently of loaded pages.
    #[cfg(feature = "host")]
    #[serde(skip)]
    pub opening_title: Option<OpeningTitle>,
    pub error: Option<String>,
    /// Why this snapshot shows saved history without an executable provider.
    /// Carried over IPC so every client explains the same read-only state.
    #[serde(default)]
    pub read_only_reason: Option<String>,
    pub exited: bool,
    pub has_earlier: bool,
    pub has_later: bool,
    pub composer: Option<String>,
    #[serde(default)]
    pub prompt_suggestion: Option<PromptSuggestion>,
    pub open_url: Option<(String, String)>,
    /// Provider-confirmed user attention, including requests not yet delivered.
    pub waiting: bool,
    /// The steps of the plan the conversation is working to, newest only.
    ///
    /// Defaulted so a snapshot written before plans were carried still loads.
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    /// Child conversations associated with this exact parent conversation.
    #[serde(default)]
    pub subagents: Vec<Subagent>,
    /// How many background tasks the provider last reported live, of every
    /// kind: shells, monitors and the agents above. They run in its process
    /// group, so stopping the provider ends them, and with them whatever
    /// they would have reported to the conversation.
    ///
    /// Only the daemon reads it, from the actor it runs or from a retained
    /// helper's resident metadata, so it never goes on the client wire: the
    /// count belongs to the provider process, and a saved or relayed
    /// snapshot outlives it.
    #[serde(skip)]
    pub background_tasks: usize,
    /// Whether the provider takes commands, so that what waits to be sent
    /// can wait for it rather than for a refusal.
    pub ready: bool,
    #[serde(default)]
    pub queued_messages: Vec<QueuedMessage>,
    /// How the provider answered recent requests to remove a queued message,
    /// oldest first. A message leaving `queued_messages` does not say whether
    /// it was removed or delivered; this does.
    #[serde(default)]
    pub queue_removals: Vec<QueueRemoval>,
    /// A provider history request remains in flight after its command was
    /// acknowledged. Cached pages do not enter this state.
    #[serde(default)]
    pub history_loading: bool,
    #[serde(default)]
    pub interrupt_mode: Option<String>,
    #[serde(default)]
    pub branch_points: Vec<BranchPoint>,
    #[serde(default)]
    pub forked: Option<String>,
    /// Provider-reported edits in the owned cache, independent of transcript paging.
    #[serde(default)]
    pub file_changes: std::sync::Arc<FileChangesSummary>,
    /// How a request to hand the queued messages to the running turn stands.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_send_queued_now"
    )]
    pub send_now: Option<SendNow>,
    /// ACP reasoning reports, stamped when received by the actor. Models
    /// without a stamp have yet to report their levels in this conversation.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_acp_reasoning_observations"
    )]
    pub reasoning_observed_at: Option<std::sync::Arc<std::collections::BTreeMap<String, u64>>>,
    /// Where the presented window sits in the whole conversation.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_history_extents"
    )]
    pub history: HistoryExtent,
    /// What the provider will run in this conversation by itself; see
    /// [`schedule`]. The schedule describes work for the running provider.
    #[serde(default, skip_serializing_if = "crate::terminal_ipc::before_schedules")]
    pub schedule: Schedule,
    /// The provider stopped after an idle retirement. The conversation can
    /// start again for its next input.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_provider_parking"
    )]
    pub provider_parked: bool,
    /// The last turn ended with an unknown outcome after the reader stopped it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_reader_stop_attribution"
    )]
    pub unknown_turn_stopped_by_reader: bool,
    /// The provider says it is compacting the conversation, by itself or
    /// when asked to, and has not said that it is done. What the running
    /// turn is to take in, such as a Send now's messages, waits for it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_compaction_status"
    )]
    pub compacting: bool,
}

impl Serialize for Snapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for Snapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use crate::terminal_ipc::{
            ACP_REASONING_OBSERVATIONS, COMPACTION_STATUS, HISTORY_EXTENTS, PROVIDER_PARKING,
            READER_STOP_ATTRIBUTION, SCHEDULES, SEND_QUEUED_NOW, WithoutTrailing, decoding_before,
        };

        if decoding_before(SEND_QUEUED_NOW) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 7));
        }
        if decoding_before(ACP_REASONING_OBSERVATIONS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 6));
        }
        if decoding_before(HISTORY_EXTENTS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 5));
        }
        if decoding_before(SCHEDULES) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 4));
        }
        if decoding_before(PROVIDER_PARKING) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 3));
        }
        if decoding_before(READER_STOP_ATTRIBUTION) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 2));
        }
        if decoding_before(COMPACTION_STATUS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}

/// What became of a request to hand the queued messages to the running turn
/// ([`Command::SendQueuedNow`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendNow {
    /// Asked for. The provider has not yet said how the turn will make way,
    /// or is still admitting a queued message the request has to name.
    Requested,
    /// The turn takes the messages in without being stopped: whatever it was
    /// waiting on carries on out of its way.
    Delivering,
    /// The turn could not take them in, so it was stopped and the messages
    /// start the next one.
    Stopped,
    /// Nothing was waiting that could go early; what is queued goes when the
    /// turn reaches it.
    Declined,
}

impl SendNow {
    /// Whether the request is still being carried out, so asking again would
    /// only repeat it.
    pub fn in_flight(self) -> bool {
        self != Self::Declined
    }
}

/// How many transcript items lie on each side of the presented window.
///
/// An item the window shows only some parts of counts as inside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryExtent {
    /// Cached items before the window.
    pub before: u64,
    /// Cached items after the window.
    pub after: u64,
    /// Items before the cached ones that the provider has not handed over,
    /// as it reported them: `None` when it cannot tell how many, although
    /// `has_earlier` then still says that there are some.
    pub unfetched: Option<u64>,
}

impl HistoryExtent {
    /// How many items the whole cached conversation holds, given how many
    /// the window holds. That is items, not rows: a long message the window
    /// shows as several parts is one item.
    pub fn total(self, window_items: usize) -> u64 {
        self.before + window_items as u64 + self.after
    }
    /// How many items, cached or not, are known to come before the window.
    pub fn earlier(self) -> u64 {
        self.before + self.unfetched.unwrap_or(0)
    }
}

/// When a provider takes a message it is holding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum QueueDelivery {
    /// At the provider's next delivery boundary inside the running turn.
    NextStep,
    /// As a turn of its own, once the running one has ended.
    #[default]
    NextTurn,
    /// Already sent into the running turn, for the agent to read at its next
    /// step; it can no longer be taken back, moved or removed. Antigravity
    /// lists a message it was sent mid-turn this way until it reads it.
    WithAgent,
}

/// As derived, except that a client from before `WithAgent` was added is sent
/// `NextStep`, which it shows as going in at the agent's next step.
impl Serialize for QueueDelivery {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let delivery = match self {
            Self::WithAgent
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::QUEUE_WITH_AGENT) =>
            {
                Self::NextStep
            }
            delivery => *delivery,
        };
        let name = match delivery {
            Self::NextStep => "NextStep",
            Self::NextTurn => "NextTurn",
            Self::WithAgent => "WithAgent",
        };
        serializer.serialize_unit_variant("QueueDelivery", delivery as u32, name)
    }
}

/// The provider's answer to a request to remove a queued message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRemoval {
    pub id: String,
    /// Whether the message left the queue without being delivered.
    pub removed: bool,
}

impl QueueRemoval {
    /// Answers kept for a client that reads snapshots rather than events.
    pub const LIMIT: usize = 32;
}

/// A bounded preview of pending provider input, independent of history pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    /// Whether `text` and `attachments` are the whole message, so that taking
    /// it back puts in the composer exactly what was queued.
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub delivery: QueueDelivery,
    /// The files queued with the message, where the provider names them.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

/// Authenticated final input of one retired provider, with the account
/// identity the daemon captured when that provider started, if available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitedQueue {
    pub messages: Vec<QueuedMessage>,
    pub account_scope: Option<[u8; 32]>,
    /// The provider's final thread, which may differ from an issued alias.
    pub confirmed_session: Option<String>,
}

/// Identity of the exact ordered input in a retired queue. A direct actor can
/// be replaced at the same session ID, so the session alone is insufficient.
pub fn exited_queue_fingerprint<'a>(ids: impl IntoIterator<Item = &'a str>) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    let mut hash = Sha256::new();
    for id in ids {
        hash.update((id.len() as u64).to_le_bytes());
        hash.update(id.as_bytes());
    }
    hash.finalize().into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchPoint {
    pub id: String,
    pub label: String,
}

/// A denied tool call is advisory evidence, never a pending approval to replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDenial {
    pub tool_use_id: String,
    pub tool_name: String,
    /// Exact JSON, represented as text for the postcard IPC codec.
    pub tool_input: Option<String>,
    pub reason: String,
    pub reason_type: Option<String>,
    pub agent_id: Option<String>,
}

impl PermissionDenial {
    pub const LIMIT: usize = 64;
    pub const INPUT_LIMIT: usize = 64 * 1024;
}

impl QueuedMessage {
    pub const LIMIT: usize = 128;
    pub const PREVIEW_BYTES: usize = 16 * 1024;
    pub fn new(mut id: String, mut text: String) -> Self {
        id.truncate(id.floor_char_boundary(256));
        let whole = text.len() <= Self::PREVIEW_BYTES;
        if !whole {
            text.truncate(text.floor_char_boundary(Self::PREVIEW_BYTES));
            text.push_str("\n[Queue preview truncated]");
        }
        Self {
            id,
            text,
            editable: whole,
            delivery: QueueDelivery::default(),
            attachments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subagent {
    /// The parent conversation's tool-use ID, which also keys child frames.
    pub id: String,
    pub kind: String,
    pub description: String,
    pub status: ToolStatus,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub waiting: bool,
    #[serde(default)]
    pub detail: String,
    /// Whether it runs apart from the turn that started it, so that the turn
    /// ending, or being cancelled, does not of itself end it.
    #[serde(default)]
    pub background: bool,
    pub items: Vec<std::sync::Arc<Item>>,
}

/// A subagent as its provider's tools address it, where that is not by the ID
/// its conversation lists it under: Claude Code names an agent to
/// `SendMessage`, `TaskStop` and `TaskOutput` by its agent ID, not by the tool
/// call that started it. Not part of a snapshot, whose layout older peers
/// share; see `ServerMessage::ChatAgentAddresses`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AgentAddress {
    /// What the provider calls the agent.
    pub address: String,
    /// The ID the conversation's snapshot lists the agent under.
    pub subagent: String,
}

/// The task a Codex agent was given, in words, as its agent path names it:
/// `/root/descendants_design` reads as Descendants design. Codex's second
/// multi-agent version gives each agent a path from the root agent, whose
/// last part is the name its parent chose for the task.
pub fn codex_agent_task(path: &str) -> Option<String> {
    // The root agent is the conversation itself, not a task.
    if path.trim_matches('/') == "root" {
        return None;
    }
    let task = path
        .rsplit('/')
        .find(|part| !part.trim().is_empty())?
        .split(['_', '-', ' '])
        .filter(|word| !word.is_empty())
        .take(32)
        .collect::<Vec<_>>()
        .join(" ");
    let mut letters = task.chars();
    let first = letters.next()?;
    Some(first.to_uppercase().chain(letters).take(120).collect())
}

/// A thread-listing observation for a child whose transcript and later
/// status changes aren't subscribed. It travels in the existing detail field.
pub const UNLOADED_CHILD_RUNNING: &str = "Last seen running · transcript not loaded";

/// As [`UNLOADED_CHILD_RUNNING`], for a child the listing reported not to be
/// running. Nothing has read how its last turn ended.
pub const UNLOADED_CHILD: &str = "Transcript not loaded";

/// Where a subagent stands, as every surface that counts or groups
/// subagents reads it: the conversation's status line, the subagent strip and
/// its chooser, and what the conversation waits for. Reading it from one place
/// keeps them from disagreeing about the same child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubagentPhase {
    /// Running, and asking nothing of anyone.
    Working,
    /// Alive, waiting on its own background work; it asks nothing of anyone
    /// either.
    OnBackgroundWork,
    /// Running, and waiting for the reader's answer.
    Asking,
    Failed,
    /// Succeeded, stopped, ended or denied: its work is over.
    Finished,
    /// Known only from its provider's listing of an earlier session, whose
    /// transcript this connection doesn't follow: neither at work nor over,
    /// as far as anything here knows.
    Earlier,
}

impl SubagentPhase {
    /// Whether the child is still going: working, asking, or waiting on its
    /// own background work.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Working | Self::OnBackgroundWork | Self::Asking)
    }
}

impl Subagent {
    /// What stands in for the state of a child known only from its provider's
    /// thread listing, whose transcript this connection doesn't follow. A
    /// failure is an outcome the listing itself reports, so it is shown.
    pub fn unloaded(&self) -> Option<&'static str> {
        match self.status {
            ToolStatus::Running => self.last_seen_running().then_some(UNLOADED_CHILD_RUNNING),
            ToolStatus::Failed => None,
            _ => self.listed_only().then_some(UNLOADED_CHILD),
        }
    }

    /// Whether the child is known only from its provider's thread listing.
    pub fn listed_only(&self) -> bool {
        self.last_seen_running()
            || self.status != ToolStatus::Running && self.detail == UNLOADED_CHILD
    }

    pub fn last_seen_running(&self) -> bool {
        self.status == ToolStatus::Running && self.detail == UNLOADED_CHILD_RUNNING
    }

    /// Live work that this connection can still observe and act on, as its
    /// [`Self::phase`] shows: a child known only from a listing is not.
    pub fn is_live(&self) -> bool {
        self.phase().is_live()
    }

    pub fn is_running(&self) -> bool {
        self.status == ToolStatus::Running && !self.last_seen_running()
    }

    /// Where the child stands; see [`SubagentPhase`].
    pub fn phase(&self) -> SubagentPhase {
        if self.unloaded().is_some() {
            return SubagentPhase::Earlier;
        }
        match self.status {
            ToolStatus::Running if self.waiting => SubagentPhase::Asking,
            ToolStatus::Running => SubagentPhase::Working,
            ToolStatus::Waiting => SubagentPhase::OnBackgroundWork,
            ToolStatus::Failed => SubagentPhase::Failed,
            ToolStatus::Succeeded
            | ToolStatus::Stopped
            | ToolStatus::Ended
            | ToolStatus::Denied => SubagentPhase::Finished,
        }
    }

    /// Delegated work, running or waiting on its own background work, that
    /// cancelling the parent's turn would also stop, where the provider's
    /// interrupt does not spare it. Claude Code's interrupt kills a waiting
    /// agent and its own background work as it does a running one.
    pub fn stopped_by_interrupt(&self, capabilities: &Capabilities) -> bool {
        self.is_live() && self.background && capabilities.interrupt_stops_background
    }
}

/// Route transcript content without letting child status, identity or usage
/// overwrite the parent conversation. Adapters keep independent child state.
#[cfg(feature = "host")]
pub fn child_events(id: &str, events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .flat_map(|event| match event {
            Event::Item(item) => vec![Event::SubagentItem {
                id: id.into(),
                item,
            }],
            Event::TextDelta {
                id: item_id,
                role,
                thinking,
                delta,
            } => vec![Event::SubagentTextDelta {
                id: id.into(),
                item_id,
                role,
                thinking,
                delta,
            }],
            Event::OutputDelta {
                id: item_id,
                offset,
                delta,
            } => vec![Event::SubagentOutputDelta {
                id: id.into(),
                item_id,
                offset,
                delta,
            }],
            Event::ItemsRemoved { ids } => vec![Event::SubagentItemsRemoved { id: id.into(), ids }],
            Event::History { items, .. } | Event::LatestHistory { items, .. } => items
                .into_iter()
                .map(|item| Event::SubagentItem {
                    id: id.into(),
                    item,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// What this conversation currently waits for in its direct delegated work.
#[derive(Debug, Default)]
pub struct SubagentActivity<'a> {
    pub working: usize,
    pub waiting: usize,
    pub on_background_work: usize,
    pub failed: Vec<&'a Subagent>,
}

impl Snapshot {
    pub fn subagent_activity(&self) -> SubagentActivity<'_> {
        let mut activity = SubagentActivity::default();
        for agent in &self.subagents {
            match agent.phase() {
                SubagentPhase::Working => activity.working += 1,
                SubagentPhase::Asking => activity.waiting += 1,
                SubagentPhase::OnBackgroundWork => activity.on_background_work += 1,
                SubagentPhase::Failed => activity.failed.push(agent),
                SubagentPhase::Finished | SubagentPhase::Earlier => {}
            }
        }
        activity
    }

    /// Drop renderable history while retaining provider continuity, controls,
    /// activity and pending interactions. Only the UI client's disposable copy
    /// uses this: the daemon still owns paging and the authoritative transcript.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn evict_transcript(&mut self) {
        self.items = Vec::new();
        for child in &mut self.subagents {
            child.items = Vec::new();
        }
    }

    /// Logical body bytes referenced by this owner, not unique heap bytes:
    /// immutable items can be Arc-shared with other snapshots and caches.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn transcript_bytes(&self) -> usize {
        self.items
            .iter()
            .chain(self.subagents.iter().flat_map(|child| &child.items))
            .fold(0usize, |bytes, item| {
                bytes.saturating_add(item.content.byte_len())
            })
    }

    /// Whether the conversation's own turn is under way or awaiting the user,
    /// apart from its background children: the states in which it takes no
    /// prompt, and which no usage limit from an earlier turn stops.
    pub fn turn_accepted(&self) -> bool {
        self.busy || self.waiting || !self.requests.is_empty()
    }
    /// Whether closing the conversation now would end or abandon something:
    /// its turn, a question to the user, or a subagent working or waiting on
    /// its own background work.
    pub fn holds_work(&self) -> bool {
        self.turn_accepted() || self.subagents.iter().any(Subagent::is_live)
    }
    /// Whether the running turn is being stopped: see [`TURN_STOPPING`].
    pub fn stopping(&self) -> bool {
        self.busy && self.detail == TURN_STOPPING
    }
    /// Whether the provider would take what is queued ahead of its turn:
    /// into the running turn, or, held after a stop or a refusal, with no
    /// turn under way to carry it.
    pub fn queue_can_go_early(&self) -> bool {
        let capabilities = &self.capabilities;
        (capabilities.send_queued_now && self.busy) || (capabilities.queue_holds && !self.busy)
    }
    /// Whether Send now can be asked for this moment: one already on its way
    /// is not asked for twice, one the provider declined is not asked again
    /// until the queue changes, and a turn being stopped takes nothing until
    /// it has.
    pub fn send_now_askable(&self) -> bool {
        self.queue_can_go_early()
            // What is already with the agent has nowhere earlier to go.
            && self
                .queued_messages
                .iter()
                .any(|message| message.delivery != QueueDelivery::WithAgent)
            && self.send_now.is_none()
            && !self.stopping()
            && !self.exited
            && self.read_only_reason.is_none()
    }
    /// Parent prompt controls use `busy`; card activity includes delegated
    /// work. A subagent waiting on its own background work, such as a test
    /// run or a server it started, is still at work: it reports back when
    /// that work ends, so the conversation it serves has not finished.
    pub fn is_working(&self) -> bool {
        self.busy || self.subagents.iter().any(Subagent::is_live)
    }
    pub fn activity(&self) -> ActivityState {
        if self.exited {
            ActivityState::Unknown
        } else if let Some(request) = leading_request(&self.requests) {
            request.wait()
        } else if self.waiting
            || self
                .subagents
                .iter()
                .any(|agent| agent.waiting && agent.is_running())
        {
            ActivityState::Waiting
        } else if self.is_working() {
            ActivityState::Working
        } else {
            ActivityState::Idle
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptMode {
    Send,
    Steer,
    Queue,
}
/// A logical text source, independent of loaded transcript part IDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TextCopyScope {
    Conversation,
    Subagent { id: String },
}

/// Owned-source authority for the exact committed prefix shown by a publication.
/// Appends preserve the revision; authoritative replacement invalidates it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCopySource {
    pub cache: uuid::Uuid,
    pub scope: TextCopyScope,
    pub token: u64,
    pub revision: u64,
    pub bytes: u64,
}

/// A message's body is presented in parts of at most this many bytes, so one
/// enormous message stays pageable. A step's input and output are never cut
/// into parts: a long one is presented as an excerpt of its start and end.
pub const TRANSCRIPT_PART_BYTES: usize = 128 * 1024;

/// A transcript window presents items of at most this many bytes in all; the
/// reader pages to see more.
pub const TRANSCRIPT_WINDOW_BYTES: usize = 3 * 1024 * 1024;

/// A size in bytes, rounded for reading at a glance: `4.2 MB`, `850 KB`.
pub fn approximate_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

const EXCERPT_GAP_OPEN: &str = "\u{22ef} ";
const EXCERPT_GAP_CLOSE: &str = " not shown \u{22ef}";

/// The line a step's long input or output is shown with between its start
/// and end, saying how much of it lies between them.
pub fn excerpt_gap(omitted: u64) -> String {
    format!(
        "{EXCERPT_GAP_OPEN}{}{EXCERPT_GAP_CLOSE}\n",
        approximate_size(omitted)
    )
}

/// Whether a step's input or output, as a transcript row presents it, is an
/// excerpt: it holds a line [`excerpt_gap`] wrote.
pub fn is_excerpt(text: &str) -> bool {
    text.match_indices(EXCERPT_GAP_CLOSE).any(|(at, _)| {
        text[text[..at].rfind('\n').map_or(0, |start| start + 1)..at]
            .strip_prefix(EXCERPT_GAP_OPEN)
            .is_some_and(|size| !size.is_empty())
    })
}

/// Where a presented part after the first sits in its transcript item. The
/// first part keeps the item's own ID; each later part's ID names the item,
/// the part's position, the item's layout and the byte range it shows of each
/// paged field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptPart<'a> {
    pub item: &'a str,
    pub index: usize,
    pub layout: &'a str,
    pub fields: [(usize, usize); 2],
}

impl<'a> TranscriptPart<'a> {
    const MARKER: &'static str = ":native-part:";

    pub fn id(&self) -> String {
        let [(start0, end0), (start1, end1)] = self.fields;
        format!(
            "{}{}{}:{}:{start0}-{end0}:{start1}-{end1}",
            self.item,
            Self::MARKER,
            self.index,
            self.layout
        )
    }

    /// Reads a later part's ID. A provider's own ID can contain the marker,
    /// so a match is only a claim that callers check against the bytes.
    pub fn parse(id: &'a str) -> Option<Self> {
        let (item, rest) = id.rsplit_once(Self::MARKER)?;
        let mut fields = rest.split(':');
        let index = fields.next()?.parse().ok().filter(|index| *index > 0)?;
        let layout = fields.next()?;
        let mut range = || {
            let (start, end) = fields.next()?.split_once('-')?;
            let range = (start.parse().ok()?, end.parse().ok()?);
            (range.0 <= range.1).then_some(range)
        };
        let ranges = [range()?, range()?];
        fields.next().is_none().then_some(Self {
            item,
            index,
            layout,
            fields: ranges,
        })
    }
}

/// Keep each reply at the existing transcript chunk size, far below the IPC
/// frame ceiling. A single clipboard operation may collect one 30 MiB Claude
/// envelope, with headroom; longer accumulated streams fail explicitly.
pub const TEXT_COPY_PAGE_BYTES: usize = TRANSCRIPT_PART_BYTES;
pub const TEXT_COPY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Why a copy whose text changed before it finished put nothing on the
/// clipboard. The store refuses with it, and the UI shows it.
pub const TEXT_COPY_CHANGED: &str = "This text changed while copying. Copy it again.";
/// Why a copy whose text the local cache no longer holds put nothing on the
/// clipboard. The stores refuse with it, and the UI shows it. It names no
/// kind of text: it answers a message's Copy, a step's output and a
/// subagent's text alike.
pub const TEXT_COPY_UNAVAILABLE: &str = "This text is no longer saved here, so it can't be copied.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCopyPage {
    pub source: TextCopySource,
    pub offset: u64,
    pub text: String,
    pub done: bool,
}

/// Body-free authority aligned with the items of the same snapshot. Keeping
/// source identity outside Item avoids changing provider-owned item IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCopySources {
    /// Changes only when canonical parent text is rewritten, removed, or reset.
    /// Paging and verified append preserve pending clipboard authority. An
    /// unrelated destructive edit conservatively cancels a pending copy too.
    #[serde(default)]
    pub conversation_revision: u64,
    pub conversation: Vec<Option<TextCopySource>>,
    pub children: std::collections::BTreeMap<String, Vec<Option<TextCopySource>>>,
}

impl Command {
    /// A direct Oh My Pi submission waits for the provider's exact reply.
    pub fn awaits_prompt_receipt(&self, provider: crate::agent::Provider) -> bool {
        provider == crate::agent::Provider::Omp
            && matches!(
                self,
                Self::Prompt {
                    mode: PromptMode::Send,
                    ..
                }
            )
    }

    /// Whether the command gives the provider work: a turn, a reply to its
    /// question, or a queued or provider command it runs.
    ///
    /// Exhaustive on purpose, so that a new command has to be classified.
    pub fn gives_work(&self) -> bool {
        match self {
            Self::ResumeAfterLogin { .. }
            | Self::Prompt { .. }
            | Self::Answer { .. }
            | Self::Compact
            | Self::Slash { .. }
            | Self::StartQueued { .. }
            | Self::Branch { .. }
            | Self::RunScheduled { .. } => true,
            Self::Interrupt
            | Self::StopSubagent { .. }
            | Self::SetModel { .. }
            | Self::SetFastMode { .. }
            | Self::SetPermissionMode { .. }
            | Self::RefreshPermissions
            | Self::UpdatePermissionSettings { .. }
            | Self::DismissPermissionDenial { .. }
            | Self::Refresh
            | Self::LoadEarlier
            | Self::RemoveQueued { .. }
            | Self::SetInterruptMode { .. }
            | Self::ListBranches
            | Self::LoadLater
            | Self::LoadFileChanges { .. }
            | Self::LoadFileChangePatches { .. }
            | Self::ReadTextCopy { .. }
            // The messages it hurries gave their work when they were queued,
            // and asking twice changes nothing.
            | Self::Seek { .. }
            | Self::SendQueuedNow
            // A side question is answered beside the conversation: no turn
            // starts, and nothing the provider does on it lasts.
            | Self::SideQuestion(_)
            // Stopping takes work away, and showing changes nothing. A
            // missed run the reader runs now is handed over by the daemon,
            // as any scheduled run is.
            | Self::StopScheduled(_)
            | Self::RunMissed(_)
            | Self::ShowSchedule(_) => false,
        }
    }

    /// Whether the command is the changed files panel's query of the cached
    /// edit metadata, answered without involving the provider.
    ///
    /// Exhaustive on purpose, so that a new command has to be classified.
    pub fn queries_file_changes(&self) -> bool {
        match self {
            Self::LoadFileChanges { .. } | Self::LoadFileChangePatches { .. } => true,
            Self::ResumeAfterLogin { .. }
            | Self::Prompt { .. }
            | Self::Answer { .. }
            | Self::Compact
            | Self::Slash { .. }
            | Self::StartQueued { .. }
            | Self::Branch { .. }
            | Self::Interrupt
            | Self::StopSubagent { .. }
            | Self::SetModel { .. }
            | Self::SetFastMode { .. }
            | Self::SetPermissionMode { .. }
            | Self::RefreshPermissions
            | Self::UpdatePermissionSettings { .. }
            | Self::DismissPermissionDenial { .. }
            | Self::Refresh
            | Self::LoadEarlier
            | Self::RemoveQueued { .. }
            | Self::SetInterruptMode { .. }
            | Self::ListBranches
            | Self::LoadLater
            | Self::ReadTextCopy { .. }
            | Self::Seek { .. }
            | Self::SendQueuedNow
            | Self::SideQuestion(_)
            | Self::StopScheduled(_)
            | Self::RunMissed(_)
            | Self::ShowSchedule(_)
            | Self::RunScheduled { .. } => false,
        }
    }
}

/// The refusal of a schedule command by a provider cagents keeps no
/// schedule for.
pub const SCHEDULE_UNOWNED: &str = "cagents keeps no schedule for this conversation";

/// What the sender of a message calls one send of it, the same each time it
/// asks: asked again under the same key, the actor reports what became of the
/// first send rather than sending it twice.
pub type DeliveryKey = uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// Verify login on the same live actor without replaying any failed prompt.
    ResumeAfterLogin {
        failure: String,
        expected: Option<crate::account::Identity>,
    },
    Prompt {
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
    },
    Interrupt,
    /// Stops one subagent, addressed by [`Subagent::id`], and nothing else:
    /// the parent's turn and the other subagents carry on.
    StopSubagent {
        id: String,
    },
    Answer {
        request_id: String,
        action: String,
        answers: Vec<Answer>,
    },
    SetModel {
        model: String,
        reasoning: Option<String>,
    },
    SetFastMode {
        enabled: bool,
    },
    SetPermissionMode {
        mode: String,
    },
    RefreshPermissions,
    UpdatePermissionSettings {
        update: PermissionSettingsUpdate,
    },
    DismissPermissionDenial {
        tool_use_id: String,
    },
    Compact,
    Refresh,
    LoadEarlier,
    /// Provider slash commands are sent through its own command dispatcher.
    Slash {
        command: String,
    },
    /// Mutate an authoritative provider queue entry, never a transcript item.
    RemoveQueued {
        id: String,
    },
    StartQueued {
        id: String,
    },
    SetInterruptMode {
        mode: String,
    },
    ListBranches,
    Branch {
        id: Option<String>,
    },
    /// Read the next bounded window of already cached transcript history.
    LoadLater,
    /// Read cached provider edit metadata; never asks the provider to do work.
    LoadFileChanges {
        request_id: u64,
        after: Option<FileChangeKey>,
    },
    LoadFileChangePatches {
        request_id: u64,
        key: FileChangeKey,
        cursor: Option<FilePatchCursor>,
        revision: u64,
    },
    /// Read only the exact Store-owned source prefix; never invokes a provider.
    ReadTextCopy {
        source: TextCopySource,
        offset: u64,
    },
    /// Hand everything queued to the running turn now, without stopping its
    /// subagents or background work. Carried only where
    /// [`Capabilities::send_queued_now`] says so; [`Snapshot::send_now`]
    /// says how it went.
    SendQueuedNow,
    /// Present the cached window around the item at `index`, counted from the
    /// start of the cached conversation; never asks the provider for history.
    Seek {
        index: u64,
    },
    /// Asks a question beside the conversation, answered from its context
    /// without tools and kept out of its history: see [`SideQuestion`]. It
    /// neither waits for nor interrupts a running turn. Carried only where
    /// [`Capabilities::side_questions`] says so; the answer arrives as an
    /// [`Event::SideAnswer`] under the same `id`.
    SideQuestion(SideQuestion),
    /// Stops what the reader chose of the schedule cagents keeps for the
    /// conversation, at once and without a word to its agent. The daemon
    /// carries it out; a client sends it only where
    /// [`Capabilities::stops_schedule`] says so.
    StopScheduled(schedule::Stop),
    /// The schedule the daemon keeps for the conversation, which its actor
    /// shows as the provider's own. Only the daemon sends it.
    ShowSchedule(Schedule),
    /// Runs a prompt the daemon kept on schedule, as the next turn of an idle
    /// conversation: a job's, or with `wakeup` the loop's wakeup's. Only the
    /// daemon sends it.
    RunScheduled {
        prompt: String,
        wakeup: bool,
    },
    /// Runs what the reader chose of the jobs and wakeup that came due while
    /// the conversation's agent had exited ([`ScheduledJob::missed`]), as
    /// soon as the conversation can take it, late. The daemon carries it
    /// out; a client sends it only for what its schedule says was missed.
    RunMissed(schedule::Stop),
}

/// A question asked beside a conversation, the way Claude Code's `/btw` asks
/// one: the provider answers it from the conversation's context in a single
/// reply, uses no tools, and records neither the question nor the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideQuestion {
    /// The asker's name for this question, which its answer carries back.
    pub id: String,
    pub question: String,
    /// The side questions asked before this one in the same thread, oldest
    /// first, so a follow-up can refer to them.
    pub history: Vec<SideExchange>,
}

/// One side question and the answer it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideExchange {
    pub question: String,
    pub answer: String,
}

impl SideQuestion {
    /// Whether `provider` has a native way to answer one at all; whether
    /// this conversation's version of it does is in its
    /// [capabilities](Capabilities::side_questions).
    pub fn native(provider: crate::agent::Provider) -> bool {
        use crate::agent::Provider;
        match provider {
            Provider::Claude | Provider::Codex => true,
            Provider::Antigravity | Provider::Muse | Provider::Omp => false,
        }
    }

    /// Why `provider` can't answer one here, for a person who asked.
    pub fn unavailable(provider: crate::agent::Provider) -> String {
        use crate::agent::Provider;
        let label = provider.label();
        match provider {
            _ if !Self::native(provider) => format!("{label} doesn't support side questions."),
            Provider::Claude => format!(
                "This version of {label} can't answer side questions. Update it to 2.1.268 or later."
            ),
            _ => format!("{label} can't answer side questions in this conversation."),
        }
    }

    /// `provider` refused one for `reason`, said as one sentence. A failure
    /// cagents recognises, such as a usage limit, is said as the transcript
    /// says it; any other reason is the provider's own first sentence, in
    /// its own words.
    pub fn refused(provider: crate::agent::Provider, reason: &str) -> String {
        if let Some(failure) = failure::Failure::parse(provider, reason) {
            return format!("{}.", failure.summary);
        }
        let label = provider.label();
        let headline = failure::headline(reason);
        let first = headline
            .find(". ")
            .map_or(headline, |end| &headline[..end])
            .trim()
            .trim_end_matches(['.', '!', ':'])
            .trim_end();
        if first.is_empty() {
            format!("{label} couldn't answer this side question.")
        } else {
            format!("{label} couldn't answer ({first}).")
        }
    }

    /// The longest question, in bytes, the composer sends.
    pub const MAX_QUESTION: usize = 16 * 1024;
    /// How many earlier exchanges a follow-up carries.
    pub const MAX_HISTORY: usize = 8;
    /// The most bytes of earlier exchanges a follow-up carries.
    pub const MAX_HISTORY_BYTES: usize = 256 * 1024;

    /// Refuses a question no provider should be sent.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.id.is_empty() || self.id.len() > 128 {
            return Err("Malformed side question identifier");
        }
        if self.question.trim().is_empty() {
            return Err("Write a question after /btw");
        }
        if self.question.len() > Self::MAX_QUESTION {
            return Err("This side question is too long");
        }
        let bytes: usize = self
            .history
            .iter()
            .map(|exchange| exchange.question.len() + exchange.answer.len())
            .sum();
        if self.history.len() > Self::MAX_HISTORY || bytes > Self::MAX_HISTORY_BYTES {
            return Err("This side question carries too much earlier conversation");
        }
        Ok(())
    }
}

/// What became of a [`SideQuestion`]. It is shown beside the conversation and
/// never enters its transcript, snapshot or history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideAnswer {
    /// The [`SideQuestion::id`] it answers.
    pub id: String,
    pub outcome: SideOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideOutcome {
    /// The provider's answer, as Markdown.
    Answered(String),
    /// Why there is no answer, in words for the person who asked.
    Failed(String),
}

impl SideAnswer {
    const MAX_TEXT_BYTES: usize = 256 * 1024;

    pub fn answered(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            outcome: SideOutcome::Answered(text.into()),
        }
        .bounded()
    }

    pub fn failed(id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            outcome: SideOutcome::Failed(reason.into()),
        }
        .bounded()
    }

    pub fn bounded(mut self) -> Self {
        self.outcome = match self.outcome {
            SideOutcome::Answered(text) if text.len() > Self::MAX_TEXT_BYTES => {
                SideOutcome::Failed("This side answer exceeds the size limit.".into())
            }
            SideOutcome::Failed(reason) if reason.len() > Self::MAX_TEXT_BYTES => {
                SideOutcome::Failed("The provider's explanation exceeds the size limit.".into())
            }
            outcome => outcome,
        };
        self
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub field: String,
    pub values: Vec<String>,
}

/// An answer given in the person's place, such as the Permission
/// reviewer's. The conversation takes it only while `expected`, exactly as
/// the reviewer read it, is still pending: an answer the person gave first,
/// or a request the provider withdrew or replaced, refuses it with
/// [`REVIEW_SUPERSEDED`]. The answer then goes the way the person's own
/// would, and `note` joins the transcript to say who gave it. Without an
/// answer, only the note is added, while the request is still pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedAnswer {
    pub expected: Request,
    /// A [`Command::Answer`] to `expected`, or none to leave it pending.
    pub answer: Option<Command>,
    /// Whether the reviewer reads its answer as refusing the work, as its
    /// note says. The provider's own reading must agree.
    pub declines: bool,
    pub note: Item,
    /// When the reviewer stops waiting for this answer, in milliseconds since
    /// the epoch. An actor that takes it up later refuses it, so an answer
    /// whose sender gave up never lands after the reviewer is turned off.
    pub expires_at_ms: u64,
}

/// Why a [`ReviewedAnswer`] was refused: its request is no longer pending
/// as it was read.
pub const REVIEW_SUPERSEDED: &str = "The request was already answered or has changed";
/// Why a [`ReviewedAnswer`] was refused: its action grants or refuses more
/// than this one request, which only the person may do.
pub const REVIEW_LASTING: &str = "Only the person can give a lasting permission";
/// Why a [`ReviewedAnswer`] was refused: the provider reads its action the
/// other way from [`ReviewedAnswer::declines`], so its note would mislabel
/// it.
pub const REVIEW_DECLINES_OTHERWISE: &str = "The provider reads this answer the other way";
/// Why a [`ReviewedAnswer`] was refused: it reached the session after its
/// sender stopped waiting for it.
pub const REVIEW_LATE: &str = "The reviewer's answer reached the session too late";

impl ReviewedAnswer {
    /// Whether the answer, if any, answers `expected` and nothing else.
    pub fn is_consistent(&self) -> bool {
        self.answer
            .as_ref()
            .is_none_or(|answer| answers_only(&self.expected, answer))
    }
}

/// The person's answer to a request they read outside its conversation,
/// such as from a phone's notification. The conversation takes it only
/// while `expected`, exactly as they read it, is still pending, refusing it
/// otherwise with [`REVIEW_SUPERSEDED`]; and only for this one request,
/// refusing a lasting permission with [`ANSWER_LASTING`], which is given in
/// the conversation, and any action the provider reads as neither allowing
/// nor refusing it with [`ANSWER_NOT_PLAIN`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAnswer {
    pub expected: Request,
    /// A [`Command::Answer`] to `expected`.
    pub answer: Command,
    /// When the sender stops waiting for it, in milliseconds since the
    /// epoch; refused with [`ANSWER_LATE`] after.
    pub expires_at_ms: u64,
}

impl PendingAnswer {
    /// Whether the answer answers `expected` and nothing else.
    pub fn is_consistent(&self) -> bool {
        answers_only(&self.expected, &self.answer)
    }
}

/// Whether `answer` answers `expected` with an action it offers.
fn answers_only(expected: &Request, answer: &Command) -> bool {
    match answer {
        Command::Answer {
            request_id, action, ..
        } => {
            *request_id == expected.id && expected.actions.iter().any(|choice| choice.id == *action)
        }
        _ => false,
    }
}

/// Why a [`PendingAnswer`] was refused: its action grants or refuses more
/// than this one request, or approves a plan into a mode that edits
/// unasked.
pub const ANSWER_LASTING: &str =
    "A lasting permission or a wider permission mode can only be given in the conversation";
/// Why a [`PendingAnswer`] was refused: its action neither allows nor
/// refuses this one request as the provider reads it, as one that ends the
/// turn does.
pub const ANSWER_NOT_PLAIN: &str =
    "Only allowing or refusing this one request can be answered outside the conversation";
/// Why a [`PendingAnswer`] may or may not have reached the provider: the
/// conversation took it but did not confirm it in time.
pub const ANSWER_UNCONFIRMED: &str =
    "The session didn't confirm the answer in time; it may or may not have been given";
/// Why a [`PendingAnswer`] was refused: it reached the session after its
/// sender stopped waiting for it.
pub const ANSWER_LATE: &str = "The answer reached the session too late";

/// Permission metadata supplied by the provider, without unrelated settings
/// such as environment variables, hooks, or account credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSettings {
    pub rules: Vec<PermissionRule>,
    pub environment: Vec<PermissionEnvironment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionBehavior {
    Allow,
    Ask,
    Deny,
}

impl PermissionBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub behavior: PermissionBehavior,
    pub rule: String,
    /// Claude source identity. Only `flagSettings` is editable in this view.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionEnvironment {
    pub text: String,
    pub source: String,
}

/// Changes affect this running conversation's flag settings, never files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionSettingsUpdate {
    AddRule {
        behavior: PermissionBehavior,
        rule: String,
    },
    RemoveRule {
        behavior: PermissionBehavior,
        rule: String,
    },
    AddEnvironment {
        text: String,
    },
    RemoveEnvironment {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
    System,
}
/// Where an assistant message sits within its turn.
///
/// Providers narrate continuously while they work and only a small fraction of
/// what they emit is the answer to the question. Measured over this
/// workstation's own Codex history, 101 227 assistant messages were commentary
/// against 13 750 final answers. A transcript that renders both identically
/// buries the answer in the narration, so the distinction has to reach the
/// view rather than being flattened away in the adapter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// The answer a turn was asked for.
    #[default]
    Final,
    /// Progress narration emitted while the turn is still working.
    Commentary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum ToolStatus {
    Running,
    Succeeded,
    Failed,
    Denied,
    /// Ended before it finished: cancelled by the user, interrupted with the
    /// work that started it, or cut short because its provider stopped.
    Stopped,
    /// A delegated agent that stopped with background work of its own still
    /// running. It's alive and what it has reported may be interim: it
    /// reports again when that work ends, which, for a server it started,
    /// may be never. Its conversation reads as working, not finished, though
    /// nothing is asked of the person. A later notice settles it, any sign
    /// of life returns it to `Running`, and a Stop or the provider exiting
    /// ends it as `Stopped`. Its parent's turn ending doesn't change it.
    Waiting,
    /// An earlier or superseded run that has no current work to wait for.
    /// Its transcript retains the outcome, when one was recorded. Unlike
    /// `Stopped`, this does not claim someone cancelled the run.
    Ended,
}

/// As derived, except that a client from before `Waiting` was added is sent
/// `Running`: the agent hasn't finished.
impl Serialize for ToolStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let status = match self {
            Self::Waiting
                if crate::terminal_ipc::encoding_before(
                    crate::terminal_ipc::WAITING_TOOL_STATUS,
                ) =>
            {
                Self::Running
            }
            Self::Ended
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::ENDED_TOOL_STATUS) =>
            {
                Self::Stopped
            }
            status => *status,
        };
        let name = match status {
            Self::Running => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Denied => "Denied",
            Self::Stopped => "Stopped",
            Self::Waiting => "Waiting",
            Self::Ended => "Ended",
        };
        serializer.serialize_unit_variant("ToolStatus", status as u32, name)
    }
}

/// Characters of a task kept in its short name.
const SHORT_NAME_CHARS: usize = 60;

/// The first non-empty line of the first text that has one, cut to the
/// length a list of names can show.
pub(crate) fn short_name<'a>(texts: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let line = texts
        .into_iter()
        .find_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))?;
    let mut chars = line.chars();
    let mut name: String = chars.by_ref().take(SHORT_NAME_CHARS).collect();
    if chars.next().is_some() {
        name.push('…');
    }
    Some(name)
}

impl Subagent {
    /// Whether it holds its conversation apart from the turn: it runs in the
    /// background, or waits on background work of its own.
    pub fn outlives_turn(&self) -> bool {
        self.status == ToolStatus::Waiting || self.background && self.is_live()
    }
}

impl ToolStatus {
    /// Whether the agent or tool has yet to end.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }
}

/// What a shell command was actually for.
///
/// Providers classify their own command invocations, which is what lets a
/// transcript say "Read src/app.rs" instead of reprinting an argv. Anything a
/// provider does not classify stays [`CommandAction::Run`] and is shown as the
/// command it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandAction {
    #[default]
    Run,
    Read,
    Search,
    List,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    Added,
    Deleted,
    Updated,
    /// `from` is the pre-rename path; the change's own path is the new one.
    Renamed {
        from: String,
    },
}

/// What a patch's hunk ranges count from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineOrigin {
    /// Positions in the file: line 12 of the patch is line 12 of the file.
    File,
    /// Not known to be file positions, such as the start of the text a Claude
    /// `Edit` searches for, which can be anywhere in the file. The lines'
    /// order and context hold; their numbers don't say where they are. A
    /// patch whose origin was not recorded is read this way.
    #[default]
    Excerpt,
}

/// One file's worth of a provider's edit, carrying the patch rather than a
/// rendering of it so the view can use the repository pane's diff canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    /// Unified diff for this path alone.
    pub diff: String,
    /// What the diff's line numbers count from. Absent from an older record
    /// or source, which said nothing about it.
    #[serde(default)]
    pub lines: LineOrigin,
}

#[cfg(feature = "host")]
impl FileChange {
    pub fn confirm(&mut self, updated: bool, diff: Option<String>) -> bool {
        let kind_changed = updated && self.kind != ChangeKind::Updated;
        if kind_changed {
            self.kind = ChangeKind::Updated;
        }
        let patch_changed = diff.is_some_and(|diff| {
            let changed = self.lines != LineOrigin::File || self.diff != diff;
            self.diff = diff;
            self.lines = LineOrigin::File;
            changed
        });
        kind_changed || patch_changed
    }
}

/// As derived, except that a client from before [`LineOrigin`] is sent the
/// fields it decodes.
impl Serialize for FileChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::serialize(self, serializer);
        }
        #[derive(Serialize)]
        #[serde(rename = "FileChange")]
        struct Before<'a> {
            path: &'a str,
            kind: &'a ChangeKind,
            diff: &'a str,
        }
        Before {
            path: &self.path,
            kind: &self.kind,
            diff: &self.diff,
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a source before [`LineOrigin`] has no
/// origin to read and is taken as an excerpt.
impl<'de> Deserialize<'de> for FileChange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::deserialize(deserializer);
        }
        #[derive(Deserialize)]
        #[serde(rename = "FileChange")]
        struct Before {
            path: String,
            kind: ChangeKind,
            diff: String,
        }
        let Before { path, kind, diff } = Before::deserialize(deserializer)?;
        Ok(Self {
            path,
            kind,
            diff,
            lines: LineOrigin::Excerpt,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileChangeReply {
    Files(FileChangesSummary),
    Patches(FileChangePage),
}

/// Changes belong to the conversation or to an explicitly named delegate.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FileChangeSource {
    Conversation,
    Subagent { id: String },
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileChangeKey {
    pub source: FileChangeSource,
    pub path: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeSummary {
    pub ownership_unverified: bool,
    /// Absolute opening pathname from a known provider cwd (or absolute
    /// report). Parent traversal is preserved; this is not filesystem identity.
    pub resolved_path: Option<String>,
    pub revision: u64,
    pub key: FileChangeKey,
    pub kind: ChangeKind,
    pub succeeded: u64,
    pub pending: u64,
    pub failed: u64,
    /// Sum of reported successful patch edits, not a net repository diff.
    /// None when any successful patch lacks recognizable unified hunks.
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    /// Replayed contributions whose ownership this process did not observe.
    /// These may be inherited by a fork; they are not this run's edits.
    pub imported: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangesCoverage {
    pub has_unloaded_history: bool,
    pub has_imported_history: bool,
    pub has_incomplete_delegated_history: bool,
    pub has_uncached_changes: bool,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangesSummary {
    pub request_id: u64,
    pub revision: u64,
    pub files: Vec<FileChangeSummary>,
    pub total_files: usize,
    pub applied_files: usize,
    pub has_more: bool,
    pub coverage: FileChangesCoverage,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePatchCursor {
    pub ordinal: i64,
    pub file_index: usize,
    pub offset: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct FileChangePatch {
    pub ownership_unverified: bool,
    pub item_id: String,
    pub kind: ChangeKind,
    pub status: ToolStatus,
    pub imported: bool,
    pub offset: usize,
    pub total_bytes: usize,
    pub diff: String,
    /// What the edit's line numbers count from, as [`FileChange::lines`].
    #[serde(default)]
    pub lines: LineOrigin,
}

/// The fields of a [`FileChangePatch`] before [`LineOrigin`], in order.
#[derive(Serialize, Deserialize)]
#[serde(rename = "FileChangePatch")]
struct PatchBefore<Text, Kind> {
    ownership_unverified: bool,
    item_id: Text,
    kind: Kind,
    status: ToolStatus,
    imported: bool,
    offset: usize,
    total_bytes: usize,
    diff: Text,
}

/// As derived, except that a client from before [`LineOrigin`] is sent the
/// fields it decodes.
impl Serialize for FileChangePatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::serialize(self, serializer);
        }
        PatchBefore {
            ownership_unverified: self.ownership_unverified,
            item_id: self.item_id.as_str(),
            kind: &self.kind,
            status: self.status,
            imported: self.imported,
            offset: self.offset,
            total_bytes: self.total_bytes,
            diff: self.diff.as_str(),
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a source before [`LineOrigin`] is taken
/// as an excerpt.
impl<'de> Deserialize<'de> for FileChangePatch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::deserialize(deserializer);
        }
        let before = PatchBefore::<String, ChangeKind>::deserialize(deserializer)?;
        Ok(Self {
            ownership_unverified: before.ownership_unverified,
            item_id: before.item_id,
            kind: before.kind,
            status: before.status,
            imported: before.imported,
            offset: before.offset,
            total_bytes: before.total_bytes,
            diff: before.diff,
            lines: LineOrigin::Excerpt,
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangePage {
    pub request_id: u64,
    pub key: FileChangeKey,
    pub revision: u64,
    pub patches: Vec<FileChangePatch>,
    pub next: Option<FilePatchCursor>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemContent {
    Text {
        text: String,
        thinking: bool,
        /// Defaulted so transcripts stored before phases existed still load.
        #[serde(default)]
        phase: Phase,
    },
    /// A shell command the provider ran on the user's behalf.
    Command {
        /// What the command was applied to, or the provider's own summary of
        /// it: `src/app.rs` for a read, `TODO in src` for a search, `Run the
        /// tests` for a shell command the provider described. The view puts
        /// the verb `action` implies in front, so the label carries none.
        /// Empty when the provider offered nothing, in which case the view
        /// falls back to `command`.
        label: String,
        command: String,
        working_directory: String,
        action: CommandAction,
        status: ToolStatus,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
        output: String,
    },
    /// A provider edit, one entry per touched path.
    Changes {
        changes: Vec<FileChange>,
        status: ToolStatus,
    },
    WebSearch {
        query: String,
        results: Vec<SearchResult>,
    },
    /// Every other tool call, including MCP. The fallback that keeps an
    /// unrecognized provider item renderable instead of dropped.
    Tool {
        name: String,
        input: String,
        output: String,
        status: ToolStatus,
    },
    Image {
        path: String,
        description: String,
        #[serde(default)]
        reference: Option<ImageReference>,
    },
    /// Something another agent or the provider harness delivered to this
    /// conversation: a report, a message, a background-work notice, or where
    /// the provider compacted its context, with the summary that replaced it.
    ///
    /// It can arrive in the user's slot and the agent acts on it as on a
    /// prompt; a compaction uses the System role. The user did not write
    /// either. Typesetting it as their own
    /// message, wrapped in the framing the harness adds for the model,
    /// made the transcript read as though they had.
    Delivery {
        kind: DeliveryKind,
        /// The name the sender goes by: a subagent's type, a teammate's or a
        /// session's name. Empty when it has none.
        from: String,
        /// An opaque identifier telling this sender apart from others of the
        /// same name, such as a subagent's task ID. Empty when there is none.
        sender: String,
        /// A one-line account of the delivery: the harness's own, such as
        /// `Agent "Review" finished`, or the one a teammate wrote for its
        /// message. Empty when there is none.
        summary: String,
        /// A report/message with harness framing removed, a notice's quoted
        /// output, or a compaction's summary retained verbatim.
        body: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryKind {
    /// A delegated agent's final report to the conversation that started it.
    Report,
    /// A message from a teammate or another session.
    Message,
    /// A provider/harness notice, including background-work events and
    /// compaction. An empty sender makes no agent-origin claim.
    Notice,
}

impl DeliveryKind {
    /// The words a delivery's heading opens with; a notice's own summary
    /// stands in their place.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Report => "Report from",
            Self::Message => "Message from",
            Self::Notice => "",
        }
    }
}

/// The summary of the notice that marks where the person stopped a turn.
/// It says who stopped it, so it neither repeats the stopped step's own
/// "Stopped" just above it nor reads as the agent giving up.
pub const STOPPED_NOTICE: &str = "You stopped this turn";

/// The status detail of a conversation whose last turn was stopped before it
/// finished, whichever provider ran it.
pub const TURN_INTERRUPTED: &str = "Turn interrupted";

/// The status detail of a conversation whose last turn ended without its
/// provider saying how: its work may have finished, partly or not at all.
///
/// Clients read it from a snapshot's `detail`, as they read
/// [`TURN_INTERRUPTED`]; an older client takes it for an ordinary finish.
pub const TURN_OUTCOME_UNKNOWN: &str = "Turn outcome unknown";

/// Evidence kept when a turn settled without a confirmed provider outcome.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownTurnOutcome {
    pub finished_at: u64,
    #[serde(default)]
    pub stopped_by_reader: bool,
}

/// What a person can ask a conversation whose last turn ended with
/// [`TURN_OUTCOME_UNKNOWN`]: to look at what it got done before going on,
/// rather than repeat work that may already have happened.
pub const CHECK_AND_CONTINUE: &str = "Your last turn ended without reporting whether it finished. Check what you had already done, then carry on from where you left off.";

/// The status detail of a turn the provider has been asked to stop and has
/// not yet ended. It takes no message meanwhile: what is queued waits for
/// the turn to stop.
///
/// Clients read it from a snapshot's `detail` to tell a stopping turn from a
/// working one, so it is part of the wire contract: changing it leaves an
/// older client offering Send now to a turn that cannot take it.
pub const TURN_STOPPING: &str = "Stopping";

/// Where the person stopped a turn: a quiet marker in the timeline, in place
/// of the provider's own record of the interruption, which reads as a
/// message the person never typed or as a failure when nothing failed.
pub fn stopped_notice(id: String) -> Item {
    Item {
        id,
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: STOPPED_NOTICE.into(),
            body: String::new(),
        },
        started_at: None,
        at: None,
    }
}

/// What the daemon asks a conversation, in place of a run's own prompt, to
/// carry on the turn a cagents update stopped. The provider records it in
/// the user's slot, as it records any prompt.
pub const CONTINUE_AFTER_UPDATE: &str = "cagents was updated while you were working on this, and the update stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off.";

/// The summary of the notice that stands for [`CONTINUE_AFTER_UPDATE`].
pub const CONTINUED_AFTER_UPDATE_NOTICE: &str = "Carried on after the cagents update";

/// A prompt cagents itself sent a conversation, as the notice a reader sees
/// in its place: the person did not write it, so it must not read as their
/// message. Its words stay in the notice's body for whoever opens it.
///
/// Messages between agents are the courier's, which seals them, so this
/// recognizes only prompts that name no sender. A person who types one of
/// these prompts word for word sees it as cagents' own, which claims
/// nothing about anyone else.
pub fn internal_prompt(item: &Item) -> Option<ItemContent> {
    let ItemContent::Text {
        text,
        thinking: false,
        ..
    } = &item.content
    else {
        return None;
    };
    if item.role != Role::User || text.trim() != CONTINUE_AFTER_UPDATE {
        return None;
    }
    Some(ItemContent::Delivery {
        kind: DeliveryKind::Notice,
        from: String::new(),
        sender: String::new(),
        summary: CONTINUED_AFTER_UPDATE_NOTICE.into(),
        body: CONTINUE_AFTER_UPDATE.into(),
    })
}

/// As [`internal_prompt`], in place. Whether `item` was one.
pub fn recognize_internal_prompt(item: &mut Item) -> bool {
    match internal_prompt(item) {
        Some(content) => {
            item.content = content;
            true
        }
        None => false,
    }
}

/// Whether `content` is the marker [`stopped_notice`] makes.
pub fn is_stopped_notice(content: &ItemContent) -> bool {
    matches!(
        content,
        ItemContent::Delivery { kind: DeliveryKind::Notice, from, sender, summary, body }
            if summary == STOPPED_NOTICE && body.is_empty() && from.is_empty() && sender.is_empty()
    )
}

/// Who sent a delivery, as one phrase: its name, or failing that its
/// identifier, which is shortened because a task ID is only ever needed to
/// tell two senders apart at a glance.
pub fn delivery_sender(from: &str, sender: &str) -> String {
    let short: String = sender.chars().take(8).collect();
    match (from.is_empty(), short.is_empty()) {
        (false, _) => from.into(),
        (true, false) => format!("agent {short}"),
        (true, true) => "another agent".into(),
    }
}

/// A delivery's heading as plain text. A named sender leads, followed by
/// the summary it wrote, as in `Message from tester: Suite passes`; an
/// unnamed one is described by the harness's own summary where it wrote one,
/// such as `Agent "Review" finished`, and otherwise by its identifier.
pub fn delivery_heading(kind: DeliveryKind, from: &str, sender: &str, summary: &str) -> String {
    match (kind, from.is_empty(), summary.is_empty()) {
        (DeliveryKind::Notice, _, false) | (_, true, false) => summary.into(),
        (DeliveryKind::Notice, _, true) => "Background work changed state".into(),
        (_, false, false) => format!("{} {from}: {summary}", kind.verb()),
        (_, _, true) => format!("{} {}", kind.verb(), delivery_sender(from, sender)),
    }
}

impl ItemContent {
    /// Byte cost of the payload, which is what an adapter charges an item
    /// against its per-item ceiling before the item reaches the store.
    pub fn byte_len(&self) -> usize {
        fn diff_bytes(changes: &[FileChange]) -> usize {
            changes.iter().fold(0, |total, change| {
                total
                    .saturating_add(change.path.len())
                    .saturating_add(change.diff.len())
            })
        }
        match self {
            Self::Text { text, .. } => text.len(),
            Self::Command {
                label,
                command,
                working_directory,
                output,
                ..
            } => label
                .len()
                .saturating_add(command.len())
                .saturating_add(working_directory.len())
                .saturating_add(output.len()),
            Self::Changes { changes, .. } => diff_bytes(changes),
            Self::WebSearch { query, results } => {
                results.iter().fold(query.len(), |total, result| {
                    total
                        .saturating_add(result.title.len())
                        .saturating_add(result.url.len())
                        .saturating_add(result.snippet.len())
                })
            }
            Self::Tool {
                name,
                input,
                output,
                ..
            } => name
                .len()
                .saturating_add(input.len())
                .saturating_add(output.len()),
            Self::Image {
                path,
                description,
                reference,
            } => path.len().saturating_add(description.len()).saturating_add(
                reference.as_ref().map_or(0, |r| {
                    r.name
                        .len()
                        .saturating_add(r.sha256.len())
                        .saturating_add(96)
                }),
            ),
            Self::Delivery {
                from,
                sender,
                summary,
                body,
                ..
            } => from
                .len()
                .saturating_add(sender.len())
                .saturating_add(summary.len())
                .saturating_add(body.len()),
        }
    }

    /// Whether the item is something the agent did rather than something it
    /// wrote.
    ///
    /// Steps collapse into a group's activity strip, one click-to-open row
    /// each. Text never does, reasoning included: filing a paragraph of
    /// reasoning behind a row captioned "Thinking" hid the one part of a
    /// turn that explains why the agent did what it did, and made the
    /// transcript an accordion the reader had to operate to read prose.
    pub fn is_step(&self) -> bool {
        match self {
            Self::Command { .. }
            | Self::Changes { .. }
            | Self::WebSearch { .. }
            | Self::Tool { .. } => true,
            Self::Text { .. } | Self::Image { .. } | Self::Delivery { .. } => false,
        }
    }

    pub fn status(&self) -> Option<ToolStatus> {
        match self {
            Self::Command { status, .. }
            | Self::Changes { status, .. }
            | Self::Tool { status, .. } => Some(*status),
            Self::Text { .. }
            | Self::WebSearch { .. }
            | Self::Image { .. }
            | Self::Delivery { .. } => None,
        }
    }

    pub fn status_mut(&mut self) -> Option<&mut ToolStatus> {
        match self {
            Self::Command { status, .. }
            | Self::Changes { status, .. }
            | Self::Tool { status, .. } => Some(status),
            Self::Text { .. }
            | Self::WebSearch { .. }
            | Self::Image { .. }
            | Self::Delivery { .. } => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Unix milliseconds when this item was first observed. Unlike `at`,
    /// this remains stable while text and tool output stream. Replayed items
    /// without a known start retain `None`.
    #[serde(default)]
    pub started_at: Option<u64>,
    pub id: String,
    pub role: Role,
    pub content: ItemContent,
    /// Unix milliseconds when the daemon last saw this item change, which is
    /// when it finished for an item that is no longer being written to.
    #[serde(default)]
    pub at: Option<u64>,
}

impl Item {
    /// Whether this is a later part of an item too long for one, which is still
    /// a single thing the provider did or said.
    #[cfg(feature = "host")]
    pub fn continues_paged_item(&self) -> bool {
        TranscriptPart::parse(&self.id).is_some()
    }

    /// Settle an existing tool row using the authoritative parts of its result.
    #[cfg(feature = "host")]
    pub fn settle_tool(
        &mut self,
        status: ToolStatus,
        exit_code: Option<i32>,
        detail: Option<ToolSettlementDetail>,
        at: Option<u64>,
    ) -> bool {
        let Some(current) = self.content.status_mut() else {
            return false;
        };
        let mut changed = *current != status;
        *current = status;
        if let ItemContent::Command {
            exit_code: current, ..
        } = &mut self.content
            && exit_code.is_some()
            && *current != exit_code
        {
            *current = exit_code;
            changed = true;
        }
        changed |= match (detail, &mut self.content) {
            (
                Some(ToolSettlementDetail::Output(output)),
                ItemContent::Command {
                    output: current, ..
                }
                | ItemContent::Tool {
                    output: current, ..
                },
            ) if *current != output => {
                *current = output;
                true
            }
            (
                Some(ToolSettlementDetail::CommandSummary(summary)),
                ItemContent::Command {
                    action: CommandAction::Run,
                    output,
                    ..
                },
            ) if output.is_empty() && !summary.is_empty() => {
                *output = summary;
                true
            }
            (
                Some(ToolSettlementDetail::EditApplied { updated, diff }),
                ItemContent::Changes { changes, .. },
            ) => {
                if let [change] = changes.as_mut_slice() {
                    change.confirm(updated, diff)
                } else {
                    false
                }
            }
            (
                Some(ToolSettlementDetail::EditFailed {
                    name,
                    input,
                    output,
                }),
                content @ ItemContent::Changes { .. },
            ) => {
                let input = input.unwrap_or_else(|| {
                    let ItemContent::Changes { changes, .. } = content else {
                        unreachable!();
                    };
                    serde_json::json!({
                        "file_path": changes.first().map(|change| change.path.as_str())
                    })
                    .to_string()
                });
                *content = ItemContent::Tool {
                    name,
                    input,
                    output,
                    status,
                };
                true
            }
            _ => false,
        };
        if changed {
            self.started_at = self.started_at.or(self.at).or(at);
            self.at = at;
        }
        changed
    }

    /// Bodies whose complete canonical bytes can be copied through the owned
    /// transcript source. Provider context uses the same field as ordinary
    /// prose; other deliveries retain their existing presentation copy rules.
    pub fn logical_copy_body(&self) -> Option<&str> {
        match &self.content {
            ItemContent::Text { text, .. } => Some(text),
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                body,
                ..
            } if self.role == Role::System => Some(body),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub description: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Field {
    pub id: String,
    /// A short header naming the field, such as "Report"; empty when the
    /// provider gives none. Readers show it small, above the description.
    pub label: String,
    /// What the field asks, such as "Which crash report should I start
    /// with?", or more words about what the label names.
    pub description: String,
    pub choices: Vec<Choice>,
    pub multiple: bool,
    pub secret: bool,
    pub initial: String,
    /// The answer is one of `choices` (or, when `multiple`, some of them)
    /// and nothing else, so the reader is offered no box to type one in.
    /// A field without choices takes typed text whatever this says.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_choices_only"
    )]
    pub choices_only: bool,
}

/// Omit the choices-only flag from a client before the protocol that added it.
impl Serialize for Field {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// A field from a source before the choices-only flag takes typed text.
impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::CHOICES_ONLY) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}
/// What the provider is asking the reader to do, independent of its RPC envelope.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RequestKind {
    /// Authorize a tool action or additional permissions. Never submit on Enter.
    #[default]
    Approval,
    /// Answer an ordinary question, including a yes/no confirmation.
    Question,
    /// Provider-managed elicitation or consent. Explicit decisions remain required.
    Consent,
    /// Review the plan the agent made in plan mode before it carries it out.
    /// The description is the plan, in Markdown. Approving it lets the agent
    /// act, in the permission mode its action names (see
    /// [`plan_approval_mode`]), so it grants as an approval does; the one
    /// declining action keeps the agent planning.
    Plan,
}

/// As derived, except that a client from before plan requests is sent a plan
/// as the approval it is, which that client answers the same way.
impl Serialize for RequestKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let kind = match self {
            Self::Plan
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::PLAN_REQUESTS) =>
            {
                Self::Approval
            }
            kind => *kind,
        };
        let name = match kind {
            Self::Approval => "Approval",
            Self::Question => "Question",
            Self::Consent => "Consent",
            Self::Plan => "Plan",
        };
        serializer.serialize_unit_variant("RequestKind", kind as u32, name)
    }
}

/// The [`Field`] of an approval in which the person tells the agent why
/// they refuse, or what to do instead. Optional, and sent to the agent only
/// with the request's [`DENY`] action; any other action takes it empty. A
/// provider offers it where its refusal carries a message.
pub const DENIAL_NOTE: &str = "denial_note";

/// The action that refuses an approval, and sends its [`DENIAL_NOTE`].
pub const DENY: &str = "deny";

/// The prefix of a [plan request](RequestKind::Plan)'s approving actions,
/// which name the permission mode the agent carries the plan out in, as
/// `approve:acceptEdits`.
pub const PLAN_APPROVAL: &str = "approve:";

/// The permission mode a plan request's `action` approves the plan in, as
/// the provider's mode picker names it, or `None` for an action that does
/// not approve it.
pub fn plan_approval_mode(action: &str) -> Option<&str> {
    action
        .strip_prefix(PLAN_APPROVAL)
        .filter(|mode| !mode.is_empty())
}

/// The pending request that says what the agent waits on: the first of
/// those that hold it up most. A permission holds the agent up mid-action,
/// so it outranks a plan, which holds it up before it acts; either outranks
/// a question asked between actions, which says more than a wait that is
/// neither. The session's activity is this request's [`Request::wait`], and
/// its one-line summary and notification describe this request too, so a
/// list never says "needs your approval" over a question.
pub fn leading_request(requests: &[Request]) -> Option<&Request> {
    let rank = |request: &Request| match request.wait() {
        ActivityState::Approval => 3,
        ActivityState::Plan => 2,
        ActivityState::Question => 1,
        _ => 0,
    };
    requests
        .iter()
        .fold(None, |best: Option<&Request>, request| match best {
            Some(best) if rank(best) >= rank(request) => Some(best),
            _ => Some(request),
        })
}

impl Request {
    /// What the agent waits on the user for while this request is open.
    pub fn wait(&self) -> ActivityState {
        match self.kind {
            RequestKind::Approval => ActivityState::Approval,
            RequestKind::Plan => ActivityState::Plan,
            RequestKind::Question => ActivityState::Question,
            // Mostly a server's form to fill in (an MCP elicitation): input,
            // not a permission, so it is not named as either.
            RequestKind::Consent => ActivityState::Waiting,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Old JSON snapshots remain conservative; postcard peers use a matched version.
    #[serde(default)]
    pub kind: RequestKind,
    pub id: String,
    pub title: String,
    pub description: String,
    pub fields: Vec<Field>,
    /// Explicit provider decisions; no implicit approval or permissive default.
    pub actions: Vec<Choice>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveModel {
    pub id: String,
    pub label: String,
    pub reasoning: Option<String>,
    pub default_reasoning: Option<String>,
    /// Provider-advertised aliases resolved to this concrete model ID.
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub label: String,
    pub reasoning: Vec<String>,
}

impl Model {
    /// One entry of the `models` Claude Code's `initialize` control response
    /// lists, which both a conversation and an account probe receive.
    pub fn from_claude(value: &serde_json::Value) -> Option<Self> {
        let id = value["value"].as_str()?;
        Some(Self {
            id: id.into(),
            label: value["displayName"].as_str().unwrap_or(id).into(),
            reasoning: strings(value["supportedEffortLevels"].as_array(), |effort| {
                effort.as_str()
            }),
        })
    }

    /// Name the model Claude's default menu choice resolves to while keeping
    /// its alias and command ID recognizable in every catalog consumer.
    pub fn resolve_claude_labels(models: &mut [Self], values: &[serde_json::Value]) {
        for model in models.iter_mut().filter(|model| model.id == "default") {
            let Some(resolved) = values.iter().find_map(|value| {
                (value["value"].as_str() == Some(model.id.as_str()))
                    .then(|| value["resolvedModel"].as_str())
                    .flatten()
            }) else {
                continue;
            };
            let label = Self::claude_model_label(values, resolved);
            model.label = format!("Default ({label})");
        }
    }

    /// A concrete Claude model's canonical name, independent of whichever
    /// menu alias selected it. Special aliases may resolve to another family.
    pub fn claude_model_label(values: &[serde_json::Value], resolved: &str) -> String {
        let family = resolved
            .strip_prefix("claude-")
            .and_then(|id| id.split('-').next());
        values
            .iter()
            .find(|value| value["value"].as_str() == Some(resolved))
            .or_else(|| {
                family.and_then(|family| {
                    values.iter().find(|value| {
                        value["value"].as_str() == Some(family)
                            && value["resolvedModel"].as_str() == Some(resolved)
                    })
                })
            })
            .and_then(|value| value["displayName"].as_str())
            .unwrap_or(resolved)
            .to_owned()
    }

    /// One entry of the Codex app server's `model/list` page.
    ///
    /// An entry that does not describe its efforts, or does not name itself
    /// for the picker, is still a model the user can select, so only the
    /// unreadable parts are dropped; an entry without an ID is not a model.
    pub fn from_codex(value: &serde_json::Value) -> Option<Self> {
        let id = value["model"].as_str()?;
        Some(Self {
            id: id.into(),
            label: value["displayName"].as_str().unwrap_or(id).into(),
            reasoning: strings(value["supportedReasoningEfforts"].as_array(), |effort| {
                effort["reasoningEffort"].as_str()
            }),
        })
    }
}

#[cfg(test)]
mod model_label_tests {
    use super::{ActiveModel, Model};
    use serde_json::json;

    #[test]
    fn legacy_active_model_json_defaults_to_no_reported_aliases() {
        let model: ActiveModel = serde_json::from_value(json!({
            "id":"claude-sonnet-5-5","label":"Sonnet 5.5",
            "reasoning":"high","default_reasoning":null
        }))
        .unwrap();
        assert!(model.aliases.is_empty());
    }

    #[test]
    fn unresolved_custom_model_does_not_take_a_malformed_alias_label() {
        let entries = json!([{"resolvedModel":"custom-model","displayName":"Unidentified alias"}]);
        assert_eq!(
            Model::claude_model_label(entries.as_array().unwrap(), "custom-model"),
            "custom-model"
        );
    }

    #[test]
    fn default_alias_uses_a_resolved_peer_label_or_the_reported_id() {
        for (entries, expected) in [
            (
                json!([
                    {"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)"},
                    {"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus 5.5"}
                ]),
                "Default (Opus 5.5)",
            ),
            (
                json!([
                    {"value":"default","resolvedModel":"claude-sonnet-5-5","displayName":"Default (recommended)"},
                    {"value":"opusplan","resolvedModel":"claude-sonnet-5-5","displayName":"Opus Plan"},
                    {"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet 5.5"}
                ]),
                "Default (Sonnet 5.5)",
            ),
            (
                json!([
                    {"value":"default","resolvedModel":"claude-unknown-6","displayName":"Default (recommended)"}
                ]),
                "Default (claude-unknown-6)",
            ),
            (
                json!([
                    {"value":"default","displayName":"Default (recommended)"}
                ]),
                "Default (recommended)",
            ),
        ] {
            let entries = entries.as_array().unwrap();
            let mut models = entries
                .iter()
                .filter_map(Model::from_claude)
                .collect::<Vec<_>>();
            Model::resolve_claude_labels(&mut models, entries);
            assert_eq!(models[0].id, "default");
            assert_eq!(models[0].label, expected);
        }
    }
}

fn strings(
    values: Option<&Vec<serde_json::Value>>,
    read: impl Fn(&serde_json::Value) -> Option<&str>,
) -> Vec<String> {
    values
        .into_iter()
        .flatten()
        .filter_map(read)
        .map(str::to_owned)
        .collect()
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

impl SlashCommand {
    /// Whether `name` names this command. Case and a leading `/` don't
    /// matter, because some providers prefix their own names with one and a
    /// person typing from memory may write either.
    pub fn named(&self, name: &str) -> bool {
        self.name
            .trim_start_matches('/')
            .eq_ignore_ascii_case(name.trim_start_matches('/'))
    }
}
/// Something the provider will do on request that is not one of its own
/// commands: a repository skill, a saved prompt, a workflow.
///
/// The invocation is carried rather than derived from the name because each
/// provider spells it differently. Codex acts on a skill named in the message
/// text as `$Name`, which is not a command dispatch at all, so a client that
/// assumed a leading slash would send something the provider ignores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub invocation: String,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Capabilities {
    pub steer: bool,
    pub queue: bool,
    pub attachments: bool,
    pub compact: bool,
    pub model_selection: bool,
    pub reasoning_selection: bool,
    #[serde(default)]
    pub fast_mode: bool,
    pub permission_modes: Vec<String>,
    pub skill_reach: SkillReach,
    #[serde(default)]
    pub queue_remove: bool,
    #[serde(default)]
    pub queue_start: bool,
    #[serde(default)]
    pub interrupt_modes: Vec<String>,
    #[serde(default)]
    pub branch: bool,
    /// Whether [`Command::StopSubagent`] is carried by the provider.
    #[serde(default)]
    pub stop_subagent: bool,
    /// Whether the provider's interrupt also stops subagents running in the
    /// background, rather than only the turn and the work inside it.
    #[serde(default)]
    pub interrupt_stops_background: bool,
    /// Whether [`Command::SendQueuedNow`] is carried: the provider can hand
    /// what is queued to a turn blocked on long work without stopping the
    /// work.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_send_queued_now"
    )]
    pub send_queued_now: bool,
    /// Whether what is queued when a turn is stopped or refused waits for
    /// the reader, who can send it with [`Command::SendQueuedNow`] or start
    /// one message of it, rather than starting the next turn by itself.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_queue_holds"
    )]
    pub queue_holds: bool,
    /// Whether [`Command::SideQuestion`] is carried: the provider can answer
    /// a question from the conversation's context beside it, without tools
    /// and without recording it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_side_questions"
    )]
    pub side_questions: bool,
    /// Whether the provider takes files but refuses images in a prompt, as
    /// an ACP agent that explicitly reports it cannot take inline images does.
    /// False until the provider says so and from a source before
    /// [`crate::terminal_ipc::IMAGE_REFUSAL`], which leaves the refusal to
    /// the adapter at Send.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_image_refusal"
    )]
    pub refuses_images: bool,
    /// Whether cagents keeps the conversation's schedule, so the reader can
    /// stop any of it with [`Command::StopScheduled`] whatever the agent is
    /// doing. False from a source before
    /// [`crate::terminal_ipc::OWNED_SCHEDULES`].
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_owned_schedules"
    )]
    pub stops_schedule: bool,
}

/// Omit capabilities appended after the recipient's protocol version.
impl Serialize for Capabilities {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Default capabilities the source's protocol cannot report.
impl<'de> Deserialize<'de> for Capabilities {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::SEND_QUEUED_NOW) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 5));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::QUEUE_HOLDS) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 4));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::SIDE_QUESTIONS) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 3));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::IMAGE_REFUSAL) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 2));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::OWNED_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}
/// Provider-confirmed speed setting, independent of model reasoning effort.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FastMode {
    pub state: FastModeState,
    pub disabled_reason: Option<String>,
}
impl FastMode {
    pub fn enabled(&self) -> bool {
        matches!(self.state, FastModeState::On | FastModeState::Cooldown)
    }
    pub fn changeable(&self) -> bool {
        self.enabled() || self.disabled_reason.as_deref().is_none_or(Self::opt_in)
    }
    /// Why the provider keeps fast mode off, said for the person, or `None`
    /// when nothing does or the person has only to turn it on.
    pub fn unavailable_reason(&self) -> Option<String> {
        let reason = self
            .disabled_reason
            .as_deref()
            .filter(|reason| !Self::opt_in(reason))?;
        Some(match reason {
            "model" | "unsupported_model" => {
                "Fast mode is unavailable for the selected model.".into()
            }
            "organization" | "org_disabled" => "Fast mode is disabled by the organization.".into(),
            "subscription" | "subscription_required" => {
                "Fast mode is unavailable on this account's plan.".into()
            }
            // A provider that explains itself is quoted.
            reason if reason.contains(' ') => reason.to_owned(),
            _ => "The provider has disabled fast mode for this chat.".into(),
        })
    }
    /// A reason that only means the person hasn't asked for fast mode yet.
    fn opt_in(reason: &str) -> bool {
        matches!(reason, "preference" | "sdk_opt_in_required")
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastModeState {
    #[default]
    Off,
    On,
    Cooldown,
}

/// Which of the skills a message names the provider loads with it.
///
/// Every provider reads a skill named in a message, but not every one reads
/// all of them: a skill it does not load reaches the agent as plain words,
/// which the agent may or may not act on. The composer says so rather than
/// dressing such a name up as a skill that will run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillReach {
    /// Every skill named anywhere in the message, as Codex reads `$name`.
    #[default]
    Anywhere,
    /// Only a skill the message opens with, as Claude Code expands a leading
    /// `/name`; one named later is left for the agent to take up.
    Leading,
    /// Only the first skill named, wherever it is, as oh-my-pi reads
    /// `/skill:name`: set apart by whitespace, and in a message that does not
    /// open with another command or a shell escape.
    First,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub context_tokens: u64,
    /// The model's whole context window.
    pub context_limit: u64,
    pub cost_microusd: Option<u64>,
    /// API-equivalent estimate when the provider does not report a cost.
    #[serde(default)]
    pub cost_estimate: Option<pricing::CostEstimate>,
    /// Where the provider compacts the conversation on its own: the
    /// auto-compaction window as the provider resolved it from its settings,
    /// environment and model. `None` where auto-compaction is off or the
    /// provider did not say, which leaves the whole window as the budget.
    /// Absent from an older record or source, which said nothing about it.
    #[serde(default)]
    pub compact_limit: Option<u64>,
}

/// The fields of [`Usage`] before [`crate::terminal_ipc::USAGE_COMPACT_LIMIT`].
#[derive(Serialize, Deserialize)]
#[serde(rename = "Usage")]
struct UsageBefore<C> {
    input_tokens: u64,
    output_tokens: u64,
    context_tokens: u64,
    context_limit: u64,
    cost_microusd: Option<u64>,
    #[serde(default)]
    cost_estimate: C,
}

/// As derived, except that a client from before the compaction point is sent
/// the fields it decodes.
impl Serialize for Usage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::USAGE_COMPACT_LIMIT) {
            return Self::serialize(self, serializer);
        }
        UsageBefore {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            context_tokens: self.context_tokens,
            context_limit: self.context_limit,
            cost_microusd: self.cost_microusd,
            cost_estimate: &self.cost_estimate,
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a source before the compaction point has
/// none to read, which leaves the whole window as the budget.
impl<'de> Deserialize<'de> for Usage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::USAGE_COMPACT_LIMIT) {
            return Self::deserialize(deserializer);
        }
        let UsageBefore {
            input_tokens,
            output_tokens,
            context_tokens,
            context_limit,
            cost_microusd,
            cost_estimate,
        } = UsageBefore::<Option<pricing::CostEstimate>>::deserialize(deserializer)?;
        Ok(Self {
            input_tokens,
            output_tokens,
            context_tokens,
            context_limit,
            cost_microusd,
            cost_estimate,
            compact_limit: None,
        })
    }
}

impl Usage {
    /// The budget a reader plans the conversation against: the
    /// auto-compaction window where the provider compacts before the model's
    /// window is full, otherwise the whole window. Zero where neither is known.
    pub fn context_budget(&self) -> u64 {
        match (self.compact_limit, self.context_limit) {
            (Some(compact), 0) => compact,
            (Some(compact), window) => compact.min(window),
            (None, window) => window,
        }
    }

    /// Whether [`Self::context_budget`] ends at auto-compaction before the
    /// model's window does.
    pub fn compacts_early(&self) -> bool {
        self.compact_limit
            .is_some_and(|compact| self.context_limit == 0 || compact < self.context_limit)
    }
}

/// One step of a plan a provider published, with the state it is in.
///
/// A plan is carried as its steps rather than as the document the provider
/// wrote, because the surface pins it above the transcript and what a reader
/// needs from a pinned plan is which step is being worked on now. Codex used
/// to reach the transcript as a text item holding the raw JSON of its plan
/// payload, which is the same information in the one shape nobody can read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanState {
    #[default]
    Pending,
    Active,
    Done,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// Correlated account/read proof; runtime fences the captured auth failure.
    LoginRecovered {
        failure: String,
    },
    /// A failed verification is fenced to the same captured auth failure too.
    LoginVerificationFailed {
        failure: String,
        detail: String,
    },
    /// Providers correlate this to their latest completed turn before emitting
    /// it. The actor adds its monotonic turn generation at publication.
    PromptSuggestion {
        session_id: String,
        source: String,
        text: String,
    },
    PromptSuggestionCleared,

    /// A provider-confirmed conversation reset. The next Session event supplies
    /// its authoritative identity; never infer an ID from a reset hint.
    Reset {
        reason: String,
    },
    Session {
        id: String,
        /// Absent means no new name. A different session or Reset clears an old name.
        title: Option<String>,
    },
    Capabilities(Capabilities),
    PermissionMode(Option<String>),
    PermissionSettings(PermissionSettings),
    PermissionDenied(PermissionDenial),
    PermissionDenialDismissed {
        tool_use_id: String,
    },
    Models {
        models: Vec<Model>,
        selected: Option<String>,
        reasoning: Option<String>,
        /// For ACP, the models whose levels this update directly reports.
        #[serde(default)]
        acp_reasoning_observed: Option<Vec<String>>,
    },
    ActiveModel(Option<ActiveModel>),
    FastMode(FastMode),
    Commands(Vec<SlashCommand>),
    Skills(Vec<Skill>),
    /// Upsert a completed/history item without duplicating a streamed item.
    Item(Item),
    /// An append to a tracked command/tool output, never an authoritative rewrite.
    OutputDelta {
        id: String,
        offset: usize,
        delta: String,
    },
    /// A sparse update: empty text and `None` leave what is known in place.
    Subagent {
        id: String,
        kind: String,
        description: String,
        status: Option<ToolStatus>,
        background: Option<bool>,
        model: Option<String>,
        waiting: Option<bool>,
        detail: Option<String>,
    },
    SubagentItem {
        id: String,
        item: Item,
    },
    SubagentOutputDelta {
        id: String,
        item_id: String,
        offset: usize,
        delta: String,
    },
    SubagentTextDelta {
        id: String,
        item_id: String,
        role: Role,
        thinking: bool,
        delta: String,
    },
    SubagentItemsRemoved {
        id: String,
        ids: Vec<String>,
    },
    ItemsRemoved {
        ids: Vec<String>,
    },
    History {
        items: Vec<Item>,
        has_earlier: bool,
        /// How many items the provider holds before this page and has not
        /// handed over: exact when it knows its length, an estimate when it
        /// can only tell roughly, and `None` when it cannot tell at all.
        /// Meaningless once `has_earlier` is false, when there are none.
        #[serde(default)]
        unfetched: Option<u64>,
    },
    TextDelta {
        id: String,
        role: Role,
        thinking: bool,
        delta: String,
    },
    Request(Request),
    RequestResolved {
        id: String,
    },
    Status {
        busy: bool,
        detail: String,
    },
    Usage(Usage),
    Composer {
        text: String,
    },
    /// Offered to the user; never opened automatically.
    OpenUrl {
        url: String,
        instructions: String,
    },
    Error {
        message: String,
        fatal: bool,
    },
    Exited {
        code: Option<i32>,
    },
    /// Authoritative provider attention independent of request presentation.
    Waiting(bool),
    /// How many background tasks the provider now reports live; see
    /// [`Snapshot::background_tasks`].
    BackgroundTasks(usize),
    /// The plan the provider is now working to, replacing any earlier one.
    ///
    /// A plan is republished whole on every revision, so the newest event is
    /// the plan: there is no incremental step state to merge.
    Plan {
        steps: Vec<PlanStep>,
    },
    /// What the provider's CLI reported about the account this conversation
    /// runs on. It is about the account, not the conversation: the runtime
    /// forwards it to every surface and keeps it out of the transcript.
    AccountUsage(crate::account::LiveReport),
    /// The actor can page saved history but cannot execute provider commands.
    ReadOnlyHistory {
        reason: String,
    },
    /// Whether the provider now takes commands. A provider refuses them
    /// while it connects or loads a conversation, and says so only by
    /// refusing, which a sender cannot tell from a refusal of the command.
    Ready(bool),
    /// A new main turn for presentation, independently of aggregate subagent
    /// activity. An adapter may emit this while sending the prompt.
    TurnStarted,
    /// A live provider confirmed the new main turn, after any optimistic start.
    /// Consumed by the actor without exposing it in the protocol or transcript.
    #[serde(skip)]
    TurnStartConfirmed,
    /// The provider's current turn settled; its final attention outcome may
    /// still await a correlated control acknowledgement.
    TurnSettled,
    /// Authoritative live turn completion, independent of ordinary history,
    /// tool results, compaction and presentation status.
    TurnFinished {
        key: Option<String>,
        outcome: crate::notifications::Kind,
    },
    /// Correlated to the harness prompt when it was accepted by this adapter,
    /// not when a potentially delayed provider result reaches the daemon.
    Execution {
        run: crate::model::RunId,
        event: crate::agent_execution::ProviderEvent,
    },
    QueueChanged(Vec<QueuedMessage>),
    QueueRemoval(QueueRemoval),
    /// How a request to send what is queued now stands, or `None` once it is
    /// over: the messages it named left the queue or the turn ended.
    SendNow(Option<SendNow>),
    /// Published until the provider has answered the asynchronous history
    /// request, independently of the command acknowledgement.
    HistoryLoading(bool),
    /// A reread of the newest provider page, which may contain entirely new
    /// items after missed live notifications. Disjoint older pages prepend;
    /// disjoint latest pages append.
    LatestHistory {
        items: Vec<Item>,
        has_earlier: bool,
        /// See [`Event::History`].
        #[serde(default)]
        unfetched: Option<u64>,
    },
    /// Establish the cached/live boundary before an asynchronous newest-page
    /// request. Its response may arrive after newer live items.
    LatestHistoryStarted,
    /// A retryable history RPC failure, independent of turn failures.
    HistoryError(String),
    /// A successful cached/provider page can recover its own active error.
    HistoryRecovered,
    InterruptMode(String),
    BranchPoints(Vec<BranchPoint>),
    Forked(String),
    /// How the provider addresses a subagent, which it says only once the
    /// agent has started.
    AgentAddress(AgentAddress),
    /// Live evidence about the main conversation's prompt cache. The
    /// runtime keeps it beside the transcript, never in it.
    PromptCache(prompt_cache::Evidence),
    /// A prompt-derived title from the exact conversation's opening.
    #[cfg(feature = "host")]
    OpeningTitle(OpeningTitle),
    /// The provider has established that no older messages can supply a name.
    #[cfg(feature = "host")]
    OpeningHistoryComplete,
    /// An explicit removal of the provider name for this exact conversation.
    #[cfg(feature = "host")]
    ProviderTitleCleared {
        id: String,
    },
    /// The model changed and its context window and compaction limit are unknown.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ContextBudgetInvalidated,
    /// Transfer an Antigravity child's provisional tool steps to its invocation.
    #[cfg(feature = "host")]
    #[serde(skip)]
    SubagentMerged {
        from: String,
        into: String,
    },
    /// The adapter stopped following this child to make room for another.
    #[cfg(feature = "host")]
    #[serde(skip)]
    SubagentRetired {
        id: String,
    },
    /// Settle a scoped tool whose optional adapter body is unavailable.
    /// The actor applies this to its transcript before publishing a snapshot.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ToolSettlement {
        parent: Option<String>,
        id: String,
        status: ToolStatus,
        exit_code: Option<i32>,
        detail: Option<ToolSettlementDetail>,
    },
    /// The answer to a [`Command::SideQuestion`]. The runtime hands it to the
    /// surfaces and keeps it out of the snapshot and the store, so it is
    /// never serialized.
    #[serde(skip)]
    SideAnswer(SideAnswer),
    /// What the provider will now run by itself, replacing what it would
    /// before; see [`Snapshot::schedule`].
    Schedule(Schedule),
    /// The provider identified a turn that was already running when attached.
    /// The actor follows its outcome without announcing a new start.
    #[cfg(feature = "host")]
    #[serde(skip)]
    TurnAdopted,
    /// The provider accepted a reader's Stop for the parent turn awaiting its outcome.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ReaderStopAccepted,
    /// The provider's confirmed history matches a saved unknown outcome.
    #[cfg(feature = "host")]
    #[serde(skip)]
    UnknownTurnRestored(UnknownTurnOutcome),
    /// Append bytes to a running tool's input in the daemon's transcript store.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ToolInputDelta {
        id: String,
        offset: usize,
        delta: String,
    },
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSettlementDetail {
    Output(String),
    CommandSummary(String),
    EditApplied {
        updated: bool,
        diff: Option<String>,
    },
    EditFailed {
        name: String,
        input: Option<String>,
        output: String,
    },
}

/// The invocation, its arguments, and any expanded body in a Claude command record.
pub fn claude_command_parts(content: &str) -> Option<(&str, &str, &str)> {
    let mut rest = content.trim_start();
    let name_first = if rest.starts_with("<command-name>") {
        true
    } else if rest.starts_with("<command-message>") {
        false
    } else {
        return None;
    };
    let mut element = |open: &str, close: &str| {
        let (value, after) = rest.trim_start().strip_prefix(open)?.split_once(close)?;
        rest = after;
        Some(value)
    };
    let (name, message) = if name_first {
        (
            element("<command-name>", "</command-name>")?,
            element("<command-message>", "</command-message>")?,
        )
    } else {
        let message = element("<command-message>", "</command-message>")?;
        (element("<command-name>", "</command-name>")?, message)
    };
    let message = message.strip_prefix('/').unwrap_or(message);
    if message.is_empty() || name.strip_prefix('/')? != message {
        return None;
    }
    let arguments = element("<command-args>", "</command-args>")?;
    Some((name, arguments, rest))
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// A provider-independent title inferred from user content on the daemon.
pub enum OpeningTitle {
    Conversation,
    Image,
    Prompt(String),
}

#[cfg(feature = "host")]
impl OpeningTitle {
    pub fn text(&self) -> &str {
        match self {
            Self::Conversation => "Conversation",
            Self::Image => "Image conversation",
            Self::Prompt(title) => title,
        }
    }

    pub fn provisional(&self) -> bool {
        !matches!(self, Self::Prompt(_))
    }

    pub fn from_text(text: &str) -> Option<Self> {
        Self::from_text_with_images(text, false)
    }

    pub fn from_text_with_images(text: &str, has_image: bool) -> Option<Self> {
        let text = text.trim();
        // What cagents or another agent sent names nothing the person asked.
        if text.is_empty() || mailbox_prompt(text) || text == CONTINUE_AFTER_UPDATE {
            return None;
        }
        let title = crate::workspace_model::channel_title_from_prompt_with_images(text, has_image)
            .map(Self::Prompt)
            .unwrap_or_else(|| {
                if crate::workspace_model::image_placeholder_prompt(text) {
                    Self::Image
                } else {
                    Self::Conversation
                }
            });
        Some(title)
    }

    pub fn observe(current: &mut Option<Self>, item: &Item) {
        if item.role != Role::User || current.as_ref().is_some_and(|title| !title.provisional()) {
            return;
        }
        let candidate = match &item.content {
            ItemContent::Text {
                text,
                thinking: false,
                ..
            } => Self::from_text(text),
            ItemContent::Image { .. } => Some(Self::Image),
            _ => None,
        };
        if let Some(candidate) = candidate
            && (current.is_none() || !candidate.provisional())
        {
            *current = Some(candidate);
        }
    }
}

#[cfg(feature = "host")]
fn mailbox_prompt(text: &str) -> bool {
    crate::agent_execution::mailbox::looks_like_delivery(text)
}

#[cfg(test)]
mod retained_native_pair_tests {
    use super::*;
    use crate::model::{
        BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalContinuity, TerminalId,
        TerminalSession,
    };

    fn live(proof: &HostSessionProof) -> TerminalContinuity {
        TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        }
    }

    #[test]
    fn observed_retained_capability_requires_the_exact_valid_owner_and_never_downgrades() {
        for confirmed in [false, true] {
            let (observed, _) = pair(confirmed);
            let mut source = observed.clone();
            source.native_continuity = NativeContinuity::ReconnectOnly;
            for mutation in 0..5 {
                let mut foreign = observed.clone();
                match mutation {
                    0 => foreign.id = TerminalId::new(),
                    1 => foreign.proof.as_mut().unwrap().host_incarnation = "another-owner".into(),
                    2 => foreign.launch.provider = Provider::Codex,
                    3 => {
                        foreign
                            .launch
                            .recipe
                            .environment
                            .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
                    }
                    _ => foreign.launch.recipe.arguments.push("--different".into()),
                }
                let mut retained = source.clone();
                retained.learn_native_continuity_from(&foreign);
                assert_eq!(retained, source);
            }
            let mut missing_proof = source.clone();
            missing_proof.proof = None;
            missing_proof.learn_native_continuity(&observed.native_continuity);
            assert_eq!(
                missing_proof.native_continuity,
                NativeContinuity::ReconnectOnly
            );
            source.learn_native_continuity_from(&observed);
            assert_eq!(source, observed);
            assert!(source.has_valid_native_continuity());
            source.learn_native_continuity(&NativeContinuity::ReconnectOnly);
            assert_eq!(source, observed);
            source.learn_native_continuity(&NativeContinuity::RetainedClaudeActor { protocol: 3 });
            assert_eq!(source, observed);
        }
    }

    fn pair(confirmed: bool) -> (Session, Session) {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("paired-host"),
            boot_id: BootId::new("paired-boot"),
            host_incarnation: HostIncarnation::new("old-daemon"),
        };
        let id = TerminalId::new();
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/paired-project".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let previous = Session {
            id,
            launch: Launch {
                provider: Provider::Claude,
                recipe: recipe.clone(),
                session_id: confirmed.then(|| uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: Some(Box::new(TerminalSession {
                id,
                launch: recipe,
                continuity: live(&proof),
                resume_hint: None,
                transcript_path: None,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
            })),
            owned_codex_listener: None,
            native_continuity: NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        let mut successor = previous.clone();
        successor.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("new-daemon");
        successor.terminal.as_mut().unwrap().continuity = live(successor.proof.as_ref().unwrap());
        (previous, successor)
    }

    #[test]
    fn retained_pre_id_upgrade_learns_only_exact_confirmed_identity() {
        let (source, mut replacement) = pair(false);
        assert!(is_upgrade_recovery(&source, &replacement));
        replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(is_upgrade_identity_learning(&source, &replacement));
        for mutation in 0..9 {
            let mut old = source.clone();
            let mut new = replacement.clone();
            match mutation {
                0 => old.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                1 => old.native_continuity = NativeContinuity::ReconnectOnly,
                2 => {
                    new.launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
                }
                3 => new.launch.recipe.arguments.push("--other-model".into()),
                4 => new.proof = old.proof.clone(),
                5 => new.proof.as_mut().unwrap().boot_id = "other-boot".into(),
                6 => new.id = TerminalId::new(),
                7 => new.launch.session_id = Some("invalid-provider-identity".into()),
                _ => new.terminal.as_mut().unwrap().continuity = live(old.proof.as_ref().unwrap()),
            }
            assert!(
                !is_upgrade_identity_learning(&old, &new),
                "mutation {mutation}"
            );
        }
        let mut known = source;
        known.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(
            !is_upgrade_recovery(&known, &replacement),
            "two known IDs never prove a reset lineage"
        );
    }

    #[test]
    fn retained_claude_pair_accepts_only_exact_terminal_and_proof_rotation() {
        for confirmed in [false, true] {
            let (previous, successor) = pair(confirmed);
            assert_ne!(previous.terminal, successor.terminal);
            assert!(successor.retains_native_pair_from(&previous));
            // Persistence independently checks the enclosing pane/provider/
            // launch descriptor before consulting this terminal-only gate.
            assert_eq!(previous.id, successor.id);
            assert_eq!(previous.launch, successor.launch);
            for mutation in 0..8 {
                let mut changed = successor.clone();
                match mutation {
                    0 => changed.terminal = None,
                    1 => changed.terminal.as_mut().unwrap().id = TerminalId::new(),
                    2 => changed
                        .terminal
                        .as_mut()
                        .unwrap()
                        .launch
                        .arguments
                        .push("--different".into()),
                    3 => {
                        changed.terminal.as_mut().unwrap().launch.working_directory =
                            "/other-project".into()
                    }
                    4 => {
                        changed.terminal.as_mut().unwrap().owned_codex_listener =
                            Some(OwnedCodexListener {
                                socket: "/other/control.sock".into(),
                                allocator: previous.proof.clone().unwrap(),
                            })
                    }
                    5 => {
                        changed.terminal.as_mut().unwrap().continuity =
                            live(previous.proof.as_ref().unwrap())
                    }
                    6 => {
                        changed.proof.as_mut().unwrap().boot_id = BootId::new("other-boot");
                        changed.terminal.as_mut().unwrap().continuity =
                            live(changed.proof.as_ref().unwrap());
                    }
                    _ => changed.native_continuity = NativeContinuity::ReconnectOnly,
                }
                assert!(
                    !changed.retains_native_pair_from(&previous),
                    "terminal mutation {mutation}, confirmed={confirmed}"
                );
            }
        }
    }

    #[test]
    fn retained_claude_pair_requires_valid_previous_and_current_actor_continuity() {
        let (previous, successor) = pair(false);
        for mutation in 0..6 {
            let mut old = previous.clone();
            let mut new = successor.clone();
            match mutation {
                0 => old.terminal = None,
                1 => {
                    old.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("");
                    old.terminal.as_mut().unwrap().continuity = live(old.proof.as_ref().unwrap());
                }
                2 => old.terminal.as_mut().unwrap().continuity = live(new.proof.as_ref().unwrap()),
                3 => {
                    old.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 1 };
                    new.native_continuity = old.native_continuity.clone();
                }
                4 => {
                    new.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("");
                    new.terminal.as_mut().unwrap().continuity = live(new.proof.as_ref().unwrap());
                }
                _ => {
                    old.launch.provider = Provider::Codex;
                    new.launch.provider = Provider::Codex;
                }
            }
            assert!(
                !new.retains_native_pair_from(&old),
                "continuity mutation {mutation}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    /// A device that isn't connected fails a start as unreached, naming
    /// the device's absence.
    #[test]
    fn an_unconnected_device_fails_a_start_as_unreached() {
        let away = crate::device::DeviceUnavailable(crate::device::DeviceKey::Device(
            "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap(),
        ));
        let failure = super::StartFailure::from(away);
        assert_eq!(failure.message, away.to_string());
        assert_eq!(failure.recovery, super::Recovery::Unreached);
    }

    /// Only a reason the person can't act on keeps fast mode from being
    /// turned on, and each says why in words rather than the provider's code.
    #[test]
    fn fast_mode_explains_only_what_keeps_it_off() {
        let mode = |reason: Option<&str>| FastMode {
            state: FastModeState::Off,
            disabled_reason: reason.map(Into::into),
        };
        for opt_in in [None, Some("preference"), Some("sdk_opt_in_required")] {
            assert!(mode(opt_in).changeable(), "{opt_in:?}");
            assert_eq!(mode(opt_in).unavailable_reason(), None, "{opt_in:?}");
        }
        for (reason, said) in [
            (
                "unsupported_model",
                "Fast mode is unavailable for the selected model.",
            ),
            ("org_disabled", "Fast mode is disabled by the organization."),
            (
                "subscription",
                "Fast mode is unavailable on this account's plan.",
            ),
            ("Rate limited until noon", "Rate limited until noon"),
            (
                "other",
                "The provider has disabled fast mode for this chat.",
            ),
        ] {
            assert!(!mode(Some(reason)).changeable(), "{reason}");
            assert_eq!(
                mode(Some(reason)).unavailable_reason().as_deref(),
                Some(said)
            );
        }
    }

    /// A conversation is never named by the prompt cagents sent to carry
    /// on after an update, even while only a provisional name stands.
    #[cfg(feature = "host")]
    #[test]
    fn the_prompt_cagents_sent_never_names_its_conversation() {
        assert_eq!(super::OpeningTitle::from_text(CONTINUE_AFTER_UPDATE), None);
        assert!(super::OpeningTitle::from_text("Tidy the settings loader").is_some());
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_better_user_prompt_replaces_an_automatic_conversation_placeholder() {
        use super::{Item, ItemContent, OpeningTitle, Role};

        let mut current = Some(OpeningTitle::Conversation);
        let prompt = Item {
            id: "fixture".into(),
            role: Role::User,
            content: ItemContent::Text {
                text: "[Image 86] status?".into(),
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        };
        OpeningTitle::observe(&mut current, &prompt);
        assert_eq!(current, Some(OpeningTitle::Prompt("status?".into())));
    }

    /// The prompt the daemon sends to carry on a turn an update stopped
    /// reads as cagents' note, its words on demand, and nothing else does.
    #[test]
    fn only_the_prompt_cagents_sent_reads_as_its_note() {
        use super::{
            CONTINUE_AFTER_UPDATE, CONTINUED_AFTER_UPDATE_NOTICE, DeliveryKind, Item, ItemContent,
            Phase, Role, internal_prompt, recognize_internal_prompt,
        };
        let item = |role, text: &str, thinking| Item {
            id: "prompt".into(),
            role,
            content: ItemContent::Text {
                text: text.into(),
                thinking,
                phase: Phase::default(),
            },
            started_at: None,
            at: Some(7),
        };
        let mut sent = item(Role::User, &format!("{CONTINUE_AFTER_UPDATE}\n"), false);
        assert!(recognize_internal_prompt(&mut sent));
        assert_eq!(
            sent.content,
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                from: String::new(),
                sender: String::new(),
                summary: CONTINUED_AFTER_UPDATE_NOTICE.into(),
                body: CONTINUE_AFTER_UPDATE.into(),
            }
        );
        assert_eq!(
            (sent.id.as_str(), sent.role, sent.at),
            ("prompt", Role::User, Some(7))
        );
        // Recognizing it again changes nothing.
        assert!(!recognize_internal_prompt(&mut sent));
        for other in [
            item(Role::Assistant, CONTINUE_AFTER_UPDATE, false),
            item(Role::User, CONTINUE_AFTER_UPDATE, true),
            item(
                Role::User,
                &format!("Quote: {CONTINUE_AFTER_UPDATE}"),
                false,
            ),
            item(Role::User, "Carry on", false),
        ] {
            assert_eq!(internal_prompt(&other), None, "{other:?}");
        }
    }

    #[test]
    fn a_side_answer_is_bounded_before_publication() {
        use super::{SideAnswer, SideOutcome};
        let text = "é".repeat(SideAnswer::MAX_TEXT_BYTES / 2);
        assert_eq!(
            SideAnswer::answered("at-limit", &text).outcome,
            SideOutcome::Answered(text.clone())
        );
        let oversized = format!("{text}a");
        for reply in [
            SideAnswer::answered("oversized", &oversized),
            SideAnswer::failed("oversized", &oversized),
            SideAnswer {
                id: "oversized".into(),
                outcome: SideOutcome::Answered(oversized.clone()),
            }
            .bounded(),
        ] {
            assert_eq!(reply.id, "oversized");
            assert!(matches!(reply.outcome, SideOutcome::Failed(reason) if reason.len() < 100));
        }
    }

    /// A refusal is one sentence in the provider's words: names keep their
    /// capitals, and a long reason is cut at its first sentence.
    #[test]
    fn a_refused_side_question_says_why_in_one_sentence() {
        use super::SideQuestion;
        use crate::agent::Provider;
        assert_eq!(
            SideQuestion::refused(
                Provider::Codex,
                "OpenAI rejected the request. See https://status.example.com for details."
            ),
            "Codex couldn't answer (OpenAI rejected the request)."
        );
        assert_eq!(
            SideQuestion::refused(Provider::Claude, "  "),
            "Claude Code couldn't answer this side question."
        );
        // A failure the transcript recognises is said as it says it.
        assert_eq!(
            SideQuestion::refused(Provider::Claude, "The server is overloaded"),
            "Claude is temporarily at capacity."
        );
    }

    #[test]
    fn a_side_question_is_refused_before_it_reaches_a_provider() {
        use super::{Command, SideExchange, SideQuestion};
        let question = |id: &str, text: &str, history: usize, answer: usize| SideQuestion {
            id: id.into(),
            question: text.into(),
            history: (0..history)
                .map(|_| SideExchange {
                    question: "q".into(),
                    answer: "a".repeat(answer),
                })
                .collect(),
        };
        assert!(
            question("id", "why?", SideQuestion::MAX_HISTORY, 1)
                .validate()
                .is_ok()
        );
        assert!(question("", "why?", 0, 0).validate().is_err());
        assert!(question(&"x".repeat(129), "why?", 0, 0).validate().is_err());
        assert!(question("id", "   ", 0, 0).validate().is_err());
        assert!(
            question("id", &"x".repeat(SideQuestion::MAX_QUESTION + 1), 0, 0)
                .validate()
                .is_err()
        );
        assert!(
            question("id", "why?", SideQuestion::MAX_HISTORY + 1, 1)
                .validate()
                .is_err()
        );
        assert!(
            question("id", "why?", 2, SideQuestion::MAX_HISTORY_BYTES / 2)
                .validate()
                .is_err()
        );
        // Neither asking nor answering is work or a file query.
        let command = Command::SideQuestion(question("id", "why?", 0, 0));
        assert!(!command.gives_work());
        assert!(!command.queries_file_changes());
    }

    #[test]
    fn transcript_part_ids_round_trip_and_reject_partial_claims() {
        let part = super::TranscriptPart {
            item: "msg:native-part:opaque",
            index: 3,
            layout: "text",
            fields: [(262_144, 393_216), (0, 0)],
        };
        let id = part.id();
        assert_eq!(
            id,
            "msg:native-part:opaque:native-part:3:text:262144-393216:0-0"
        );
        assert_eq!(super::TranscriptPart::parse(&id), Some(part));
        for claim in [
            "opaque:native-part:1",
            "msg:native-part:0:text:0-1:0-0",
            "msg:native-part:1:text:9-1:0-0",
            "msg:native-part:1:text:0-1:0-0:extra",
            "msg:native-part:x:text:0-1:0-0",
        ] {
            assert_eq!(super::TranscriptPart::parse(claim), None, "{claim}");
        }
    }

    #[test]
    fn request_kind_roundtrips_and_legacy_json_requires_explicit_approval() {
        let legacy = serde_json::json!({"id":"request","title":"Prompt","description":"","fields":[],"actions":[]});
        let mut request: super::Request = serde_json::from_value(legacy).unwrap();
        assert_eq!(request.kind, super::RequestKind::Approval);
        for kind in [
            super::RequestKind::Approval,
            super::RequestKind::Question,
            super::RequestKind::Consent,
            super::RequestKind::Plan,
        ] {
            request.kind = kind;
            let bytes = postcard::to_stdvec(&request).unwrap();
            assert_eq!(
                postcard::from_bytes::<super::Request>(&bytes).unwrap(),
                request
            );
            let json = serde_json::to_value(&request).unwrap();
            assert_eq!(
                serde_json::from_value::<super::Request>(json).unwrap(),
                request
            );
        }
        // A client from before plan requests is sent a plan as an approval,
        // with the same actions, which it answers the same way.
        let older = crate::terminal_ipc::PLAN_REQUESTS - 1;
        request.kind = super::RequestKind::Plan;
        let sent =
            crate::terminal_ipc::encoding_for(older, || postcard::to_stdvec(&request)).unwrap();
        request.kind = super::RequestKind::Approval;
        assert_eq!(sent, postcard::to_stdvec(&request).unwrap());
    }

    /// Many subagents launched, most finished, a few at work, one asking,
    /// one on its own background work, one failed and one known only from
    /// an earlier listing: the status line's counts are the live phases of
    /// exactly the rows the Agents list shows as live.
    #[test]
    fn a_subagent_fleet_is_counted_by_the_phase_each_row_shows() {
        let row = |status, waiting, detail: &str| Subagent {
            id: String::new(),
            kind: String::new(),
            description: String::new(),
            status,
            model: None,
            waiting,
            detail: detail.into(),
            background: false,
            items: Vec::new(),
        };
        let mut snapshot = Snapshot::default();
        snapshot
            .subagents
            .extend((0..20).map(|_| row(ToolStatus::Succeeded, false, "")));
        snapshot.subagents.extend([
            row(ToolStatus::Running, false, ""),
            row(ToolStatus::Running, false, ""),
            row(ToolStatus::Running, false, ""),
            row(ToolStatus::Running, true, ""),
            row(ToolStatus::Waiting, false, ""),
            row(ToolStatus::Failed, false, ""),
            row(ToolStatus::Stopped, false, ""),
            row(ToolStatus::Ended, false, ""),
            row(ToolStatus::Denied, false, ""),
            row(ToolStatus::Running, false, UNLOADED_CHILD_RUNNING),
            row(ToolStatus::Waiting, false, UNLOADED_CHILD),
        ]);
        let activity = snapshot.subagent_activity();
        assert_eq!(
            (
                activity.working,
                activity.waiting,
                activity.on_background_work,
                activity.failed.len(),
            ),
            (3, 1, 1, 1)
        );
        let live = snapshot
            .subagents
            .iter()
            .filter(|agent| agent.phase().is_live())
            .count();
        assert_eq!(
            live,
            activity.working + activity.waiting + activity.on_background_work
        );
        let earlier = snapshot
            .subagents
            .iter()
            .filter(|agent| agent.phase() == SubagentPhase::Earlier)
            .count();
        assert_eq!(earlier, 2);
    }

    #[test]
    fn an_agent_waiting_on_its_background_work_keeps_its_conversation_working_without_asking_for_the_user()
     {
        let mut snapshot = Snapshot::default();
        snapshot.subagents.push(Subagent {
            id: "tool".into(),
            kind: String::new(),
            description: String::new(),
            status: ToolStatus::Waiting,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        });
        // Closing the conversation would end it, so an update or a cleanup
        // that waits for idle waits for it too.
        assert!(snapshot.holds_work());
        // `Waiting` means the person is needed, and nothing here needs them.
        // Nor has the conversation finished: the agent reports back when its
        // work ends, so its row, tab and card read as work under way.
        assert!(snapshot.is_working());
        assert_eq!(snapshot.activity(), crate::agent::ActivityState::Working);
        // An interrupt kills it, as recorded from Claude Code, so a person is
        // warned as for running work.
        let capabilities = Capabilities {
            interrupt_stops_background: true,
            ..Capabilities::default()
        };
        assert!(snapshot.subagents[0].stopped_by_interrupt(&capabilities));
        // Its work ended and it reported back: the conversation has finished.
        snapshot.subagents[0].status = ToolStatus::Succeeded;
        assert_eq!(snapshot.activity(), crate::agent::ActivityState::Idle);
        snapshot.exited = true;
        assert_eq!(snapshot.activity(), crate::agent::ActivityState::Unknown);
    }

    /// A waiting conversation says what it waits for, from the kind of the
    /// request its provider raised; a permission outranks a question, and a
    /// wait no request explains stays plain waiting.
    #[test]
    fn a_waiting_conversation_is_classified_by_its_requests() {
        use crate::agent::ActivityState;
        let request = |kind| super::Request {
            kind,
            id: format!("{kind:?}"),
            title: String::new(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
        };
        let mut snapshot = super::Snapshot::default();
        for (kinds, expected) in [
            (vec![RequestKind::Question], ActivityState::Question),
            (vec![RequestKind::Approval], ActivityState::Approval),
            (vec![RequestKind::Consent], ActivityState::Waiting),
            (
                vec![RequestKind::Question, RequestKind::Consent],
                ActivityState::Question,
            ),
            (
                vec![RequestKind::Consent, RequestKind::Question],
                ActivityState::Question,
            ),
            (
                vec![RequestKind::Question, RequestKind::Approval],
                ActivityState::Approval,
            ),
            (
                vec![RequestKind::Approval, RequestKind::Question],
                ActivityState::Approval,
            ),
            (vec![RequestKind::Plan], ActivityState::Plan),
            (
                vec![RequestKind::Question, RequestKind::Plan],
                ActivityState::Plan,
            ),
            (
                vec![RequestKind::Plan, RequestKind::Approval],
                ActivityState::Approval,
            ),
        ] {
            snapshot.requests = kinds.into_iter().map(request).collect();
            assert_eq!(snapshot.activity(), expected);
        }
        snapshot.requests.clear();
        snapshot.waiting = true;
        assert_eq!(snapshot.activity(), ActivityState::Waiting);
    }

    /// The request a session's line and notification describe is the one
    /// its activity names: the first of the highest rank, not merely the
    /// first, so a question asked before an approval doesn't read as one.
    #[test]
    fn the_leading_request_is_the_first_that_holds_the_agent_up_most() {
        let request = |kind, id: &str| super::Request {
            kind,
            id: id.into(),
            title: String::new(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
        };
        let leading = |requests: &[super::Request]| {
            super::leading_request(requests).map(|request| request.id.clone())
        };
        assert_eq!(leading(&[]), None);
        assert_eq!(
            leading(&[
                request(RequestKind::Question, "question"),
                request(RequestKind::Approval, "first approval"),
                request(RequestKind::Approval, "second approval"),
            ]),
            Some("first approval".into())
        );
        assert_eq!(
            leading(&[
                request(RequestKind::Consent, "form"),
                request(RequestKind::Question, "question"),
                request(RequestKind::Plan, "plan"),
            ]),
            Some("plan".into())
        );
        assert_eq!(
            leading(&[
                request(RequestKind::Consent, "form"),
                request(RequestKind::Consent, "other form"),
            ]),
            Some("form".into())
        );
    }

    #[test]
    fn older_subagent_snapshots_default_to_unknown_model_and_child_waiting_is_visible() {
        let mut agent: super::Subagent = serde_json::from_value(serde_json::json!({
            "id":"child", "kind":"Codex agent", "description":"", "status":"Running", "items":[]
        }))
        .unwrap();
        assert_eq!(agent.model, None);
        assert!(!agent.waiting);
        assert!(agent.detail.is_empty());
        agent.waiting = true;
        let mut snapshot = super::Snapshot::default();
        snapshot.subagents.push(agent);
        assert_eq!(snapshot.activity(), crate::agent::ActivityState::Waiting);
        snapshot.subagents[0].waiting = false;
        assert_eq!(snapshot.activity(), crate::agent::ActivityState::Working);
        snapshot.subagents[0].status = super::ToolStatus::Succeeded;
        assert_eq!(snapshot.activity(), crate::agent::ActivityState::Idle);
    }

    #[test]
    fn delegated_work_keeps_card_active_without_blocking_parent_prompts() {
        let mut snapshot = super::Snapshot::default();
        snapshot.subagents.push(super::Subagent {
            model: None,
            waiting: false,
            detail: String::new(),
            id: "child".into(),
            kind: String::new(),
            description: String::new(),
            status: super::ToolStatus::Running,
            background: false,
            items: Vec::new(),
        });
        assert!(!snapshot.busy);
        assert!(snapshot.is_working());
        assert_eq!(snapshot.activity(), super::ActivityState::Working);
        assert!(snapshot.holds_work());
        snapshot.subagents[0].status = super::ToolStatus::Succeeded;
        assert_eq!(snapshot.activity(), super::ActivityState::Idle);
        assert!(!snapshot.holds_work());
    }

    use super::*;

    #[test]
    fn delivery_headings_name_the_sender_before_any_summary() {
        use DeliveryKind::*;
        assert_eq!(
            delivery_heading(Message, "tester", "", "CI is down"),
            "Message from tester: CI is down"
        );
        assert_eq!(
            delivery_heading(Report, "", "a17925ac2cee519e2", ""),
            "Report from agent a17925ac"
        );
        assert_eq!(
            delivery_heading(Report, "", "a1", "Agent \"Review\" finished"),
            "Agent \"Review\" finished"
        );
        assert_eq!(
            delivery_heading(Notice, "", "", ""),
            "Background work changed state"
        );
    }

    #[test]
    fn terminal_handoff_uses_confirmed_claude_permissions_without_changing_identity() {
        let launch = Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec![
                    "--permission-mode=manual".into(),
                    "--dangerously-skip-permissions".into(),
                    "--model".into(),
                    "opus".into(),
                ],
                working_directory: "/project".into(),
                environment: [("CLAUDE_CONFIG_DIR".into(), "/selected-account".into())].into(),
                unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
            },
            session_id: Some("d1714898-6c54-4727-8113-0d5b9db7aeb9".into()),
            draft_model: None,
        };
        let recipe = launch
            .terminal_recipe_with_permission_mode(Some("acceptEdits"))
            .unwrap();
        assert_eq!(
            recipe.arguments,
            [
                "--model",
                "opus",
                "--resume",
                "d1714898-6c54-4727-8113-0d5b9db7aeb9",
                "--permission-mode",
                "acceptEdits"
            ]
        );
        assert_eq!(recipe.environment, launch.recipe.environment);
        assert_eq!(recipe.unset_environment, launch.recipe.unset_environment);
        assert_eq!(recipe.working_directory, launch.recipe.working_directory);
        assert!(
            launch
                .recipe
                .arguments
                .iter()
                .any(|argument| argument == "--dangerously-skip-permissions")
        );
        assert_eq!(
            launch.terminal_recipe_with_permission_mode(None).ok(),
            launch.terminal_recipe()
        );
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn a_fresh_claude_chat_uses_its_accounts_configured_default_mode() {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("settings.json"),
            r#"{"permissions":{"defaultMode":"auto"}}"#,
        )
        .unwrap();
        let account = crate::account::Account::managed(
            Provider::Claude,
            uuid::Uuid::new_v4(),
            config.path().into(),
        );
        let session = fresh_session(
            Provider::Claude,
            crate::model::TerminalId::new(),
            config.path().into(),
            &account,
        )
        .unwrap();
        assert_eq!(
            session.launch.recipe.arguments,
            ["--permission-mode", "auto"]
        );

        std::fs::create_dir(config.path().join("project")).unwrap();
        std::fs::create_dir(config.path().join("project/.claude")).unwrap();
        std::fs::write(
            config.path().join("project/.claude/settings.json"),
            r#"{"permissions":{"defaultMode":"plan"}}"#,
        )
        .unwrap();
        let project_session = fresh_session(
            Provider::Claude,
            crate::model::TerminalId::new(),
            config.path().join("project"),
            &account,
        )
        .unwrap();
        assert!(project_session.launch.recipe.arguments.is_empty());
    }

    /// Moving a conversation between the system Claude login, whose home
    /// is left unset, and a linked one is an account recovery both ways.
    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn moving_between_an_unset_and_a_linked_home_is_an_account_recovery() {
        let user = |name: &str| (name == "HOME").then(|| "/home/a".to_owned());
        let system = crate::account::Account::system(Provider::Claude);
        let linked = crate::account::Account::linked(
            Provider::Claude,
            uuid::Uuid::from_u128(7),
            "/home/a/.claude-work".into(),
        );
        let mut source = fresh_session(
            Provider::Claude,
            crate::model::TerminalId::new(),
            "/".into(),
            &system,
        )
        .unwrap();
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        system
            .bind_home_in(&mut source.launch.recipe, &user)
            .unwrap();
        assert!(
            source
                .launch
                .recipe
                .unset_environment
                .contains("CLAUDE_CONFIG_DIR")
        );
        let moved = |from: &Session, to: &crate::account::Account| {
            let mut replacement = from.clone();
            replacement.id = crate::model::TerminalId::new();
            replacement.proof = None;
            replacement.terminal = None;
            to.bind_home_in(&mut replacement.launch.recipe, &user)
                .unwrap();
            replacement
        };
        let on_linked = moved(&source, &linked);
        assert!(is_account_recovery(&source, &on_linked));
        assert!(is_account_recovery(&on_linked, &moved(&on_linked, &system)));
        // Staying on the same home changes no account.
        assert!(!is_account_recovery(&source, &moved(&source, &system)));
    }

    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn antigravity_recovery_changes_only_the_selected_home() {
        let provider = Provider::Antigravity;
        let account = crate::account::Account::system(provider);
        let mut source = fresh_session(
            provider,
            crate::model::TerminalId::new(),
            "/work".into(),
            &account,
        )
        .unwrap();
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.launch.recipe.arguments = vec!["--model".into(), "gemini".into()];
        let mut replacement = source.clone();
        replacement.id = crate::model::TerminalId::new();
        let account =
            crate::account::Account::linked(provider, uuid::Uuid::new_v4(), "/linked".into());
        account.bind_home(&mut replacement.launch.recipe).unwrap();
        assert!(is_account_recovery(&source, &replacement));
        assert!(is_account_recovery(&replacement, &source));
        replacement.launch.recipe.arguments.push("--sandbox".into());
        assert!(!is_account_recovery(&source, &replacement));
    }

    /// A conversation on the system login exports the home its sign-in
    /// does, and its probe reads: none unless cagents was started with one,
    /// so the CLI keeps one record of who the login is, in `~/.claude.json`.
    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn a_system_conversation_exports_the_home_its_probe_reads() {
        let system = crate::account::Account::system(Provider::Claude);
        let session = fresh_session(
            Provider::Claude,
            crate::model::TerminalId::new(),
            "/".into(),
            &system,
        )
        .unwrap();
        assert_eq!(
            session
                .launch
                .recipe
                .environment
                .get("CLAUDE_CONFIG_DIR")
                .map(std::path::PathBuf::from),
            system.launch_home()
        );
        assert_eq!(system.probe_environment(), None);
        // Left unset rather than out, so a daemon started with its own
        // `CLAUDE_CONFIG_DIR` does not hand it on.
        assert_eq!(
            session
                .launch
                .recipe
                .unset_environment
                .contains("CLAUDE_CONFIG_DIR"),
            system.launch_home().is_none()
        );
        if std::env::var_os("CLAUDE_CONFIG_DIR").is_none() {
            assert_eq!(system.launch_home(), None);
        }
    }

    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn claude_default_permissions_use_the_launch_home_and_account_settings_layer() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude");
        let cwd = home.path().join("project");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            config.join("settings.json"),
            r#"{"permissions":{"defaultMode":"auto"}}"#,
        )
        .unwrap();
        std::fs::write(
            config.join("settings.local.json"),
            r#"{"permissions":{"defaultMode":"plan"}}"#,
        )
        .unwrap();
        let mut recipe = LaunchRecipe {
            unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: cwd,
            environment: [("HOME".into(), home.path().to_string_lossy().into_owned())].into(),
        };
        assert_eq!(
            claude_configured_default_mode(&recipe).as_deref(),
            Some("auto")
        );
        recipe.working_directory = home.path().into();
        assert_eq!(claude_configured_default_mode(&recipe), None);
        recipe.working_directory = home.path().join("project");
        recipe.unset_environment.clear();
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "../.claude".into());
        assert_eq!(
            claude_configured_default_mode(&recipe).as_deref(),
            Some("auto")
        );
        recipe.unset_environment = ["HOME".into(), "CLAUDE_CONFIG_DIR".into()].into();
        assert_eq!(claude_configured_default_mode(&recipe), None);
    }

    /// cagents pins the system choice only on a managed account's native
    /// conversation; the account's terminal reads its own home's settings.
    #[test]
    #[cfg(feature = "host")]
    fn a_managed_claude_terminal_reads_its_own_settings() {
        let directory = tempfile::tempdir().unwrap();
        let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
        let account = homes.path(Provider::Claude, uuid::Uuid::new_v4());
        let system = directory.path().join("system");
        let project = directory.path().join("project");
        for path in [&account, &system, &project] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            system.join("settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        std::fs::write(
            account.join("settings.json"),
            r#"{"permissions":{"defaultMode":"plan"}}"#,
        )
        .unwrap();
        let recipe = LaunchRecipe {
            unset_environment: ["HOME".into(), "CLAUDE_CODE_PERMISSION_MODE".into()].into(),
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: project,
            environment: [("CLAUDE_CONFIG_DIR".into(), account.display().to_string())].into(),
        };
        assert_eq!(
            claude_configured_default_mode_in(&recipe, Some(&homes), Some(&system)).as_deref(),
            Some("bypassPermissions")
        );
        assert_eq!(
            claude_settings_default_mode(&recipe).as_deref(),
            Some("plan")
        );
    }

    #[test]
    #[cfg(any(feature = "host", feature = "ui"))]
    fn managed_claude_accounts_follow_the_current_global_permission_default() {
        let directory = tempfile::tempdir().unwrap();
        let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
        let account = homes.path(Provider::Claude, uuid::Uuid::new_v4());
        let system = directory.path().join("system");
        let project = directory.path().join("project");
        for path in [&account, &system, &project] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            system.join("settings.json"),
            r#"{"permissions":{"defaultMode":"auto"}}"#,
        )
        .unwrap();
        let mut recipe = LaunchRecipe {
            unset_environment: ["HOME".into()].into(),
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: project.clone(),
            environment: [("CLAUDE_CONFIG_DIR".into(), account.display().to_string())].into(),
        };
        let resolve = |recipe: &LaunchRecipe| {
            claude_configured_default_mode_in(recipe, Some(&homes), Some(&system))
        };
        assert_eq!(resolve(&recipe).as_deref(), Some("auto"));
        for settings in [
            r#"{"theme":"dark"}"#,
            r#"{"permissions":{"defaultMode":"plan"}}"#,
            r#"{"permissions":{"defaultMode":"default"}}"#,
            r#"{"permissions":{"defaultMode":"unknown"}}"#,
            r#"{"permissions":{"defaultMode":null}}"#,
            "malformed",
        ] {
            std::fs::write(account.join("settings.json"), settings).unwrap();
            assert_eq!(resolve(&recipe).as_deref(), Some("auto"), "{settings}");
        }
        for (settings, expected) in [
            (
                r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
                Some("bypassPermissions"),
            ),
            (r#"{"permissions":{"defaultMode":"plan"}}"#, Some("plan")),
            (
                r#"{"permissions":{"defaultMode":"default"}}"#,
                Some("manual"),
            ),
            ("{}", Some("manual")),
            (
                r#"{"permissions":{"defaultMode":"unknown"}}"#,
                Some("manual"),
            ),
            ("malformed", Some("manual")),
        ] {
            std::fs::write(system.join("settings.json"), settings).unwrap();
            assert_eq!(resolve(&recipe).as_deref(), expected, "{settings}");
        }
        std::fs::write(
            account.join("settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        std::fs::remove_file(system.join("settings.json")).unwrap();
        std::fs::create_dir(system.join("settings.json")).unwrap();
        assert_eq!(resolve(&recipe).as_deref(), Some("manual"));
        std::fs::remove_dir(system.join("settings.json")).unwrap();
        assert_eq!(resolve(&recipe).as_deref(), Some("manual"));
        recipe
            .environment
            .insert("CLAUDE_CODE_PERMISSION_MODE".into(), "auto".into());
        assert_eq!(resolve(&recipe), None);
        recipe
            .unset_environment
            .insert("CLAUDE_CODE_PERMISSION_MODE".into());
        assert_eq!(resolve(&recipe).as_deref(), Some("manual"));
        recipe.environment.remove("CLAUDE_CODE_PERMISSION_MODE");
        recipe
            .unset_environment
            .remove("CLAUDE_CODE_PERMISSION_MODE");
        std::fs::write(
            system.join("settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        std::fs::write(account.join("settings.json"), "{}").unwrap();
        std::fs::create_dir(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude/settings.local.json"),
            r#"{"permissions":{"defaultMode":"plan"}}"#,
        )
        .unwrap();
        assert_eq!(resolve(&recipe), None);
        std::fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
        recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            directory.path().join("linked").display().to_string(),
        );
        assert_eq!(resolve(&recipe), None);
        let linked = directory.path().join("linked");
        std::fs::create_dir(&linked).unwrap();
        std::fs::write(
            linked.join("settings.json"),
            r#"{"permissions":{"defaultMode":"plan"}}"#,
        )
        .unwrap();
        assert_eq!(resolve(&recipe).as_deref(), Some("plan"));
        recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            homes
                .path(Provider::Codex, uuid::Uuid::new_v4())
                .display()
                .to_string(),
        );
        assert_eq!(resolve(&recipe), None);
    }

    #[test]
    fn a_provider_is_offered_only_the_attachments_it_takes() {
        let directory = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: u64| {
            let path = directory.path().join(name);
            std::fs::File::create(&path)
                .unwrap()
                .set_len(bytes)
                .unwrap();
            path
        };
        let image = file("shot.PNG", 1024);
        let large_image = file("large.webp", 6 * MIB);
        let document = file("notes.pdf", 1024);
        let large_document = file("dump.bin", 21 * MIB);

        let codex = AttachmentRules::for_provider(Provider::Codex);
        assert_eq!(codex.accepted_size(&image), Some(1024));
        assert_eq!(codex.accepted_size(&large_image), Some(6 * MIB));
        assert_eq!(codex.accepted_size(&document), None);

        let claude = AttachmentRules::for_provider(Provider::Claude);
        assert_eq!(claude.accepted_size(&image), Some(1024));
        assert_eq!(claude.accepted_size(&large_image), None);
        assert_eq!(claude.accepted_size(&document), Some(1024));
        assert_eq!(claude.accepted_size(&large_document), None);
        assert_eq!(claude.max_count, Some(8));

        let omp = AttachmentRules::for_provider(Provider::Omp);
        assert_eq!(omp.accepted_size(&large_image), Some(6 * MIB));
        assert_eq!(omp.accepted_size(&large_document), Some(21 * MIB));

        // A folder, or a path that is not there, is no provider's attachment.
        for rules in [codex, claude, omp] {
            assert_eq!(rules.accepted_size(directory.path()), None);
            assert_eq!(
                rules.accepted_size(&directory.path().join("missing.png")),
                None
            );
        }
    }

    /// The daemon refuses to checkpoint a conversation whose launch cannot be
    /// rebuilt into an exact resume, and a refused checkpoint is what leaves a
    /// card with no upgrade lineage to be restored through. A native card that
    /// records its conversation in `session_id` and its storage in
    /// `--session-dir` has to pass that gate, including for a UUIDv7.
    #[test]
    fn the_persisted_native_launch_rebuilds_an_exact_resume_for_the_checkpoint() {
        let launch = Launch {
            provider: crate::agent::Provider::Omp,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: "omp".into(),
                arguments: vec![
                    "--session-dir".into(),
                    "/home/user/.omp/agent/sessions/native".into(),
                ],
                working_directory: "/home/user".into(),
                environment: Default::default(),
            },
            session_id: Some("01a0ab66-21d6-7065-9fe5-95f302b669e1".into()),
            draft_model: None,
        };
        let recipe = launch
            .terminal_recipe()
            .expect("a native launch naming its conversation is resumable");
        assert_eq!(
            recipe.arguments,
            [
                "--session-dir",
                "/home/user/.omp/agent/sessions/native",
                "--resume",
                "01a0ab66-21d6-7065-9fe5-95f302b669e1",
            ]
        );
    }

    /// The daemon and the stored card agree on which endpoint a Codex thread
    /// listens on, so the claim looks only at the first `--remote`, as the
    /// launch itself does, and never re-points an endpoint it did not allocate.
    #[test]
    fn codex_pane_allocation_preserves_external_endpoints_and_resume_identity() {
        let session = |arguments: &[&str], session_id: Option<&str>| Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: crate::model::TerminalId::new(),
            launch: Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    unset_environment: Default::default(),
                    program: "codex".into(),
                    arguments: arguments.iter().map(|&argument| argument.into()).collect(),
                    working_directory: "/home/user".into(),
                    environment: Default::default(),
                },
                session_id: session_id.map(str::to_owned),
                draft_model: None,
            },
            proof: None,
            terminal: None,
        };

        let root = std::path::Path::new("/daemon-temporary-root");
        let allocator = crate::model::HostSessionProof {
            host_session_id: "daemon".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let mut asked = session(&["--remote", "unix://"], None);
        let unstarted = asked.clone();
        assert!(asked.claim_owned_codex_listener(root, &allocator));
        asked.proof = Some(allocator.clone());
        assert!(asked.owns_codex_listener());
        assert!(unstarted.resolved_to_owned_codex_listener(&asked));
        let mut learned = asked.clone();
        learned.launch.session_id = Some("learned".into());
        assert!(
            unstarted.resolved_to_owned_codex_listener(&learned),
            "a new thread learns its identity as it starts"
        );
        let claimed = asked.clone();
        assert!(
            asked.claim_owned_codex_listener(
                std::path::Path::new("/different-ui-temp-root"),
                &allocator
            ),
            "an owned listener stays claimed"
        );
        assert_eq!(asked, claimed);

        for (arguments, session_id) in [
            (
                &["--remote", "unix:///elsewhere", "--remote", "unix://"][..],
                None,
            ),
            (&["--search"][..], None),
        ] {
            let mut other = session(arguments, session_id);
            let before = other.clone();
            assert!(
                !other.claim_owned_codex_listener(root, &allocator),
                "{arguments:?}"
            );
            assert_eq!(other, before);
        }

        let mut resumed = session(&["--remote", "unix://"], Some("begun"));
        let requested = resumed.clone();
        assert!(!resumed.claim_owned_codex_listener(root, &allocator));
        assert_eq!(
            resumed, requested,
            "a begun bare remote needs launch checks"
        );
        assert!(resumed.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
        resumed.proof = Some(allocator.clone());
        assert!(resumed.owns_codex_listener());
        assert!(requested.resolved_to_owned_codex_listener(&resumed));
        let mut changed = resumed.clone();
        changed.launch.session_id = Some("another-conversation".into());
        assert!(!requested.resolved_to_owned_codex_listener(&changed));
        let mut resumed = session(&["--remote=unix://"], Some("begun"));
        let requested = resumed.clone();
        assert!(!resumed.claim_owned_codex_listener(root, &allocator));
        assert_eq!(
            resumed, requested,
            "a begun bare remote needs launch checks"
        );
        assert!(resumed.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
        resumed.proof = Some(allocator.clone());
        assert!(resumed.owns_codex_listener());
        assert!(requested.resolved_to_owned_codex_listener(&resumed));

        // Reopened from history, a thread nothing serves takes a listener of
        // its own only when the daemon asks on its behalf, and only in place
        // of the shared daemon its bare remote names.
        let mut reopened = session(&["resume", "begun", "--remote", "unix://"], Some("begun"));
        let saved = reopened.clone();
        assert!(reopened.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
        reopened.proof = Some(allocator.clone());
        assert!(reopened.owns_codex_listener());
        assert!(saved.resolved_to_owned_codex_listener(&reopened));
        let mut renamed = reopened.clone();
        renamed.launch.session_id = Some("other".into());
        assert!(!saved.resolved_to_owned_codex_listener(&renamed));
        for (arguments, session_id) in [
            (&["--remote", "unix://"][..], None),
            (&["--remote", "unix:///shared/elsewhere"][..], Some("begun")),
            (&["--search"][..], Some("begun")),
        ] {
            let mut other = session(arguments, session_id);
            let before = other.clone();
            assert!(
                !other.claim_owned_codex_listener_for_unserved_thread(root, &allocator),
                "{arguments:?}"
            );
            assert_eq!(other, before);
        }

        // Proof rotation does not rewrite the allocator or the saved endpoint.
        let mut restored: Session =
            serde_json::from_str(&serde_json::to_string(&asked).unwrap()).unwrap();
        restored.proof.as_mut().unwrap().host_incarnation = "replacement".into();
        assert!(restored.owns_codex_listener());
        assert_eq!(restored.owned_codex_listener, claimed.owned_codex_listener);

        // Legacy descriptors retain their exact recipe, but the path suffix
        // alone supplies no ownership evidence to an unrelated reader.
        let mut legacy = serde_json::to_value(&asked).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("owned_codex_listener");
        let mut legacy: Session = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.owns_codex_listener());
        assert!(
            !legacy.claim_owned_codex_listener(std::path::Path::new("/unrelated-root"), &allocator)
        );
        assert_eq!(legacy.launch.recipe, asked.launch.recipe);
        assert!(legacy.claim_owned_codex_listener(root, &allocator));

        let mut unrelated = asked.clone();
        unrelated.launch.recipe.arguments[1] = format!(
            "unix:///unrelated/cagents-codex-{}/control.sock",
            unrelated.id
        );
        assert!(!unrelated.owns_codex_listener());
        assert!(!unstarted.resolved_to_owned_codex_listener(&unrelated));
        unrelated = asked.clone();
        unrelated
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .host_incarnation = "".into();
        assert!(!unrelated.owns_codex_listener());
    }
}

/// Shared native launch policy for UI drafts and durable daemon executions.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn fresh_session(
    provider: Provider,
    id: crate::model::TerminalId,
    working_directory: std::path::PathBuf,
    account: &crate::account::Account,
) -> Result<Session, String> {
    let mut recipe = LaunchRecipe {
        unset_environment: account
            .credential_overrides()
            .iter()
            .map(|name| (*name).into())
            .collect(),
        program: provider.executable().into(),
        arguments: Vec::new(),
        working_directory,
        environment: crate::model::agent_recovery::fresh_native_environment(provider, true),
    };
    // A device reports its daemon's startup environment. Its provider PATH
    // is resolved on the device when this draft starts.
    if crate::device::is_remote() {
        recipe.environment.remove("PATH");
    }
    if account.provider == provider
        && !(crate::device::is_remote()
            && matches!(account.home, crate::account::AccountHome::System))
    {
        account.bind_home(&mut recipe)?;
    }
    recipe
        .environment
        .retain(|name, _| !recipe.unset_environment.contains(name));
    match provider {
        // A shared listener lets CLI and native views use the same thread.
        Provider::Codex => recipe
            .arguments
            .extend(["--remote".into(), "unix://".into()]),
        Provider::Omp => {
            let root = provider
                .session_root(&recipe)
                .ok_or("Cannot locate the configured account for a new conversation")?;
            recipe.arguments.extend([
                "--session-dir".into(),
                root.join("sessions/native").to_string_lossy().into_owned(),
            ]);
        }
        Provider::Claude => {
            // Claude's stream-json/print transport reports `default` even when
            // the interactive CLI's configured default is Auto. Pin the
            // configured user choice before the first native prompt. Managed
            // logins follow the current global default; independent homes
            // retain their own. Explicit environment choices and project
            // settings remain under Claude's own handling.
            if let Some(mode) = claude_configured_default_mode(&recipe) {
                recipe.arguments.extend(["--permission-mode".into(), mode]);
            }
        }
        // An ACP agent opens a new session with no option of its own.
        // Antigravity's conversation follows the person's own settings when
        // its daemon starts it, on the machine that runs the agent.
        Provider::Antigravity | Provider::Muse => {
            if !provider.has_native_chat() {
                return Err(provider.native_chat_refusal());
            }
        }
    }
    Ok(Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id,
        launch: Launch {
            provider,
            recipe,
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
    })
}

/// Whether an Antigravity launch's command line names the mode it runs in, or
/// the switch that has it ask nothing: its own choice, which its settings do
/// not override. Antigravity's terminal has no spelling for its default, so a
/// native launch names that one as `--mode default` (see
/// [`apply_native_permission_mode`]).
#[cfg(any(feature = "host", feature = "ui"))]
pub fn antigravity_names_permissions(recipe: &LaunchRecipe) -> bool {
    antigravity_bypasses(recipe)
        || antigravity_mode(recipe).is_some()
        || crate::agent::antigravity::terminal_permission_override(&recipe.arguments).is_some()
}

/// Whether an Antigravity launch's command line has it approve everything.
pub fn antigravity_bypasses(recipe: &LaunchRecipe) -> bool {
    crate::agent::antigravity::bypass_options(&recipe.arguments)
        .next()
        .is_some()
}

/// Whether the person's own Antigravity settings, which a launch that names no
/// permission choice follows as `agy` does, say to ask nothing
/// (`toolPermission: always-proceed`). The settings are those of the machine
/// that runs the agent, which is where this runs for a conversation's daemon;
/// a window that shows a conversation of another device cannot read them.
/// A project's or an administrator's own choice is not read: Antigravity
/// documents no file for either that sets `toolPermission`.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn antigravity_configured_bypass(recipe: &LaunchRecipe) -> bool {
    if antigravity_names_permissions(recipe) {
        return false;
    }
    // An account's home, when the launch selects one, replaces the user's;
    // one that cannot be read asks.
    let Ok(selected) = crate::agent::antigravity::selected_home(&recipe.arguments) else {
        return false;
    };
    let home = launch_variable(recipe, "HOME")
        .map(std::path::PathBuf::from)
        .filter(|home| home.is_absolute());
    let Some(home) = home.as_deref().or(selected) else {
        return false;
    };
    crate::agent::antigravity::settings_proceed_without_asking(
        &crate::agent::antigravity::settings_path(selected, home),
    )
}

#[cfg(any(feature = "host", feature = "ui"))]
pub fn claude_configured_default_mode(recipe: &LaunchRecipe) -> Option<String> {
    if crate::device::is_remote()
        || launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some()
    {
        return None;
    }
    draft_permission::claude_configured_mode(recipe, || {
        let homes = crate::account::home::Homes::installation();
        let system_home = crate::account::Account::system(Provider::Claude).resolved_home();
        claude_configured_default_mode_in(recipe, homes.as_ref(), system_home.as_deref())
    })
}

/// The `permissions.defaultMode` a Claude CLI reads itself under `recipe`:
/// its own configuration home's, without the system choice cagents pins
/// for a managed account's native conversation, which a terminal does not
/// receive. A project's own choice, or a remote device's, is unknown.
#[cfg(feature = "host")]
pub(crate) fn claude_settings_default_mode(recipe: &LaunchRecipe) -> Option<String> {
    if crate::device::is_remote() {
        return None;
    }
    claude_configured_default_mode_in(recipe, None, None)
}

#[cfg(any(feature = "host", feature = "ui"))]
fn claude_configured_default_mode_in(
    recipe: &LaunchRecipe,
    homes: Option<&crate::account::home::Homes>,
    system_home: Option<&std::path::Path>,
) -> Option<String> {
    fn setting(path: &std::path::Path) -> Result<Option<String>, ()> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        let settings: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
        let settings = settings.as_object().ok_or(())?;
        let Some(permissions) = settings.get("permissions") else {
            return Ok(None);
        };
        let Some(value) = permissions.as_object().ok_or(())?.get("defaultMode") else {
            return Ok(None);
        };
        let mode = value.as_str().ok_or(())?;
        matches!(
            mode,
            "default"
                | "manual"
                | "auto"
                | "acceptEdits"
                | "plan"
                | "dontAsk"
                | "bypassPermissions"
        )
        .then(|| Some(mode.to_owned()))
        .ok_or(())
    }

    if launch_variable(recipe, "CLAUDE_CODE_PERMISSION_MODE").is_some() {
        // An explicit environment choice outranks settings.
        return None;
    }
    let (user_home, root) = claude_launch_homes(recipe)?;
    if claude_project_setting(
        recipe,
        user_home.as_deref(),
        &root,
        &["settings.local.json", "settings.json"],
        |path| setting(path).ok().flatten().is_some(),
    ) {
        return None;
    }

    // A managed home isolates a login, not the user's permission preference.
    // Its settings were copied when the account was created and may now be
    // stale. Read the current system choice; explicit launch and project
    // choices still take precedence. Linked homes keep independent settings.
    if homes.is_some_and(|homes| {
        homes
            .managed_identity(&root)
            .is_some_and(|(provider, _)| provider == Provider::Claude)
    }) {
        let mode = system_home
            .and_then(|home| setting(&home.join("settings.json")).ok())
            .flatten();
        // Pin Manual too when the global choice is absent/default, otherwise
        // Claude would fall back to a stale managed-home permission default.
        // Invalid/unreadable global settings must not resurrect stale YOLO.
        return Some(match mode {
            Some(mode) if mode != "default" => mode,
            _ => "manual".to_owned(),
        });
    }

    // Local settings belong to a project; a settings.local.json beside the
    // account's user settings is not a user configuration layer.
    setting(&root.join("settings.json"))
        .ok()?
        .filter(|mode| mode != "default")
}

#[cfg(any(feature = "host", feature = "ui"))]
fn launch_variable(recipe: &LaunchRecipe, name: &str) -> Option<String> {
    (!recipe.unset_environment.contains(name))
        .then(|| {
            recipe
                .environment
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
        })
        .flatten()
        .filter(|value| !value.is_empty())
}

#[cfg(any(feature = "host", feature = "ui"))]
fn claude_launch_homes(
    recipe: &LaunchRecipe,
) -> Option<(Option<std::path::PathBuf>, std::path::PathBuf)> {
    let resolve = |path: std::path::PathBuf| {
        if path.is_absolute() {
            path
        } else {
            recipe.working_directory.join(path)
        }
    };
    let user_home = launch_variable(recipe, "HOME")
        .map(std::path::PathBuf::from)
        .map(resolve);
    let root = launch_variable(recipe, "CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .map(resolve)
        .or_else(|| user_home.as_ref().map(|home| home.join(".claude")))?;
    Some((user_home, root))
}

#[cfg(any(feature = "host", feature = "ui"))]
fn claude_project_setting(
    recipe: &LaunchRecipe,
    user_home: Option<&std::path::Path>,
    root: &std::path::Path,
    files: &[&str],
    has_setting: impl Fn(&std::path::Path) -> bool,
) -> bool {
    let account_settings = std::fs::canonicalize(root.join("settings.json")).ok();
    for directory in recipe.working_directory.ancestors() {
        if user_home == Some(directory) {
            if recipe.working_directory == directory
                && files.contains(&"settings.local.json")
                && has_setting(&directory.join(".claude/settings.local.json"))
            {
                // HOME itself can be a project cwd. Its local setting then
                // belongs to that session, but never to descendant projects.
                return true;
            }
            break;
        }
        if files.iter().any(|name| {
            let path = directory.join(".claude").join(name);
            if account_settings.is_some() && std::fs::canonicalize(&path).ok() == account_settings {
                return false;
            }
            has_setting(&path)
        }) {
            return true;
        }
    }

    false
}

#[cfg(feature = "host")]
pub fn managed_claude_attribution(
    recipe: &LaunchRecipe,
    homes: &crate::account::home::Homes,
    system_home: &std::path::Path,
    sources: &str,
) -> Option<serde_json::Value> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    fn attribution(path: &std::path::Path) -> Option<serde_json::Value> {
        const MAX_SETTINGS: u64 = 1024 * 1024;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let bytes = crate::fs_safety::read_bounded(&mut file, MAX_SETTINGS).ok()?;
        if bytes.len() as u64 > MAX_SETTINGS {
            return None;
        }
        let settings: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        settings
            .get("attribution")
            .filter(|value| {
                value.as_bool() == Some(false)
                    || value.as_object().is_some_and(|fields| {
                        fields
                            .get("commit")
                            .is_none_or(serde_json::Value::is_string)
                            && fields.get("pr").is_none_or(serde_json::Value::is_string)
                            && fields
                                .get("sessionUrl")
                                .is_none_or(serde_json::Value::is_boolean)
                    })
            })
            .cloned()
    }

    let enabled = |name| sources.split(',').any(|source| source.trim() == name);
    if !enabled("user") {
        return None;
    }
    let (user_home, root) = claude_launch_homes(recipe)?;
    if !homes
        .managed_identity(&root)
        .is_some_and(|(provider, _)| provider == Provider::Claude)
    {
        return None;
    }
    let cwd = &recipe.working_directory;
    let shared = cwd.join(".claude/settings.json");
    if enabled("project")
        && attribution(&shared).is_some()
        && shared.canonicalize().ok() != root.join("settings.json").canonicalize().ok()
    {
        return None;
    }
    if enabled("local") {
        // Current Claude reads personal settings from the primary checkout
        // and continues to read a legacy local file from the starting cwd.
        let from_cwd = attribution(&cwd.join(".claude/settings.local.json")).is_some();
        let from_checkout = || {
            let primary = claude_local_checkout(cwd)?;
            if &primary == cwd || user_home.as_ref() == Some(&primary) {
                return None;
            }
            let uid = unsafe { libc::geteuid() };
            for path in [
                primary.clone(),
                primary.join(".git"),
                primary.join(".claude"),
            ] {
                match std::fs::metadata(path) {
                    Ok(metadata) if metadata.uid() == uid => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return None,
                }
            }
            attribution(&primary.join(".claude/settings.local.json"))
        };
        if from_cwd || from_checkout().is_some() {
            return None;
        }
    }
    attribution(&system_home.join("settings.json"))
}

/// Find the checkout whose personal settings apply to this Claude session.
#[cfg(feature = "host")]
fn claude_local_checkout(directory: &std::path::Path) -> Option<std::path::PathBuf> {
    let (checkout, git) = directory.ancestors().find_map(|checkout| {
        crate::project_location::git_directories(checkout).map(|git| (checkout, git))
    })?;
    if git.private == git.common {
        return Some(checkout.to_path_buf());
    }
    if git.common.file_name().is_some_and(|name| name == ".git") {
        return git.common.parent().map(std::path::Path::to_path_buf);
    }
    crate::repository::RepositoryService::system("git")
        .managed_primary_checkout(directory, &crate::repository::CancellationToken::new())
        .ok()
        .flatten()
}
