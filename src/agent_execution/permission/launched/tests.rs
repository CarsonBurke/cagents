use super::super::{BYPASS, Claude, Tier};
use super::*;

/// What goes with a session's process, as a later daemon reads it.
fn passed_on<T: Serialize + serde::de::DeserializeOwned>(record: &T) -> T {
    serde_json::from_str(&serde_json::to_string(record).unwrap()).unwrap()
}

#[test]
fn a_ceiling_reads_back_from_its_record_as_it_was() {
    // Antigravity's bypass is a switch, not one of its modes.
    let mut modes = vec![(
        Provider::Antigravity,
        Mode::Acp(Claude::BypassPermissions, BYPASS),
    )];
    for provider in Provider::ALL {
        let named = provider
            .permission_modes()
            .iter()
            .filter_map(|name| Mode::parse(provider, name));
        modes.extend(
            Mode::strictest(provider)
                .into_iter()
                .chain(named)
                .map(|mode| (provider, mode)),
        );
    }
    let mut ceilings = vec![
        Ceiling::unknown(),
        Ceiling::unknown().without_provider_escalation(),
    ];
    for provider in Provider::ALL {
        ceilings.push(Ceiling::confirmed(provider, None));
        ceilings.push(Ceiling::confirmed(provider, Some("a newer")));
    }
    for (provider, mode) in modes {
        let ceiling = Ceiling {
            mode: Some(mode),
            ..Ceiling::confirmed(provider, None)
        };
        ceilings.extend(
            [
                Restriction::WithheldTools,
                Restriction::Sandbox,
                Restriction::StrictReview,
                Restriction::Review,
                Restriction::PermissionRules,
                Restriction::UnreadableSettings,
            ]
            .map(|restriction| ceiling.clone().restricted(restriction)),
        );
        ceilings.push(ceiling);
    }
    for ceiling in ceilings {
        let held = passed_on(&LaunchedCeiling::from(&ceiling));
        assert_eq!(Ceiling::from(held), ceiling);
    }
}

#[test]
fn a_name_this_version_does_not_know_counts_as_asking() {
    let read = |record: serde_json::Value| {
        Ceiling::from(serde_json::from_value::<LaunchedCeiling>(record).unwrap())
    };
    for (record, told) in [
        (
            serde_json::json!({"provider": "claude", "mode": "newer"}),
            "newer mode, which cagents can't rank",
        ),
        (
            serde_json::json!({
                "provider": "claude", "capped": "newer", "reported": "newer mode with a rule",
            }),
            "newer mode with a rule",
        ),
        // A mode says nothing without its provider.
        (
            serde_json::json!({"provider": "newer", "mode": "bypassPermissions"}),
            "bypassPermissions mode, which cagents can't rank",
        ),
        (
            serde_json::json!({"mode": "bypassPermissions", "added": {"later": true}}),
            "bypassPermissions mode, which cagents can't rank",
        ),
    ] {
        let ceiling = read(record.clone());
        assert_eq!(ceiling.tier(), Tier::Ask, "{record}");
        let refused = ceiling
            .child(Provider::Claude, Some("acceptEdits"))
            .unwrap_err();
        assert!(refused.contains(told), "{refused}");
        // Nor does it say that no sandbox confines the session.
        assert!(ceiling.sandbox().is_some(), "{record}");
    }
    assert_eq!(read(serde_json::json!({})), Ceiling::unknown());
}

#[cfg(feature = "host")]
fn claude(root: &std::path::Path, arguments: &[&str]) -> crate::model::LaunchRecipe {
    let (config, project) = (root.join("account"), root.join("project"));
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    crate::model::LaunchRecipe {
        program: "claude".into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: project,
        environment: [("HOME", root), ("CLAUDE_CONFIG_DIR", config.as_path())]
            .map(|(name, path)| (name.into(), path.display().to_string()))
            .into(),
        unset_environment: ["CLAUDE_CODE_PERMISSION_MODE".into()].into(),
    }
}

#[cfg(feature = "host")]
#[test]
fn a_terminal_taken_up_is_held_to_what_it_started_with() {
    let root = tempfile::tempdir().unwrap();
    let recipe = claude(root.path(), &[]);
    let settings = root.path().join("account/settings.json");
    let choose = |mode: &str| {
        let chosen = serde_json::json!({"permissions": {"defaultMode": mode}});
        std::fs::write(&settings, chosen.to_string()).unwrap();
    };
    for (mode, tier) in [
        ("plan", Tier::ReadOnly),
        ("acceptEdits", Tier::AutoEdit),
        ("bypassPermissions", Tier::Full),
    ] {
        choose(mode);
        let launched = Ceiling::terminal_launch_snapshot(&recipe).unwrap();
        assert_eq!(launched.tier(), tier, "{mode}");
        // Its agent, which can write them, chooses another.
        choose("bypassPermissions");
        let held = passed_on(&LaunchedCeiling::from(&launched));
        assert_eq!(
            Ceiling::terminal_taken_up(&recipe, Some(held)),
            Some(launched),
            "{mode}"
        );
    }

    // An earlier version noted nothing, so a mode that only the settings name
    // counts as asking, unless it allows less.
    let unnoted = |recipe| Ceiling::terminal_taken_up(recipe, None).unwrap().tier();
    assert_eq!(unnoted(&recipe), Tier::Ask);
    choose("plan");
    assert_eq!(unnoted(&recipe), Tier::ReadOnly);
    let named = claude(root.path(), &["--permission-mode", "acceptEdits"]);
    assert_eq!(unnoted(&named), Tier::AutoEdit);

    let shell = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        ..recipe
    };
    assert_eq!(Ceiling::terminal_taken_up(&shell, None), None);
}

#[cfg(feature = "host")]
#[test]
fn a_running_conversations_directory_can_only_confine_it() {
    let root = tempfile::tempdir().unwrap();
    let launch = claude(root.path(), &[]);
    const ON: &str = r#"{"sandbox":{"enabled":true}}"#;
    const OFF: &str = r#"{"sandbox":{"enabled":false}}"#;
    let sandbox = Some(Restriction::Sandbox);
    let unreadable = Some(Restriction::UnreadableSettings);
    for (account, project, starting, running) in [
        (OFF, OFF, None, None),
        (OFF, ON, sandbox, sandbox),
        (OFF, "{", unreadable, unreadable),
        // Which its agent, who can write the project's, may have done since.
        (ON, OFF, None, sandbox),
    ] {
        std::fs::write(root.path().join("account/settings.json"), account).unwrap();
        let local = root.path().join("project/.claude/settings.local.json");
        std::fs::write(local, project).unwrap();
        let named = format!("{account} {project}");
        let start = Ceiling::conversation_launch_sandbox(Provider::Claude, &launch);
        assert_eq!(start, starting, "{named}");
        let now = Ceiling::conversation_running_sandbox(Provider::Claude, &launch);
        assert_eq!(now, running, "{named}");
    }
}
