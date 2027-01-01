use super::*;
use crate::tests::Fixture;

/// What a Claude Code chat starts with in a project that is off.
#[derive(Debug)]
struct Started {
    arguments: Vec<String>,
    /// What it is restricted to besides its own settings.
    handed: Value,
    /// The text of its row.
    says: Option<String>,
}

impl Started {
    /// The settings the chat is given, null where it has none.
    fn settings(&self) -> Value {
        fresh::claude_option(&self.arguments, "--settings").map_or(Value::Null, |settings| {
            serde_json::from_str(settings).unwrap()
        })
    }
}

fn says(notice: Item) -> String {
    match notice.content {
        ItemContent::Delivery { body, summary, .. } => {
            assert_eq!(summary, "This project is off");
            body
        }
        _ => panic!("the row is not a notice"),
    }
}

fn claude(fixture: &Fixture, directory: &str, arguments: &[&str]) -> Result<Started, String> {
    let place = fixture.place(directory).unwrap();
    claude_in(fixture, &place, directory, arguments, None)
}

/// The same for a `place` that isn't a project itself, or a person whose own
/// settings start a chat in `own_mode`.
fn claude_in(
    fixture: &Fixture,
    place: &Place,
    directory: &str,
    arguments: &[&str],
    own_mode: Option<&str>,
) -> Result<Started, String> {
    let recipe = fixture.recipe(directory, arguments);
    let mut arguments = recipe.arguments.clone();
    let off = start_claude_off(&mut arguments, &recipe, place, own_mode, None, false)?;
    Ok(Started {
        arguments,
        handed: off.limits.into(),
        says: off.notice.map(says),
    })
}

/// The settings of a launch that sets a password.
const SECRET: &str = r#"{"env": {"DATABASE_PASSWORD": "hunter2"}}"#;

/// What `project` limits for a person with the settings `own`, in a chat
/// started with `launch`.
fn limited(project: Value, own: Option<Value>, launch: Value) -> (Value, Vec<String>) {
    let Limits { handed, left } = limits(&project, own.as_ref(), &launch, Path::new("/work"));
    (handed, left.into_iter().collect())
}

/// What cagents hands back holds the same as in the project's own files, from
/// each of them.
#[test]
fn what_a_project_forbids_holds_in_a_claude_chat_without_its_files() {
    let fixture = Fixture::new();
    fixture.write("worktree/src/main.rs", "");
    fixture.write(
        "worktree/src/.claude/settings.json",
        r#"{
            "permissions": {
                "allow": ["Bash(make)"],
                "deny": ["Read(/secrets/**)", "Bash(curl:*)"],
                "ask": ["Bash(git push:*)"],
                "additionalDirectories": ["../shared"]
            },
            "env": {"TOKEN": "value"},
            "hooks": {"SessionStart": []},
            "apiKeyHelper": "./helper"
        }"#,
    );
    for (file, rule) in [
        ("worktree/src/.claude/settings.local.json", "Bash(here)"),
        ("worktree/.claude/settings.local.json", "Bash(checkout)"),
        ("project/.claude/settings.local.json", "Bash(main)"),
    ] {
        fixture.write(
            file,
            &json!({"permissions": {"deny": [rule], "allow": ["Bash(rm:*)"]}}).to_string(),
        );
    }
    let directory = fixture.path("worktree/src").to_string_lossy().into_owned();
    let deny = [
        format!("Read(/{directory}/secrets/**)"),
        "Bash(curl:*)".into(),
        "Bash(main)".into(),
        "Bash(checkout)".into(),
        "Bash(here)".into(),
    ];

    let started = claude(&fixture, "worktree/src", &["--model", "opus"]).unwrap();

    assert_eq!(
        started.settings(),
        json!({"permissions": {"deny": deny, "ask": ["Bash(git push:*)"]}})
    );
    assert_eq!(started.handed, started.settings());
    assert_eq!(
        started.arguments[..5],
        ["--model", "opus", "--setting-sources", "user", "--settings"]
    );
    assert_eq!(started.arguments.len(), 6);
    let says = started.says.unwrap();
    assert!(says.contains("deny and ask rules still apply"), "{says}");
    assert!(!says.contains("couldn’t"), "{says}");
}

#[test]
fn a_claude_launchs_own_choices_stand_beside_what_the_project_forbids() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"deny": ["Bash(curl:*)"]}, "disableWorkflows": true}"#,
    );
    let own = r#"{"attribution":{"commit":""},"disableWorkflows":false,"permissions":{"deny":["Bash(rm:*)"]}}"#;
    fixture.write("project/own.json", own);
    let settings = json!({
        "attribution": {"commit": ""},
        "disableWorkflows": false,
        "permissions": {"deny": ["Bash(curl:*)", "Bash(rm:*)"]},
    });
    for (launch, sources) in [
        (&["--settings", own, "--verbose"][..], "user"),
        (&["--settings", "own.json", "--verbose"][..], "user"),
        (
            &[
                "--setting-sources=user,project",
                "--settings",
                own,
                "--verbose",
            ][..],
            "user",
        ),
        (
            &[
                "--setting-sources",
                "project",
                "--verbose",
                "--settings",
                own,
            ][..],
            "",
        ),
    ] {
        let started = claude(&fixture, "project", launch).unwrap();
        assert_eq!(started.settings(), settings, "{launch:?}");
        assert_eq!(
            started.arguments[..4],
            ["--verbose", "--setting-sources", sources, "--settings"]
        );
        assert_eq!(started.arguments.len(), 5);
        // What the project didn't ask for isn't told to be its doing.
        assert_eq!(
            started.handed,
            json!({"permissions": {"deny": ["Bash(curl:*)"]}})
        );
    }
    // The settings a chat is started with can't be added to unread.
    let refused = claude(&fixture, "project", &["--settings", "gone.json"]).unwrap_err();
    assert!(refused.contains("the settings the chat is started with"));
    // Nor can they be put in an option where a file holds a secret.
    fixture.write("project/secret.json", SECRET);
    let refused = claude(&fixture, "project", &["--settings", "secret.json"]).unwrap_err();
    assert!(refused.contains("a password or key"), "{refused}");
    assert!(!refused.contains("hunter2"), "{refused}");
    // A value that looks like an option is still a value.
    let quoting = ["--append-system-prompt", "--settings"];
    let started = claude(&fixture, "project", &quoting).unwrap();
    assert_eq!(started.arguments[..2], quoting);
}

#[test]
fn a_claude_launch_without_the_projects_files_is_left_as_it_is() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"deny": ["Bash(curl:*)"]}}"#,
    );
    for launch in [
        &["--setting-sources", "user"][..],
        &["--setting-sources="],
        &["--bare", "--setting-sources", "user"],
        &["--safe-mode", "--setting-sources="],
    ] {
        let started = claude(&fixture, "project", launch).unwrap();
        assert_eq!(started.arguments, launch);
        assert_eq!(started.says, None);
    }
    // Nothing to say where the project brings nothing, and its files are left
    // out all the same: they may come later.
    let started = claude(&fixture, "worktree", &[]).unwrap();
    assert_eq!(started.arguments, ["--setting-sources", "user"]);
    assert_eq!(started.says, None);
}

/// Claude Code still goes by a project's settings files with either switch.
#[test]
fn a_reduced_claude_launch_starts_without_the_projects_files_too() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{
            "permissions": {"deny": ["Bash(curl:*)"], "allow": ["Bash(make)"]},
            "env": {"ANTHROPIC_API_KEY": "value"},
            "apiKeyHelper": "./helper"
        }"#,
    );
    fixture.write(
        "project/.claude/settings.local.json",
        r#"{"permissions": {"ask": ["Bash(git push:*)"]}}"#,
    );
    let both = json!({"permissions": {"deny": ["Bash(curl:*)"], "ask": ["Bash(git push:*)"]}});
    let shared = json!({"permissions": {"deny": ["Bash(curl:*)"]}});
    for switch in ["--bare", "--safe-mode"] {
        for (named, sources, limits) in [
            (&[] as &[&str], "user", &both),
            (
                &["--setting-sources", "user,project,local"][..],
                "user",
                &both,
            ),
            (&["--setting-sources=user,project"][..], "user", &shared),
            (&["--setting-sources", "project"][..], "", &shared),
        ] {
            // Whichever comes first.
            for launch in [
                [&[switch][..], named].concat(),
                [named, &[switch][..]].concat(),
            ] {
                let started = claude(&fixture, "project", &launch).unwrap();
                assert_eq!(
                    started.arguments[..4],
                    [switch, "--setting-sources", sources, "--settings"],
                    "{launch:?}"
                );
                assert_eq!(started.arguments.len(), 5, "{launch:?}");
                assert_eq!(started.settings(), *limits, "{launch:?}");
                assert_eq!(started.handed, *limits, "{launch:?}");
                assert!(started.says.is_some(), "{launch:?}");
            }
        }
    }
}

