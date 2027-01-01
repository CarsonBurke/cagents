use super::*;
use crate::agent::muse::{READ_ONLY, SANDBOXED_ALLOW_ALL};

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

/// The switch alone still asks before edits on an organisation's account, so
/// the terminal gets Antigravity's own mode for them too, and reads as the
/// one mode the person chose.
#[test]
fn an_antigravity_chat_that_asks_nothing_asks_nothing_in_its_terminal() {
    use crate::agent::antigravity::BYPASS_SWITCH;

    let id = "98608bab-5eb6-4cf5-8f9b-46019bf29df7";
    for (arguments, mode) in [
        (&[BYPASS_SWITCH, "--model", "m"][..], None),
        (
            &["--mode", "default", "--model", "m"],
            Some(ANTIGRAVITY_BYPASS),
        ),
    ] {
        let launch = Launch {
            provider: Provider::Antigravity,
            recipe: recipe(arguments),
            session_id: Some(id.into()),
            draft_model: None,
        };
        let terminal = launch.terminal_recipe_with_permission_mode(mode).unwrap();
        let count = |argument: &str| {
            terminal
                .arguments
                .iter()
                .filter(|given| *given == argument)
                .count()
        };
        assert_eq!(count(BYPASS_SWITCH), 1, "{:?}", terminal.arguments);
        assert_eq!(count("--mode"), 1, "{:?}", terminal.arguments);
        assert_eq!(
            terminal.arguments[terminal.arguments.len() - 4..],
            ["--mode", "accept-edits", "--conversation", id]
        );
        assert_eq!(
            acp_permission_mode(&terminal, Provider::Antigravity).as_deref(),
            Some(ANTIGRAVITY_BYPASS)
        );
        assert!(launch.resumes_in_terminal(&terminal));

        // An older daemon left the session mode out.
        let mut older = terminal.clone();
        let at = older.arguments.len() - 4;
        older.arguments.drain(at..at + 2);
        assert!(launch.resumes_in_terminal(&older));
        let mut other = terminal;
        other.arguments[at + 1] = "plan".into();
        assert!(!launch.resumes_in_terminal(&other));
    }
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
        permissive.arguments[3] = r#"{"agentMode":"","toolPermission":"always-proceed"}"#.into();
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

/// Muse's sandbox goes with the mode that allows everything, and stays off in
/// another only where the launch itself turned it off there.
#[test]
fn muses_sandbox_follows_the_mode_its_launch_is_given() {
    let muse = |arguments: &[&str]| {
        let mut launch = recipe(arguments);
        launch.program = "muse".into();
        launch
    };
    let full = "bypassPermissions";
    for (arguments, mode) in [
        (&[][..], "auto"),
        (&["--approval-mode", "never"], SANDBOXED_ALLOW_ALL),
        (&["--disable-approval"], SANDBOXED_ALLOW_ALL),
        (&["--approval-mode", "never", "--disable-sandbox"], full),
        (&["--yolo"], full),
        (&["--approval-mode", full], full),
        (&["--approval-mode", "allowAll"], full),
        (&["--yolo", "--approval-mode", "on-request"], "auto"),
        (&["--disable-sandbox"], "auto"),
        (&["--approval-mode", READ_ONLY], READ_ONLY),
    ] {
        let launch = muse(arguments);
        assert_eq!(
            acp_permission_mode(&launch, Provider::Muse).as_deref(),
            Some(mode),
            "{arguments:?}"
        );
    }

    for (arguments, mode, native, terminal) in [
        (
            &["--approval-mode", "on-request"][..],
            full,
            &["--approval-mode", full][..],
            &["--approval-mode", "never", "--disable-sandbox"][..],
        ),
        // Muse refuses the switch given twice.
        (
            &["--disable-sandbox", "--approval-mode", "never"],
            full,
            &["--disable-sandbox", "--approval-mode", full],
            &["--disable-sandbox", "--approval-mode", "never"],
        ),
        (
            &["--approval-mode", "never", "--disable-sandbox"],
            "auto",
            &["--approval-mode", "on-request"],
            &["--approval-mode", "on-request"],
        ),
        (
            &["--yolo"],
            "manual",
            &["--trust-workspace", "--approval-mode", "untrusted"],
            &["--trust-workspace", "--approval-mode", "untrusted"],
        ),
        (
            &["--approval-mode", "never", "--disable-sandbox"],
            SANDBOXED_ALLOW_ALL,
            &["--approval-mode", "never"],
            &["--approval-mode", "never"],
        ),
        (
            &["--disable-sandbox", "--approval-mode", "on-request"],
            "manual",
            &["--disable-sandbox", "--approval-mode", "untrusted"],
            &["--disable-sandbox", "--approval-mode", "untrusted"],
        ),
    ] {
        let mut launch = muse(arguments);
        assert!(apply_native_permission_mode(
            &mut launch,
            Provider::Muse,
            mode
        ));
        assert_eq!(launch.arguments, native, "{arguments:?} to {mode}");
        assert_eq!(
            acp_permission_mode(&launch, Provider::Muse).as_deref(),
            Some(mode)
        );
        let mut launch = muse(arguments);
        apply_terminal_permission_mode(&mut launch, Provider::Muse, Some(mode)).unwrap();
        assert_eq!(launch.arguments, terminal, "{arguments:?} to {mode}");
    }
    // One whose mode nobody confirmed keeps what its launch says.
    for (arguments, kept) in [
        (
            &["--approval-mode", "never"][..],
            &["--approval-mode", "never"][..],
        ),
        (
            &["--approval-mode", full],
            &["--approval-mode", "never", "--disable-sandbox"],
        ),
        (&["--yolo"], &["--yolo"]),
    ] {
        let mut launch = muse(arguments);
        apply_terminal_permission_mode(&mut launch, Provider::Muse, None).unwrap();
        assert_eq!(launch.arguments, kept);
    }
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
        ("manual", &["untrusted"][..]),
        ("auto", &["on-request"]),
        (SANDBOXED_ALLOW_ALL, &["never"]),
        ("bypassPermissions", &["never", "--disable-sandbox"]),
    ] {
        let terminal = launch
            .terminal_recipe_with_permission_mode(Some(mode))
            .unwrap();
        assert_eq!(terminal.program, launch.recipe.program);
        assert_eq!(
            terminal.arguments,
            [
                &[
                    "resume",
                    id,
                    "--disable-write",
                    "--model",
                    "m",
                    "--approval-mode",
                ][..],
                approval
            ]
            .concat()
        );
        assert!(launch.resumes_in_terminal(&terminal));
    }
    // Older daemons left the sandbox as the launch had it in every mode.
    let mut open = launch.clone();
    open.recipe.arguments = ["--approval-mode=never", "--disable-sandbox"]
        .map(str::to_owned)
        .into();
    let mut issued_by_older_daemon = open.terminal_recipe().unwrap();
    issued_by_older_daemon.arguments = [
        "resume",
        id,
        "--disable-sandbox",
        "--approval-mode",
        "untrusted",
    ]
    .map(str::to_owned)
    .into();
    assert!(open.resumes_in_terminal(&issued_by_older_daemon));
    // One the launch kept in the sandbox never hands off to one without, but
    // as the mode that has none.
    assert!(!launch.resumes_in_terminal(&{
        let mut escaped = launch
            .terminal_recipe_with_permission_mode(Some("manual"))
            .unwrap();
        escaped.arguments.push("--disable-sandbox".into());
        escaped
    }));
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