#[test]
fn nothing_a_project_allows_is_handed_back() {
    let widens = json!({
        "permissions": {
            "allow": ["Bash"], "additionalDirectories": ["/"],
            "blockReadsOutsideWorkingDirectories": false,
        },
        "sandbox": {
            "enabled": false,
            "excludedCommands": ["*"],
            "autoAllowBashIfSandboxed": true,
            "allowUnsandboxedCommands": true,
            "network": {"allowedDomains": ["*"], "allowLocalBinding": true},
            "filesystem": {"allowWrite": ["/"]},
        },
        "env": {"A": "b"}, "hooks": {}, "apiKeyHelper": "x",
        "enableAllProjectMcpServers": true,
        "disableWorkflows": false,
        "enableArtifact": true,
        "enabledPlugins": {"on@here": true},
        "crossSessionInbound": "accept",
        "model": "opus",
    });
    assert_eq!(
        limited(widens, Some(Value::Null), Value::Null),
        (Value::Null, vec![])
    );
}

#[test]
fn a_single_limit_is_handed_back_only_where_it_is_stricter() {
    let nothing = || (Value::Null, Vec::<String>::new());
    let mode = |mode: &str| json!({"permissions": {"defaultMode": mode}});
    // The mode a chat starts in.
    for (project, persons, handed) in [
        ("plan", Value::Null, true),
        ("default", Value::Null, false),
        ("acceptEdits", Value::Null, false),
        ("default", mode("acceptEdits"), true),
        ("manual", mode("default"), false),
        ("bypassPermissions", mode("plan"), false),
    ] {
        let expected = if handed {
            (mode(project), vec![])
        } else {
            nothing()
        };
        assert_eq!(
            limited(mode(project), Some(persons), Value::Null),
            expected,
            "{project}"
        );
    }
    assert_eq!(
        limited(mode("plan"), Some(Value::Null), mode("acceptEdits")),
        nothing(),
        "the chat's own mode comes first"
    );
    for (project, persons) in [
        (mode("plan"), None),
        (mode("plan"), Some(mode("some"))),
        (mode("some"), Some(Value::Null)),
    ] {
        assert_eq!(
            limited(project, persons, Value::Null),
            (Value::Null, vec!["permissions.defaultMode".into()])
        );
    }
    // A list of all that is allowed limits only where there is no other.
    let only = json!({"allowedMcpServers": [{"serverName": "docs"}]});
    assert_eq!(
        limited(only.clone(), Some(Value::Null), Value::Null),
        (only.clone(), vec![])
    );
    for persons in [None, Some(json!({"allowedMcpServers": []}))] {
        assert_eq!(
            limited(only.clone(), persons, Value::Null),
            (Value::Null, vec!["allowedMcpServers".into()])
        );
    }
    let messages = |mode: &str| json!({"crossSessionInbound": mode});
    assert_eq!(
        limited(messages("hold"), Some(messages("accept")), Value::Null).0,
        messages("hold")
    );
    assert_eq!(
        limited(messages("hold"), Some(messages("refuse")), Value::Null),
        nothing()
    );
}

#[test]
fn what_limits_a_chat_whatever_the_person_chose_is_handed_back() {
    let project = json!({
        "permissions": {"disableBypassPermissionsMode": "disable"},
        "deniedMcpServers": [{"serverName": "docs"}],
        "disableRemoteControl": true,
        "enableWorkflows": false,
        "maxEffortLevel": "medium",
        "enabledPlugins": {"off@here": false, "on@here": true},
    });
    let mut handed = project.clone();
    handed["enabledPlugins"] = json!({"off@here": false});
    assert_eq!(limited(project, None, Value::Null), (handed, vec![]));
    // A sandbox isn't to let commands run unasked, unless the person said so.
    let project = json!({"sandbox": {
        "enabled": true,
        "filesystem": {"denyRead": ["secrets", "./keys", "~/.ssh", "/etc"]},
        "credentials": {"files": [{"path": "token", "mode": "deny"}]},
    }});
    let mut handed = json!({"sandbox": {
        "enabled": true,
        "autoAllowBashIfSandboxed": false,
        "filesystem": {"denyRead": ["/work/secrets", "/work/keys", "~/.ssh", "/etc"]},
        "credentials": {"files": [{"path": "/work/token", "mode": "deny"}]},
    }});
    assert_eq!(
        limited(project.clone(), Some(Value::Null), Value::Null).0,
        handed
    );
    let own = json!({"sandbox": {"autoAllowBashIfSandboxed": true}});
    handed["sandbox"]
        .as_object_mut()
        .unwrap()
        .remove("autoAllowBashIfSandboxed");
    assert_eq!(limited(project, Some(own), Value::Null).0, handed);
}

#[test]
fn a_claude_mode_is_given_back_as_far_as_the_projects() {
    for (project, had, given) in [
        (Some("default"), "bypassPermissions", "manual"),
        (Some("plan"), "manual", "plan"),
        (Some("acceptEdits"), "manual", "manual"),
        (Some("acceptEdits"), "acceptEdits", "acceptEdits"),
        (None, "bypassPermissions", "bypassPermissions"),
    ] {
        let limits = project.map(|mode| json!({"permissions": {"defaultMode": mode}}));
        let off = ClaudeOff {
            limits: object(limits.unwrap_or_default()),
            ..ClaudeOff::default()
        };
        assert_eq!(off.mode_within(false, had.into()), given, "{project:?}");
        assert_eq!(off.mode_within(true, had.into()), had, "{project:?}");
    }
}

/// A project that is on can have set the mode of a chat that nobody chose one
/// for, or of the agent that started it.
#[test]
fn a_claude_chat_nobody_chose_a_mode_for_goes_no_further_than_the_persons_own() {
    let fixture = Fixture::new();
    let place = fixture.place("project").unwrap();
    let start = |project: &str, launch: &[&str], unasked: Option<&str>| {
        let settings = json!({"permissions": {"defaultMode": project}}).to_string();
        fixture.write("project/.claude/settings.json", &settings);
        let recipe = fixture.recipe("project", launch);
        let mut arguments = recipe.arguments.clone();
        let off = start_claude_off(&mut arguments, &recipe, &place, None, unasked, false).unwrap();
        let mode = fresh::claude_option(&arguments, "--permission-mode").map(str::to_owned);
        (off, mode)
    };
    let nothing: &[&str] = &[];
    let inherited = ["--permission-mode", "acceptEdits"];
    for (launch, starts_in) in [(nothing, None), (&inherited[..], Some("default"))] {
        let (off, mode) = start("acceptEdits", launch, Some("default"));
        assert_eq!(mode.as_deref(), starts_in);
        assert!(off.limits.is_empty(), "{:?}", off.limits);
        for (had, given) in [
            ("acceptEdits", "manual"),
            ("manual", "manual"),
            ("plan", "plan"),
            // More than the project allows, so not the project's.
            ("auto", "auto"),
        ] {
            assert_eq!(off.mode_within(!launch.is_empty(), had.into()), given);
        }
        assert!(says(off.notice.unwrap()).contains(HELD_TO_OWN));
    }
    // An agent's stricter mode stays.
    let plan = ["--permission-mode", "plan"];
    let (_, mode) = start("acceptEdits", &plan, Some("default"));
    assert_eq!(mode.as_deref(), Some("plan"));
    // Nothing changes where somebody chose the mode, with the launch or its
    // settings, or where the project's allows no more.
    let settings = [
        "--settings",
        r#"{"permissions": {"defaultMode": "acceptEdits"}}"#,
    ];
    // Nor where an agent passed on more than the project allows.
    let more = ["--permission-mode", "auto"];
    for (project, launch, unasked) in [
        ("acceptEdits", &more[..], Some("default")),
        ("acceptEdits", &inherited[..], None),
        ("acceptEdits", &settings[..], Some("default")),
        ("acceptEdits", nothing, Some("acceptEdits")),
        ("default", &inherited[..], Some("default")),
        ("plan", &inherited[..], Some("default")),
    ] {
        let (off, mode) = start(project, launch, unasked);
        assert_eq!(off.held, None, "{project} {launch:?}");
        let launch: Vec<_> = launch.iter().map(|&option| option.to_owned()).collect();
        let named = fresh::claude_option(&launch, "--permission-mode");
        assert_eq!(mode.as_deref(), named);
        assert!(!says(off.notice.unwrap()).contains(HELD_TO_OWN));
    }
}

#[test]
fn a_setting_cagents_does_not_know_is_named_in_the_chat() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"forbidAll": true}, "a/b": 1, "model": "opus"}"#,
    );
    let started = claude(&fixture, "project", &[]).unwrap();
    assert_eq!(started.settings(), Value::Null);
    let says = started.says.unwrap();
    assert!(says.contains("“a/b” and “permissions.forbidAll”"), "{says}");
    assert!(!says.contains("model"), "{says}");
}

/// A file that can't be read keeps no chat from starting, and allows nothing.
#[test]
fn a_claude_chat_names_the_settings_file_of_a_project_it_starts_without() {
    let fixture = Fixture::new();
    let [shared, local] =
        ["settings.json", "settings.local.json"].map(|file| format!("project/.claude/{file}"));
    let named = |file: &str| shown(&fixture.path(file));
    let start = || {
        let started = claude(&fixture, "project", &[]).unwrap();
        assert_eq!(started.arguments[..2], ["--setting-sources", "user"]);
        (started.settings(), started.says.unwrap())
    };
    for file in [&shared, &local] {
        for text in [
            "{",
            "[]",
            r#"{"permissions": [], "hooks": {}}"#,
            r#"{"permissions": {"deny": "Bash", "allow": ["Bash(make)"]}}"#,
            r#"{"permissions": {"ask": [1], "deny": ["Bash(rm:*)"]}, "env": {"A": "b"}}"#,
        ] {
            fixture.write(file, text);
            let (settings, says) = start();
            assert_eq!(settings, Value::Null, "{text}");
            assert!(says.contains(&named(file)), "{says}");
            assert!(
                says.contains("and sandbox set there don’t hold in this chat"),
                "{says}"
            );
            assert!(!says.contains("still apply"), "{says}");
        }
        fixture.write(file, "");
    }
    // What the others forbid still holds.
    fixture.write(&shared, "{");
    fixture.write(&local, r#"{"permissions": {"deny": ["Bash(rm:*)"]}}"#);
    let (settings, says) = start();
    assert_eq!(settings, json!({"permissions": {"deny": ["Bash(rm:*)"]}}));
    assert!(says.contains(&named(&shared)), "{says}");
    assert!(!says.contains(&named(&local)), "{says}");
    assert!(says.contains("other settings files still apply"), "{says}");
    // A folder in place of the file can't be read either.
    fs::remove_file(fixture.path(&shared)).unwrap();
    fs::create_dir(fixture.path(&shared)).unwrap();
    assert!(start().1.contains(&named(&shared)));
}

/// What a project forbids can't be handed over, so the chat doesn't start.
#[test]
fn a_claude_chat_does_not_start_without_what_the_project_forbids() {
    let fixture = Fixture::new();
    let many = "Bash(some rather long command that is not to be run)";
    let large = json!({"permissions": {"deny": vec![many; 2500]}}).to_string();
    for file in ["settings.json", "settings.local.json"] {
        let file = format!("project/.claude/{file}");
        let named = shown(&fixture.path(&file));
        for (text, why) in [
            (large.as_str(), "too much"),
            (
                r#"{"permissions": {"deny": ["Bash(curl -H 'Authorization: Bearer abc' example.invalid)"]}}"#,
                "a password or key",
            ),
        ] {
            fixture.write(&file, text);
            let refused = claude(&fixture, "project", &[]).unwrap_err();
            assert!(refused.starts_with("This chat didn’t start."), "{refused}");
            assert!(refused.contains(why), "{refused}");
            assert!(refused.contains(&named), "{refused}");
            assert!(!refused.contains("Bearer"), "{refused}");
        }
        fixture.write(&file, "");
        assert!(claude(&fixture, "project", &[]).is_ok());
    }
}

#[test]
fn servers_the_person_added_for_the_project_are_said_to_be_off() {
    let fixture = Fixture::new();
    let said = || claude(&fixture, "worktree", &[]).unwrap().says;
    assert_eq!(said(), None);
    let project = fixture.path("project").to_string_lossy().into_owned();
    fixture.write(
        "home/.claude.json",
        &json!({"projects": {(project): {"mcpServers": {"mine": {"command": "mine"}}}}})
            .to_string(),
    );
    assert!(said().unwrap().contains("you added for this project only"));
    // Nor is one that can't be read taken for none.
    fixture.write("home/.claude.json", "{");
    let record = shown(&fixture.path("home/.claude.json"));
    let says = said().unwrap();
    assert!(says.contains(&record), "{says}");
    assert!(says.contains("Any MCP servers you added"), "{says}");
}

/// A setting that limits nothing keeps no chat from starting, and a stricter
/// one is handed back.
#[test]
fn a_projects_mode_and_sandbox_count_only_where_they_are_stricter() {
    let fixture = Fixture::new();
    let place = fixture.place("project").unwrap();
    let start = |settings: &str, own_mode: Option<&str>| {
        fixture.write("project/.claude/settings.json", settings);
        claude_in(&fixture, &place, "project", &[], own_mode).unwrap()
    };
    for settings in [
        r#"{"permissions": {"defaultMode": "acceptEdits"}}"#,
        r#"{"permissions": {"defaultMode": "bypassPermissions"}}"#,
        r#"{"sandbox": {"enabled": false}}"#,
    ] {
        let started = start(settings, None);
        assert_eq!(started.settings(), Value::Null, "{settings}");
        assert_eq!(started.arguments, ["--setting-sources", "user"]);
    }
    assert_eq!(
        start(r#"{"permissions": {"defaultMode": "plan"}}"#, None).settings(),
        json!({"permissions": {"defaultMode": "plan"}})
    );
    assert_eq!(
        start(r#"{"sandbox": {"enabled": true}}"#, None).settings(),
        json!({"sandbox": {"enabled": true, "autoAllowBashIfSandboxed": false}})
    );
    // Where their own settings have the sandbox on, it isn't the project's.
    let sandbox = json!({"sandbox": {"enabled": true}});
    let (handed, _) = limited(sandbox.clone(), Some(sandbox), Value::Null);
    assert_eq!(handed.pointer("/sandbox/autoAllowBashIfSandboxed"), None);
    // The person's own mode is named, since the project's kept it from being,
    // unless the project's is stricter.
    let named = |mode: &str, own: &str| {
        let started = start(
            &json!({"permissions": {"defaultMode": mode}}).to_string(),
            Some(own),
        );
        let named = fresh::claude_option(&started.arguments, "--permission-mode");
        (named.map(str::to_owned), started.settings())
    };
    assert_eq!(
        named("bypassPermissions", "manual"),
        (Some("manual".into()), Value::Null)
    );
    assert_eq!(
        named("acceptEdits", "auto"),
        (None, json!({"permissions": {"defaultMode": "acceptEdits"}}))
    );
}

/// The lists of what Auto mode doesn't run without asking.
#[test]
fn what_a_project_forbids_auto_mode_is_handed_back() {
    let project = json!({"autoMode": {
        "allow": ["Deploying"],
        "environment": ["A trusted host"],
        "soft_deny": ["$defaults", "Pushing"],
        "hard_deny": ["Deleting"],
        "other": true,
    }});
    assert_eq!(
        limited(project, Some(Value::Null), Value::Null),
        (
            // Without its own list named, Claude Code would go without it.
            json!({"autoMode": {
                "soft_deny": ["$defaults", "Pushing"],
                "hard_deny": ["Deleting", "$defaults"],
            }}),
            vec!["autoMode.other".into()]
        )
    );
}

/// Whichever of the folders above a chat Claude Code reads, what they forbid
/// holds, and a path in one counts from either.
#[test]
fn what_the_folders_above_a_chat_forbid_holds_too() {
    let fixture = Fixture::new();
    fixture.write("project/a/b/file", "");
    for (folder, rule) in [
        ("project", "Read(/top)"),
        ("project/a", "Read(/middle)"),
        ("project/a/b", "Read(/here)"),
    ] {
        fixture.write(
            &format!("{folder}/.claude/settings.json"),
            &json!({"permissions": {"deny": [rule]}}).to_string(),
        );
    }
    let started = claude(&fixture, "project/a/b", &[]).unwrap();
    let deny: BTreeSet<_> = claude::strings(&started.handed["permissions"]["deny"])
        .map(str::to_owned)
        .collect();
    for path in [
        "project/top",
        "project/a/b/top",
        "project/a/middle",
        "project/a/b/here",
    ] {
        let rule = format!("Read(/{})", fixture.path(path).display());
        assert!(deny.contains(&rule), "{rule} in {deny:?}");
    }
}

/// `[slug]` in a rule is one of four letters, so the rule covers every folder
/// there instead.
#[test]
fn a_folder_named_like_a_pattern_keeps_what_the_project_forbids() {
    let fixture = Fixture::new();
    fixture.write(
        "project/app/[slug]/.claude/settings.json",
        r#"{"permissions": {"deny": ["Read(/secret)"]}, "sandbox": {
            "enabled": true, "filesystem": {"denyRead": ["secret"]}
        }}"#,
    );
    let started = claude(&fixture, "project/app/[slug]", &[]).unwrap();
    let app = fixture.path("project/app").display().to_string();
    assert_eq!(
        started.handed["permissions"]["deny"],
        json!([format!("Read(/{app}/*/secret)")])
    );
    // A sandbox may take the path for a pattern too, and has none like that.
    let says = started.says.unwrap();
    assert!(says.contains("“sandbox.filesystem.denyRead”"), "{says}");
}

/// A no reaches what is nested in the folder it is for, and what that folder
/// forbids holds there.
#[test]
fn a_nested_folder_starts_without_what_a_folder_that_is_off_brings() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"deny": ["Bash(curl:*)"]}}"#,
    );
    fixture.write("project/.codex/rules/default.rules", "");
    crate::tests::repository(&fixture.path("project/nested"));
    fixture.write(
        "project/nested/.claude/settings.json",
        r#"{"hooks": {"SessionStart": []}}"#,
    );
    let place = fixture.off("project/nested", "project/.git").unwrap();
    let started = claude_in(&fixture, &place, "project/nested", &[], None).unwrap();
    assert_eq!(started.arguments[..2], ["--setting-sources", "user"]);
    assert_eq!(
        started.settings(),
        json!({"permissions": {"deny": ["Bash(curl:*)"]}})
    );
    let around = format!("It is off with {},", shown(&fixture.path("project")));
    assert!(started.says.unwrap().starts_with(&around));
    let recipe = fixture.recipe("project/nested", &[]);
    let (trust, notice) = codex_off(
        &recipe,
        &place,
        Asked::Both,
        false,
        None,
        &fixture.path("etc"),
    );
    assert_eq!(held(&trust), STRICTEST[..1]);
    for folder in ["project", "project/nested"] {
        let folder = fixture.path(folder);
        let told = &trust.projects[folder.to_str().unwrap()]["trust_level"];
        assert_eq!(told, "untrusted");
    }
    assert!(says(notice).starts_with(&around));
}

/// A folder project in a checkout is what the person turned off, not all of
/// the checkout.
#[test]
fn a_chat_names_the_folder_in_its_checkout_that_is_off() {
    let fixture = Fixture::new();
    fixture.write("project/part/CLAUDE.md", "Read this");
    let place = fixture.off("project/part", "project/part").unwrap();
    let started = claude_in(&fixture, &place, "project/part", &[], None).unwrap();
    let part = format!("It is off with {},", shown(&fixture.path("project/part")));
    assert!(started.says.unwrap().starts_with(&part));
}

/// What the person has in their home is their own, also where it is off and
/// the chat's account keeps its configuration elsewhere.
#[test]
fn a_home_that_is_off_limits_a_chat_in_it_to_nothing() {
    let fixture = Fixture::new();
    crate::tests::repository(&fixture.path("home/nested"));
    fixture.write(
        "home/.claude/settings.json",
        r#"{"permissions": {"deny": ["Bash(curl:*)"]}}"#,
    );
    fixture.write("home/.codex/rules/default.rules", "");
    fixture.write("home/.muse/config.toml", "");
    let place = fixture.off("home/nested", "home").unwrap();
    let mut recipe = fixture.recipe("home/nested", &[]);
    for name in ["CLAUDE_CONFIG_DIR", "CODEX_HOME"] {
        let account = fixture.path("account").to_string_lossy().into_owned();
        recipe.environment.insert(name.into(), account);
    }
    let mut arguments = Vec::new();
    let off = start_claude_off(&mut arguments, &recipe, &place, None, None, false).unwrap();
    assert!(off.limits.is_empty(), "{:?}", off.limits);
    assert!(off.notice.is_none());
    let (trust, _) = codex_off(
        &recipe,
        &place,
        Asked::Both,
        false,
        None,
        &fixture.path("etc"),
    );
    assert_eq!(held(&trust), []);
    assert!(start_off(Provider::Muse, &recipe, &place, false).is_none());
}

/// A project that is on in a folder that is off starts without the servers of
/// that folder.
#[test]
fn a_project_turned_on_leaves_out_the_servers_of_the_folder_around_it() {
    let fixture = Fixture::new();
    crate::tests::repository(&fixture.path("project/nested"));
    let name = |folder: &str| fixture.path(folder).to_string_lossy().into_owned();
    let mut settings = AppSettings::default();
    settings.project_trust.insert(name("project/.git"), false);
    let nested = name("project/nested/.git");
    settings.project_trust.insert(nested.clone(), true);
    let projects = [ModelProject {
        repository: nested.into(),
        name: "nested".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    }];
    let place = Place::of(&fixture.path("project/nested"), &projects, None)
        .unwrap()
        .with_off_around(&settings);
    assert_eq!(place.allowed(&settings), Some(true));
    let start = |arguments: &[&str]| {
        let recipe = fixture.recipe("project/nested", arguments);
        let mut arguments = recipe.arguments.clone();
        without_servers_around(&mut arguments, &recipe, &place).map(|()| arguments)
    };
    assert_eq!(start(&["--verbose"]).unwrap(), ["--verbose"]);
    fixture.write(
        "project/.mcp.json",
        r#"{"mcpServers": {"around": {"command": "around"}}}"#,
    );
    // Its own are its own.
    fixture.write(
        "project/nested/.mcp.json",
        r#"{"mcpServers": {"own": {"command": "own"}}}"#,
    );
    let launch = [
        "--setting-sources",
        "user,project",
        "--settings",
        r#"{"disabledMcpjsonServers": ["mine"], "model": "opus"}"#,
    ];
    let arguments = start(&launch).unwrap();
    for flag in ["--setting-sources", "--settings"] {
        assert_eq!(arguments.iter().filter(|a| *a == flag).count(), 1);
    }
    let sources = fresh::claude_option(&arguments, "--setting-sources");
    assert_eq!(sources, Some("user,project"));
    // cagents doesn't rely on a switch to leave them out.
    for switch in ["--bare", "--safe-mode"] {
        let arguments = start(&[switch]).unwrap();
        assert_eq!(arguments[..2], [switch, "--settings"]);
        assert!(arguments[2].contains("around"), "{arguments:?}");
    }
    let given = fresh::claude_option(&arguments, "--settings").unwrap();
    let given: Value = serde_json::from_str(given).unwrap();
    assert_eq!(given["model"], "opus");
    let mut off: Vec<_> = given["disabledMcpjsonServers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    off.sort_unstable();
    assert_eq!(off, ["around", "mine"]);
    fixture.write("project/nested/secret.json", SECRET);
    let refused = start(&["--settings", "secret.json"]).unwrap_err();
    assert!(refused.contains("a password or key"), "{refused}");
    assert!(!refused.contains("hunter2"), "{refused}");
    // Codex is told the same of the folder around it, whichever the project's
    // own answer is.
    let recipe = fixture.recipe("project/nested", &[]);
    for (trusted, level) in [(true, "trusted"), (false, "untrusted")] {
        let told = crate::codex_trust(&recipe, &place, trusted).projects;
        let [around, own] = ["project", "project/nested"].map(name);
        assert_eq!(
            told,
            json!({(around): {"trust_level": "untrusted"}, (own): {"trust_level": level}})
        );
    }
    // Which servers those are has to be known.
    fixture.write("project/.mcp.json", "{");
    let refused = start(&[]).unwrap_err();
    let file = shown(&fixture.path("project/.mcp.json"));
    assert!(refused.contains(&file), "{refused}");
}

#[test]
fn an_unread_choice_is_said_to_be_why_the_project_is_off() {
    let fixture = Fixture::new();
    fixture.write("project/CLAUDE.md", "Read this");
    let recipe = fixture.recipe("project", &[]);
    let place = fixture.place("project").unwrap();
    let why = "cagents couldn’t read your settings, so it treats this project as off.";
    let off = start_claude_off(&mut Vec::new(), &recipe, &place, None, None, true).unwrap();
    assert!(says(off.notice.unwrap()).starts_with(why));
    // Nobody turned it off, so turning it on is no remedy.
    let secret = r#"{"permissions": {"deny": ["Bash(curl -H 'Authorization: Bearer abc' example.invalid)"]}}"#;
    fixture.write("project/.claude/settings.json", secret);
    let refused = start_claude_off(&mut Vec::new(), &recipe, &place, None, None, true).unwrap_err();
    assert!(refused.contains("couldn’t read your settings"), "{refused}");
    assert!(!refused.contains("The project is off"), "{refused}");
    let settings = cagents::instance::settings_path().unwrap();
    assert!(refused.contains(&shown(&settings)), "{refused}");
    let (_, notice) = start_codex_off(&recipe, &place, Asked::Both, true, None);
    assert!(says(notice).starts_with(why));
    assert!(says(joined_server(true)).starts_with(why));
    assert!(!says(joined_server(false)).contains(why));
}

fn codex(fixture: &Fixture, directory: &str, arguments: &[&str]) -> (CodexTrust, String) {
    codex_asked(fixture, directory, arguments, Asked::Both)
}

/// The same for a launch that names no more than `asked` for somebody.
fn codex_asked(
    fixture: &Fixture,
    directory: &str,
    arguments: &[&str],
    asked: Asked,
) -> (CodexTrust, String) {
    let (trust, notice) = codex_off(
        &fixture.recipe(directory, arguments),
        &fixture.place(directory).unwrap(),
        asked,
        false,
        None,
        &fixture.path("etc"),
    );
    (trust, says(notice))
}

fn held(trust: &CodexTrust) -> Vec<(&str, &str)> {
    trust
        .limits
        .iter()
        .map(|(name, mode)| (*name, *mode))
        .collect()
}

const STRICTEST: [(&str, &str); 2] = [("approvalPolicy", "untrusted"), ("sandbox", "read-only")];

#[test]
fn a_projects_stricter_modes_hold_in_a_codex_chat_that_names_none() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let project = "project/.codex/config.toml";
    let strict = "sandbox_mode = 'read-only'\napproval_policy = 'untrusted'";
    let loose = "sandbox_mode = 'danger-full-access'\napproval_policy = 'on-request'";
    fixture.write(own, loose);
    fixture.write(project, strict);
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST);
    assert!(!said.contains("couldn’t"), "{said}");
    // The launch's own come before a project's, with it on too.
    let launch = ["--sandbox", "workspace-write"];
    let (trust, _) = codex(&fixture, "project", &launch);
    assert_eq!(held(&trust), STRICTEST[..1]);
    // The project loosens nothing, also in a chat it set the modes of.
    fixture.write(own, strict);
    fixture.write(project, loose);
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST);
    assert!(said.contains(HELD_TO_OWN), "{said}");
    // What the person set themselves is never replaced by what may be looser
    // in another way.
    fixture.write(
        own,
        "approval_policy = 'never'\ndefault_permissions = 'mine'",
    );
    fixture.write(project, strict);
    let (trust, said) = codex(&fixture, "project", &[]);
    assert!(held(&trust).is_empty());
    assert!(
        said.contains("“approval_policy” and “sandbox_mode”"),
        "{said}"
    );
    // Where nobody chose, Codex's own modes for a folder nobody trusted.
    fixture.write(own, "");
    fixture.write(project, "");
    let modes = codex(&fixture, "project", &[]).0.modes;
    assert_eq!(
        modes,
        BTreeMap::from([("approvalPolicy", "on-request"), ("sandbox", "read-only")])
    );
}

#[test]
fn a_codex_chat_that_cannot_tell_what_is_forbidden_reads_and_asks() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let project = "project/.codex/config.toml";
    fixture.write(project, "sandbox_mode = ");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST);
    assert!(said.contains(&shown(&fixture.path(project))), "{said}");
    assert!(said.contains("can only read files"), "{said}");
    // The person's own configuration, which may be stricter still.
    fixture.write(project, "");
    fixture.write(own, "sandbox_mode = ");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST);
    assert!(said.contains(&shown(&fixture.path(own))), "{said}");
    // Rules forbid commands, so the chat asks before them.
    fixture.write(own, "sandbox_mode = 'danger-full-access'");
    fixture.write("project/.codex/rules/default.rules", "");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST[..1]);
    assert!(said.contains("command rules are off too, so"), "{said}");
    // Permissions of the project's own can't be passed on.
    fixture.write(project, "default_permissions = 'theirs'");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST);
    assert!(said.contains("“default_permissions”"), "{said}");
}

const NEVER: [&str; 4] = [
    "--ask-for-approval",
    "never",
    "--sandbox",
    "workspace-write",
];

/// A chat somebody set not to ask doesn't ask. What the project forbids isn't
/// said to hold there, and nothing it brings comes back.
#[test]
fn a_mode_somebody_asked_a_codex_chat_for_stands_where_the_projects_limits_cannot_be_told() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let project = "project/.codex/config.toml";
    let rules = "project/.codex/rules/default.rules";
    let nothing = codex(&fixture, "project", &[]).0;
    let stands = |launch: &[&str], limits: &[(&str, &str)]| {
        let (trust, said) = codex(&fixture, "project", launch);
        assert_eq!(held(&trust), limits);
        assert!(trust.resumed.is_empty(), "{:?}", trust.resumed);
        assert_eq!(trust.configuration(), nothing.configuration());
        said
    };
    let bypass = ["--yolo"];
    fixture.write(rules, "");
    for launch in [&NEVER[..], &bypass] {
        let said = stands(launch, &[]);
        assert!(said.contains("what they forbid doesn’t hold"), "{said}");
    }
    fs::remove_dir_all(fixture.path("project/.codex/rules")).unwrap();
    // The project's configuration, and the person's own.
    for file in [project, own] {
        fixture.write(file, "sandbox_mode = ");
        // A thread that has since got a looser mode is held to the one asked
        // for: the project can have set the other.
        for (launch, limits) in [
            (&NEVER[..], &[("sandbox", "workspace-write")][..]),
            (&bypass[..], &[][..]),
            (
                &["-a", "on-request", "-s", "danger-full-access"][..],
                &[("approvalPolicy", "on-request")][..],
            ),
        ] {
            let said = stands(launch, limits);
            assert!(said.contains(&shown(&fixture.path(file))), "{said}");
            assert!(said.contains("doesn’t hold in this chat"), "{said}");
        }
        // What the launch leaves open is held to the strictest.
        for (launch, limits, resumed, says) in [
            (
                &NEVER[..2],
                &STRICTEST[1..],
                STRICTEST[1],
                "can only read files. What else",
            ),
            (
                &NEVER[2..],
                &[STRICTEST[0], ("sandbox", "workspace-write")][..],
                STRICTEST[0],
                "asks before most commands. What else",
            ),
        ] {
            let (trust, said) = codex(&fixture, "project", launch);
            assert_eq!(held(&trust), limits);
            assert_eq!(trust.resumed, BTreeMap::from([resumed]));
            assert!(said.contains(says), "{said}");
        }
        // One that names the strictest stays so when it is resumed.
        let strictest = ["-a", "untrusted", "-s", "read-only"];
        let (trust, said) = codex(&fixture, "project", &strictest);
        assert_eq!(held(&trust), STRICTEST);
        assert_eq!(trust.resumed, trust.limits);
        assert!(said.contains("can only read files, and asks"), "{said}");
        fixture.write(file, "");
    }
}

/// An agent started without a mode is launched with that of the agent that
/// started it, which the project can have set.
#[test]
fn a_mode_nobody_asked_for_is_held_to_the_projects_limits() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.codex/config.toml",
        "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'",
    );
    fixture.write("project/.codex/rules/default.rules", "");
    let held_to = |launch: &[&str], asked| {
        let (trust, _) = codex_asked(&fixture, "project", launch, asked);
        assert_eq!(trust.resumed, trust.limits);
        trust.limits.into_iter().collect::<Vec<_>>()
    };
    // A chat started while the project was on, which set its mode.
    assert_eq!(held_to(&[], Asked::Both), STRICTEST);
    assert_eq!(held_to(&["--yolo"], Asked::with(None)), STRICTEST);
    let asked = Asked::with(Some("never/danger-full-access"));
    assert_eq!(held_to(&["--yolo"], asked), []);
    assert_eq!(held_to(&NEVER, Asked::with(Some("never"))), STRICTEST[1..]);
    // Only the approval policy was asked for.
    fixture.write("project/.codex/config.toml", "sandbox_mode = ");
    let (trust, _) = codex_asked(&fixture, "project", &NEVER, Asked::with(Some("never")));
    assert_eq!(held(&trust), STRICTEST[1..]);
}

/// The project's own file can have set the mode of a chat nobody chose one for,
/// also where it forbids nothing.
#[test]
fn a_codex_chat_nobody_chose_a_mode_for_goes_no_further_than_the_persons_own() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let project = "project/.codex/config.toml";
    let yolo = "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'";
    let nothing: &[&str] = &[];
    let defaults = [("approvalPolicy", "on-request"), ("sandbox", "read-only")];
    let written = [
        ("approvalPolicy", "on-request"),
        ("sandbox", "workspace-write"),
    ];
    let write = "approval_policy = 'on-request'\nsandbox_mode = 'workspace-write'";
    for (persons, projects, limits) in [
        ("", yolo, &defaults[..]),
        (write, yolo, &written[..]),
        ("approval_policy = 'untrusted'", yolo, &STRICTEST[..]),
        (write, "sandbox_mode = 'danger-full-access'", &written[1..]),
        // One that allows no more changes nothing.
        ("", "approval_policy = 'on-request'", &[][..]),
        (yolo, yolo, &[][..]),
        (write, write, &[][..]),
        ("", "model = 'some'", &[][..]),
    ] {
        fixture.write(own, persons);
        fixture.write(project, projects);
        for (launch, asked) in [(nothing, Asked::Both), (&["--yolo"][..], Asked::with(None))] {
            let (trust, said) = codex_asked(&fixture, "project", launch, asked);
            assert_eq!(held(&trust), limits, "{persons} {projects}");
            assert_eq!(said.contains(HELD_TO_OWN), !limits.is_empty(), "{said}");
            // Only the strictest needs no look at what the thread has.
            assert!(
                trust
                    .resumed
                    .iter()
                    .all(|one| STRICTEST.contains(&(*one.0, *one.1)))
            );
        }
        // One that somebody named stays.
        let (trust, said) = codex(&fixture, "project", &["--yolo"]);
        assert_eq!(held(&trust), []);
        assert!(!said.contains(HELD_TO_OWN), "{said}");
    }
    // An agent passed on more than the project allows, so not the project's.
    fixture.write(own, "");
    fixture.write(project, "sandbox_mode = 'workspace-write'");
    let inherits = |launch: &[&str]| codex_asked(&fixture, "project", launch, Asked::Neither);
    let (trust, said) = inherits(&["--yolo"]);
    assert_eq!(held(&trust), []);
    assert!(!said.contains(HELD_TO_OWN), "{said}");
    for launch in [nothing, &["-s", "workspace-write"]] {
        assert_eq!(held(&inherits(launch).0), defaults[1..]);
    }
    // Naming one of them says nothing of the other.
    fixture.write(project, yolo);
    let (trust, _) = codex(&fixture, "project", &["-a", "never"]);
    assert_eq!(held(&trust), defaults[1..]);
    // What a profile chooses can't be told.
    fixture.write(own, "profile = 'mine'");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), []);
    assert!(said.contains(OWN_UNTOLD), "{said}");
    // The administrator's comes before the project's.
    fixture.write("etc/managed_config.toml", yolo);
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), []);
    assert!(!said.contains(OWN_UNTOLD), "{said}");
    fs::remove_file(fixture.path("etc/managed_config.toml")).unwrap();
    // One that cagents can't compare with the person's is named.
    fixture.write(own, "approval_policy = 'untrusted'");
    fixture.write(project, "approval_policy = { granular = {} }");
    let (_, said) = codex(&fixture, "project", &[]);
    assert!(said.contains("“approval_policy”"), "{said}");
}

/// A mode somebody picked for a conversation stands in place of what its launch
/// names and of what the project's files say, or may say.
#[test]
fn a_mode_picked_for_a_codex_chat_stands() {
    let fixture = Fixture::new();
    let project = "project/.codex/config.toml";
    let written = [
        ("approvalPolicy", "on-request"),
        ("sandbox", "workspace-write"),
    ];
    let nothing: &[&str] = &[];
    let stricter: &[&str] = &["-a", "untrusted", "-s", "read-only"];
    for (projects, forbids) in [
        (
            "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'",
            false,
        ),
        (
            "approval_policy = 'untrusted'\nsandbox_mode = 'read-only'",
            false,
        ),
        ("sandbox_mode = ", true),
    ] {
        fixture.write(project, projects);
        for launch in [nothing, stricter] {
            let start = |picked| {
                let (trust, notice) = codex_off(
                    &fixture.recipe("project", launch),
                    &fixture.place("project").unwrap(),
                    Asked::Neither,
                    false,
                    Some(picked),
                    &fixture.path("etc"),
                );
                (trust, says(notice))
            };
            // Nothing holds one that may do anything.
            let none: &[(&str, &str)] = &[];
            for (mode, limits) in [("workspaceWrite", &written[..]), ("yolo", none)] {
                let (trust, said) = start(mode);
                assert_eq!(held(&trust), limits, "{projects} {launch:?}");
                assert_eq!(trust.resumed, BTreeMap::new());
                assert!(!said.contains(HELD_TO_OWN), "{said}");
                let left = said.contains("what the project forbids there doesn’t hold");
                assert_eq!(left, forbids, "{said}");
            }
        }
    }
    // None is sent with a resume, not even the strictest sandbox. Codex would then
    // give up the policy it saved.
    fixture.write(project, "");
    let (trust, _) = codex_off(
        &fixture.recipe("project", nothing),
        &fixture.place("project").unwrap(),
        Asked::Both,
        false,
        Some("readOnly"),
        &fixture.path("etc"),
    );
    let reads = [("approvalPolicy", "on-request"), ("sandbox", "read-only")];
    assert_eq!(held(&trust), reads);
    assert_eq!(trust.resumed, BTreeMap::new());
}

/// The record that goes with a chat's server holds it to the same as a look at the
/// project's files did, also in a mode that somebody picked for it afterwards.
#[test]
fn a_codex_chat_is_held_to_the_same_by_its_servers_record() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let project = "project/.codex/config.toml";
    let yolo = "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'";
    let strict = "approval_policy = 'untrusted'\nsandbox_mode = 'read-only'";
    let unread = "sandbox_mode = ";
    let holds = |trust: &CodexTrust| {
        let saved = trust.saved.clone().unwrap();
        let limit = |setting: &str| trust.limits.get(setting).copied();
        // Nothing is sent with a resume that doesn't hold.
        for (setting, mode) in &trust.resumed {
            assert_eq!(limit(setting), Some(*mode));
        }
        // Full access limits nothing, named or not.
        let sandbox = limit("sandbox")
            .or(saved.mode)
            .filter(|mode| *mode != "danger-full-access");
        let approval = limit("approvalPolicy");
        (sandbox, approval, saved.workspace, trust.configuration())
    };
    for (persons, projects) in [
        ("", ""),
        ("", yolo),
        ("", strict),
        ("", unread),
        (yolo, ""),
        (yolo, strict),
        (strict, yolo),
        (unread, yolo),
        (
            "[sandbox_workspace_write]\nnetwork_access = true",
            "web_search = 'disabled'",
        ),
        (
            yolo,
            "[sandbox_workspace_write]\nnetwork_access = false\nexclude_slash_tmp = true\nexclude_tmpdir_env_var = true",
        ),
    ] {
        fixture.write(own, persons);
        fixture.write(project, projects);
        for (launch, asked) in [
            (&[][..], Asked::Both),
            (&NEVER[..], Asked::Both),
            (&["-a", "untrusted", "-s", "read-only"][..], Asked::Both),
            (&["--yolo"][..], Asked::Neither),
        ] {
            let started = |picked| {
                let recipe = fixture.recipe("project", launch);
                let place = fixture.place("project").unwrap();
                let system = fixture.path("etc");
                codex_off(&recipe, &place, asked, false, picked, &system).0
            };
            let record = KeptLimits::of(&started(None));
            let modes = ["readOnly", "workspaceWrite", "yolo"].map(Some);
            for picked in modes.into_iter().chain([None]) {
                let started = started(picked);
                let what = format!("{persons} {projects} {launch:?} {picked:?}");
                assert_eq!(KeptLimits::of(&started), record, "{what}");
                let kept = record.restored(picked);
                assert_eq!(holds(&kept), holds(&started), "{what}");
            }
        }
    }
}

/// What a chat has beyond the person's own modes, and beyond what somebody named
/// for it, may come from the project, whatever its files say by now.
#[test]
fn a_codex_chat_is_known_to_have_what_the_person_or_its_launch_chose() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let written = [
        ("approvalPolicy", "on-request"),
        ("sandbox", "workspace-write"),
    ];
    let yolo = "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'";
    let nothing: &[&str] = &[];
    let known = |persons: &str, launch: &[&str], asked| {
        fixture.write(own, persons);
        let (trust, _) = codex_asked(&fixture, "project", launch, asked);
        trust.saved.unwrap().known
    };
    for (persons, launch, asked, expected) in [
        ("", nothing, Asked::Both, &written[..]),
        (
            "sandbox_mode = 'read-only'",
            &[],
            Asked::Both,
            &[("approvalPolicy", "on-request"), ("sandbox", "read-only")],
        ),
        (yolo, &[], Asked::Both, &[]),
        ("", &["--yolo"], Asked::Both, &[]),
        // Another agent passed that on.
        ("", &["--yolo"], Asked::Neither, &written),
        // It can't be told.
        ("profile = 'mine'", &[], Asked::Both, &[]),
    ] {
        let expected: BTreeMap<_, _> = expected.iter().copied().collect();
        assert_eq!(
            known(persons, launch, asked),
            expected,
            "{persons} {launch:?}"
        );
    }
    // The administrator's comes before a project's.
    fixture.write("etc/managed_config.toml", "sandbox_mode = 'read-only'");
    let approval = BTreeMap::from([written[0]]);
    assert_eq!(known("", nothing, Asked::Both), approval);
}

/// Codex restores the sandbox a thread was saved with, which the project's file
/// can have widened, and falls back on the person's own.
#[test]
fn a_resumed_codex_chat_keeps_nothing_a_project_that_is_off_allowed_its_sandbox() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    let online = "[sandbox_workspace_write]\nnetwork_access = true";
    let offline = "[sandbox_workspace_write]\nnetwork_access = false";
    let excludes =
        "[sandbox_workspace_write]\nexclude_tmpdir_env_var = true\nexclude_slash_tmp = false";
    let saved = |persons: &str, projects: &str, launch: &[&str]| {
        fixture.write(own, persons);
        fixture.write("project/.codex/config.toml", projects);
        codex(&fixture, "project", launch).0.saved.unwrap()
    };
    let network = ("networkAccess", false);
    let tmpdir = ("excludeTmpdirEnvVar", true);
    let profile = "default_permissions = 'mine'";
    let nothing: &[&str] = &[];
    let named = |option| ["-c", option];
    for (persons, projects, launch, workspace) in [
        ("", online, nothing, &[network][..]),
        // The file can have lost it since.
        ("", "", nothing, &[network]),
        (online, online, nothing, &[]),
        (online, offline, nothing, &[network]),
        ("", excludes, nothing, &[tmpdir, network]),
        (excludes, "", nothing, &[tmpdir, network]),
        // Codex takes no such table from what this names.
        ("profile = 'mine'", online, nothing, &[network]),
        ("profile = 'mine'", "", nothing, &[network]),
        // A thread with a sandbox of its own doesn't go by the profile.
        (profile, online, nothing, &[network]),
        (profile, "", nothing, &[network]),
        ("[permissions.mine]", "", nothing, &[network]),
        // Whoever launched it named the network, or something else.
        (
            "",
            "",
            &named("sandbox_workspace_write.network_access=true"),
            &[],
        ),
        (
            "",
            "",
            &named("sandbox_workspace_write={network_access=true}"),
            &[],
        ),
        (
            online,
            "",
            &named("sandbox_workspace_write.network_access=false"),
            &[network],
        ),
        (
            "",
            online,
            &named("sandbox_workspace_write.exclude_slash_tmp=true"),
            &[network],
        ),
    ] {
        let saved = saved(persons, projects, launch);
        let expected: BTreeMap<_, _> = workspace.iter().copied().collect();
        assert_eq!(saved.workspace, expected, "{persons} {projects} {launch:?}");
        assert_eq!(saved.mode, None);
    }

    // What the person's own configuration names isn't the project's.
    let mine = "default_permissions = 'mine'\n[sandbox_workspace_write]\nwritable_roots = ['~/notes', '/shared']";
    let theirs =
        "default_permissions = 'theirs'\n[sandbox_workspace_write]\nwritable_roots = ['/']";
    let saved_with = saved(mine, theirs, &["--add-dir", "/added", "--add-dir=/inline"]);
    assert_eq!(saved_with.profiles, BTreeSet::from(["mine".to_owned()]));
    let folders = [
        fixture.path("home").join("notes"),
        PathBuf::from("/shared"),
        PathBuf::from("/added"),
        PathBuf::from("/inline"),
    ];
    assert_eq!(saved_with.folders, BTreeSet::from(folders));

    // The sandbox a launch names is the most it may have, where the person's
    // own is looser.
    let anything = "sandbox_mode = 'danger-full-access'";
    let write: &[&str] = &["--sandbox", "workspace-write"];
    for (persons, projects, launch, mode) in [
        (anything, "", write, Some("workspace-write")),
        ("profile = 'mine'", "", write, Some("workspace-write")),
        ("", "", &["--sandbox", "read-only"][..], Some("read-only")),
        ("", "", write, None),
        ("sandbox_mode = 'read-only'", "", write, None),
        (anything, "", &[][..], None),
        (anything, "", &["--yolo"][..], None),
    ] {
        assert_eq!(saved(persons, projects, launch).mode, mode, "{persons}");
    }
}

/// A thread whose own configuration never asks would run without a word what a
/// rule of the project's stops, so it asks too, new or resumed.
#[test]
fn a_codex_chat_that_never_asks_asks_where_the_projects_rules_are_off() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    fixture.write("project/.codex/rules/default.rules", "");
    fixture.write(
        own,
        "approval_policy = 'never'\nsandbox_mode = 'workspace-write'",
    );
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST[..1]);
    assert_eq!(trust.resumed, trust.limits);
    assert!(said.contains("Codex asks before most commands"), "{said}");
    // What can't be put in place isn't said to be.
    fixture.write(own, "profile = 'mine'");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert!(held(&trust).is_empty());
    assert!(said.contains("what they forbid doesn’t hold"), "{said}");
    // A mode the project names is compared with the one a resumed thread has,
    // unless there is none stricter.
    fs::remove_dir_all(fixture.path("project/.codex/rules")).unwrap();
    let strict = "sandbox_mode = 'read-only'\napproval_policy = 'untrusted'";
    fixture.write("project/.codex/config.toml", strict);
    fixture.write(own, "sandbox_mode = 'danger-full-access'");
    let (trust, _) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), STRICTEST);
    assert_eq!(trust.resumed, BTreeMap::from([("sandbox", "read-only")]));
    // Codex takes "on-failure" for no thread any more.
    fixture.write(
        "project/.codex/config.toml",
        "approval_policy = 'on-failure'",
    );
    let yolo = "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'";
    fixture.write(own, yolo);
    let (trust, _) = codex(&fixture, "project", &[]);
    assert_eq!(held(&trust), [("approvalPolicy", "on-request")]);
}

#[test]
fn what_else_a_codex_project_limits_is_handed_over_or_named() {
    let fixture = Fixture::new();
    let own = "home/.codex/config.toml";
    fixture.write(
        own,
        "[sandbox_workspace_write]\nnetwork_access = true\n[mcp_servers.mine]\ncommand = 'mine'\n[mcp_servers.other]\ncommand = 'other'\n[shell_environment_policy]\nexclude = ['MINE']",
    );
    fixture.write(
        "project/.codex/config.toml",
        "web_search = 'disabled'
allow_login_shell = false
model = 'some'
forbid_all = true
[sandbox_workspace_write]
network_access = false
writable_roots = ['/']
[shell_environment_policy]
inherit = 'none'
exclude = ['THEIRS']
set = { A = 'b' }
[mcp_servers.mine]
enabled = false
[mcp_servers.other]
enabled_tools = ['read']
[mcp_servers.theirs]
command = 'theirs'
[features]
hooks = true
",
    );
    let (trust, said) = codex(&fixture, "project", &[]);
    assert_eq!(
        Value::Object(trust.settings.clone()),
        json!({
            "web_search": "disabled",
            "allow_login_shell": false,
            "sandbox_workspace_write": {"network_access": false},
            "shell_environment_policy": {"inherit": "none", "exclude": ["MINE", "THEIRS"]},
            "mcp_servers": {"mine": {"enabled": false}},
        })
    );
    assert!(
        said.contains("“forbid_all” and “mcp_servers.other”"),
        "{said}"
    );
    let configuration = trust.configuration();
    assert_eq!(configuration["projects"], trust.projects);
    assert_eq!(configuration["web_search"], "disabled");
    // A profile of the person's may be stricter.
    fixture.write(own, "profile = 'mine'");
    let (trust, said) = codex(&fixture, "project", &[]);
    assert!(trust.settings.is_empty(), "{:?}", trust.settings);
    assert!(
        said.contains("“web_search”") || said.contains("more"),
        "{said}"
    );
}

/// A yes the person gave Codex is under one of these names.
#[test]
fn codex_is_told_no_by_every_name_of_the_project() {
    let fixture = Fixture::new();
    fixture.write("project/a \"b\".c/file", "");
    std::os::unix::fs::symlink(fixture.path("project"), fixture.path("link")).unwrap();
    let recipe = fixture.recipe("link/a \"b\".c", &[]);
    let place = fixture.place("project/a \"b\".c").unwrap();
    let (trust, _) = codex_off(
        &recipe,
        &place,
        Asked::Both,
        false,
        None,
        &fixture.path("etc"),
    );
    let names = ["link", "link/a \"b\".c", "project", "project/a \"b\".c"]
        .map(|name| fixture.path(name).to_string_lossy().into_owned());
    let told: Vec<_> = trust.projects.as_object().unwrap().keys().collect();
    assert_eq!(told, names.iter().collect::<Vec<_>>());
    // The process is told the same in its options.
    let [flag, option] = trust.options();
    assert_eq!(flag, "-c");
    let table: toml::Table = toml::from_str(&option).unwrap();
    assert_eq!(
        serde_json::to_value(&table["projects"]).unwrap(),
        trust.projects
    );
}

/// Mistral Vibe goes by the closest folder it was told of, and by none it
/// wasn't.
#[test]
fn mistral_vibe_says_what_a_project_it_trusts_still_brings() {
    let fixture = Fixture::new();
    let said_in = |folder| {
        let recipe = fixture.recipe(folder, &[]);
        let place = fixture.place(folder).unwrap();
        start_off(Provider::Vibe, &recipe, &place, false).map(says)
    };
    let said = || said_in("project");
    assert_eq!(said(), None);
    fixture.write("project/.vibe/hooks.toml", "");
    fixture.write("project/.vibe/tools/one.py", "");
    fixture.write("project/AGENTS.md", "");
    let brought = "hooks, tools and instructions";
    let says = said().unwrap();
    assert!(says.contains("started without"), "{says}");
    assert!(says.contains(brought), "{says}");
    let folder = |name: &str| fixture.path(name).to_string_lossy().into_owned();
    let record = "home/.vibe/trusted_folders.toml";
    let (around, project) = (
        folder("").trim_end_matches('/').to_owned(),
        folder("project"),
    );
    fixture.write(record, &format!("trusted = [{around:?}]"));
    let says = said().unwrap();
    assert!(says.starts_with("You trusted"), "{says}");
    assert!(says.contains(brought), "{says}");
    fixture.write(
        record,
        &format!("trusted = [{around:?}]\nuntrusted = [{project:?}]"),
    );
    assert!(said().unwrap().contains("started without"));
    fixture.write(record, "[");
    assert!(said().unwrap().starts_with("If you trusted"));
    // From a folder in the project it reads only the instructions and
    // settings around that.
    fixture.write("project/inner/file", "");
    let inner = said_in("project/inner").unwrap();
    assert!(inner.contains("instructions"), "{inner}");
    assert!(!inner.contains("hooks"), "{inner}");
}

#[test]
fn a_provider_that_cannot_leave_a_project_out_says_what_still_runs() {
    let fixture = Fixture::new();
    let said = |provider| {
        let recipe = fixture.recipe("project", &[]);
        let place = fixture.place("project").unwrap();
        start_off(provider, &recipe, &place, false).map(says)
    };
    for provider in [Provider::Antigravity, Provider::Omp] {
        assert!(said(provider).unwrap().contains("still run"));
    }
    assert_eq!(said(Provider::Muse), None);
    fixture.write("project/.muse/hooks.json", "{}");
    fixture.write("project/.muse/config.toml", "");
    let says = said(Provider::Muse).unwrap();
    assert!(says.contains("started without"), "{says}");
    assert!(says.contains("Its settings are off too"), "{says}");
    fixture.write("project/.muse/rules/one.md", "");
    std::os::unix::fs::symlink("skills", fixture.path("project/.muse/skills")).unwrap();
    let says = said(Provider::Muse).unwrap();
    assert!(
        says.contains("Its settings and rules are off too"),
        "{says}"
    );
    let unread = shown(&fixture.path("project/.muse/skills"));
    assert!(says.contains(&unread), "{says}");
    let project = fixture.path("project").to_string_lossy().into_owned();
    let record = "home/.config/muse/trust.json";
    fixture.write(
        record,
        &json!({"projects": {(project): {"decision": "trusted"}}}).to_string(),
    );
    assert!(said(Provider::Muse).unwrap().starts_with("You trusted"));
    fixture.write(record, "{");
    assert!(said(Provider::Muse).unwrap().starts_with("If you trusted"));
}
