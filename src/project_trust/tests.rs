use super::*;
use std::collections::BTreeMap;

struct Fixture {
    root: tempfile::TempDir,
    projects: Vec<ModelProject>,
}

impl Fixture {
    /// A Git project with a linked worktree, and a home for each provider.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(root.path()).unwrap();
        let project = path.join("project");
        let worktree = path.join("worktree");
        let private = project.join(".git/worktrees/worktree");
        for directory in [&private, &worktree, &path.join("home")] {
            fs::create_dir_all(directory).unwrap();
        }
        for (name, text) in [
            ("HEAD", "ref: refs/heads/main\n"),
            ("config", "[core]\n\trepositoryformatversion = 0\n"),
        ] {
            fs::write(project.join(".git").join(name), text).unwrap();
        }
        for name in ["objects", "refs"] {
            fs::create_dir_all(project.join(".git").join(name)).unwrap();
        }
        fs::write(private.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
        fs::write(private.join("commondir"), "../..\n").unwrap();
        fs::write(
            private.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        let projects = vec![ModelProject {
            repository: project.join(".git"),
            name: "project".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        }];
        Self { root, projects }
    }

    fn path(&self, name: &str) -> PathBuf {
        fs::canonicalize(self.root.path()).unwrap().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn recipe(&self, directory: &str, arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            program: "provider".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: self.path(directory),
            environment: BTreeMap::from([(
                "HOME".to_owned(),
                self.path("home").to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        }
    }

    fn place(&self, directory: &str) -> Option<Place> {
        Place::of(
            &self.path(directory),
            &self.projects,
            Some(&self.path("home")),
        )
    }

    /// What Claude Code is handed for a chat in `directory`.
    fn handed(&self, directory: &str, arguments: &[&str]) -> Vec<String> {
        let recipe = self.recipe(directory, arguments);
        let mut handed = recipe.arguments.clone();
        trust_claude(&mut handed, &recipe, &self.place(directory).unwrap());
        handed
    }

    fn decides(&self, provider: Provider, directory: &str, settings: &AppSettings) -> Decision {
        decide(
            provider,
            &self.recipe(directory, &[]),
            &self.place(directory).unwrap(),
            settings,
        )
    }
}

fn asking() -> AppSettings {
    AppSettings {
        trust_projects_in_chats: false,
        ..AppSettings::default()
    }
}

#[test]
fn a_project_and_its_worktrees_are_one_place_and_nothing_else_is() {
    let mut fixture = Fixture::new();
    fixture.write("project/src/lib.rs", "");
    fixture.write("elsewhere/file", "");
    let project = fixture.path("project/.git");
    for directory in ["project", "project/src", "worktree"] {
        assert_eq!(
            fixture.place(directory).unwrap().project,
            project,
            "{directory}"
        );
    }
    assert_eq!(fixture.place("elsewhere"), None);

    // A repository inside the project is one of its own.
    fixture.write("project/vendor/.git/HEAD", "ref: refs/heads/main\n");
    fixture.write("project/vendor/.git/config", "");
    fs::create_dir_all(fixture.path("project/vendor/.git/objects")).unwrap();
    fs::create_dir_all(fixture.path("project/vendor/.git/refs")).unwrap();
    assert_eq!(fixture.place("project/vendor"), None);

    // One that borrows the project's `.git` isn't the project.
    fs::create_dir_all(fixture.path("borrower")).unwrap();
    std::os::unix::fs::symlink(&project, fixture.path("borrower/.git")).unwrap();
    assert_eq!(fixture.place("borrower"), None);

    // Nor is one that names a worktree of the project's as its own.
    let administrative = project.join("worktrees/worktree");
    fixture.write(
        "claims/.git",
        &format!("gitdir: {}\n", administrative.display()),
    );
    assert_eq!(fixture.place("claims"), None);
    fixture.write("shares/.git/HEAD", "ref: refs/heads/main\n");
    fixture.write("shares/.git/commondir", &format!("{}\n", project.display()));
    assert_eq!(fixture.place("shares"), None);

    // The home folder never counts, even added as a project.
    fixture.projects = vec![ModelProject {
        repository: fixture.path("home"),
        name: "home".into(),
        kind: ProjectKind::Folder,
        ordinal: 0,
    }];
    assert_eq!(fixture.place("home"), None);
}

#[test]
fn trusting_is_automatic_until_turned_off_and_an_answer_outlasts_both() {
    let fixture = Fixture::new();
    let key = fixture.path("project/.git").to_string_lossy().into_owned();
    let decides = |settings: &AppSettings| fixture.decides(Provider::Codex, "worktree", settings);
    assert_eq!(decides(&AppSettings::default()), Decision::Trust);
    assert_eq!(decides(&asking()), Decision::Ask);
    for (answer, decision) in [(true, Decision::Trust), (false, Decision::Refuse)] {
        for mut settings in [AppSettings::default(), asking()] {
            settings.project_trust.insert(key.clone(), answer);
            assert_eq!(decides(&settings), decision);
        }
    }
}

#[test]
fn an_answer_in_the_providers_own_record_stands() {
    let fixture = Fixture::new();
    let project = fixture.path("project").to_string_lossy().into_owned();
    let worktree = fixture.path("worktree").to_string_lossy().into_owned();
    let trusts = AppSettings::default();
    let all = [Provider::Claude, Provider::Codex, Provider::Muse];
    for provider in all {
        assert_eq!(
            fixture.decides(provider, "worktree", &trusts),
            Decision::Trust
        );
    }

    fixture.write(
        "home/.claude.json",
        &json!({"projects": {(project.clone()): {"hasTrustDialogAccepted": true}}}).to_string(),
    );
    fixture.write(
        "home/.codex/config.toml",
        &format!("[projects.{project:?}]\ntrust_level = \"untrusted\"\n"),
    );
    fixture.write(
        "home/.config/muse/trust.json",
        &json!({"projects": {(worktree): {"decision": "trusted"}}}).to_string(),
    );
    for provider in all {
        assert_eq!(
            fixture.decides(provider, "worktree", &trusts),
            Decision::ProvidersOwn,
            "{provider:?}"
        );
    }

    // Claude Code writes `false` before anyone was asked.
    fixture.write(
        "home/.claude.json",
        &json!({"projects": {(project): {"hasTrustDialogAccepted": false}}}).to_string(),
    );
    assert_eq!(
        fixture.decides(Provider::Claude, "worktree", &trusts),
        Decision::Trust
    );
    // An answer may be in a configuration that can't be read.
    fixture.write("home/.codex/config.toml", "projects = [");
    assert_eq!(
        fixture.decides(Provider::Codex, "worktree", &trusts),
        Decision::ProvidersOwn
    );
}

/// Codex also takes an answer by the spelling a chat was started with, and
/// from the computer's own configuration.
#[test]
fn an_answer_is_found_wherever_codex_would_find_it() {
    let fixture = Fixture::new();
    let system = fixture.path("etc");
    let place = fixture.place("project").unwrap();
    std::os::unix::fs::symlink(fixture.path("project"), fixture.path("link")).unwrap();
    let recorded =
        |directory: &str| codex::recorded(&fixture.recipe(directory, &[]), &place, &system);
    let answer = |directory: &str| {
        format!(
            "[projects.{:?}]\ntrust_level = \"untrusted\"\n",
            fixture.path(directory)
        )
    };
    assert!(!recorded("link"));
    fixture.write("home/.codex/config.toml", &answer("link"));
    assert!(recorded("link"));
    assert!(!recorded("project"));
    fixture.write("home/.codex/config.toml", &answer("elsewhere"));
    assert!(!recorded("link"));
    for file in ["config.toml", "managed_config.toml"] {
        fixture.write(&format!("etc/{file}"), &answer("project"));
        assert!(recorded("project"), "{file}");
        fixture.write(&format!("etc/{file}"), "");
    }
}

/// Codex decides for each directory it reads configuration from, so a chat in
/// a subdirectory needs the ones above it decided too.
#[test]
fn codex_is_told_about_every_directory_it_reads() {
    let fixture = Fixture::new();
    fixture.write("worktree/crates/one/main.rs", "");
    let told = |directory: &str| {
        codex_trust(
            &fixture.recipe(directory, &[]),
            &fixture.place(directory).unwrap(),
            true,
        )
        .projects
    };
    let expected = |directories: &[&str]| {
        Value::Object(
            directories
                .iter()
                .map(|name| {
                    let key = fixture.path(name).to_string_lossy().into_owned();
                    (key, json!({"trust_level": "trusted"}))
                })
                .collect(),
        )
    };
    assert_eq!(told("project"), expected(&["project"]));
    assert_eq!(
        told("worktree/crates/one"),
        expected(&[
            "project",
            "worktree",
            "worktree/crates",
            "worktree/crates/one"
        ])
    );
}

/// The person may have turned a server off in a file that can't be read.
#[test]
fn claude_is_handed_no_server_where_the_persons_own_files_cannot_be_read() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.mcp.json",
        r#"{"mcpServers": {"docs": {"type": "http", "url": "https://example.invalid", "headersHelper": "true"}}}"#,
    );
    assert_eq!(fixture.handed("project", &[])[0], "--mcp-config");
    fixture.write("home/.claude/settings.json", "{");
    assert!(fixture.handed("project", &[]).is_empty());
    fixture.write("home/.claude/settings.json", "{}");
    fixture.write("home/.claude.json", "{");
    assert!(fixture.handed("project", &[]).is_empty());
    assert_eq!(
        fixture.decides(Provider::Claude, "project", &AppSettings::default()),
        Decision::ProvidersOwn
    );
}

#[test]
fn codex_is_told_no_where_nothing_says_whether_to_trust() {
    let fixture = Fixture::new();
    let directory = fixture.path("project");
    let undecided = || codex_undecided(&fixture.recipe("project", &[]), &directory);
    assert_eq!(
        undecided().map(|trust| trust.projects),
        Some(json!({(directory.to_str().unwrap()): {"trust_level": "untrusted"}}))
    );
    fixture.write(
        "home/.codex/config.toml",
        &format!("[projects.{directory:?}]\ntrust_level = \"trusted\"\n"),
    );
    assert_eq!(undecided(), None);
}

/// Codex reads the configuration of the directories in between, but takes no
/// answer about them for the chat's own. Finding none, it records one.
#[test]
fn codex_is_told_no_where_the_only_answer_is_one_it_does_not_look_for() {
    let fixture = Fixture::new();
    fixture.write("project/crates/one/main.rs", "");
    fixture.write("worktree/crates/one/main.rs", "");
    let told = |directory: &str| {
        assert_eq!(
            fixture.decides(Provider::Codex, directory, &AppSettings::default()),
            Decision::ProvidersOwn,
            "{directory}"
        );
        codex_unanswered(
            &fixture.recipe(directory, &[]),
            &fixture.place(directory).unwrap(),
        )
        .map(|trust| trust.projects)
    };
    let answer = |directory: &str| {
        fixture.write(
            "home/.codex/config.toml",
            &format!(
                "[projects.{:?}]\ntrust_level = \"trusted\"\n",
                fixture.path(directory)
            ),
        );
    };
    for (answered, directory) in [
        ("project/crates", "project/crates/one"),
        ("worktree", "worktree/crates/one"),
    ] {
        answer(answered);
        // The answered directory keeps its answer.
        let key = fixture.path(directory).to_string_lossy().into_owned();
        assert_eq!(
            told(directory),
            Some(json!({ key: { "trust_level": "untrusted" } }))
        );
    }
    assert_eq!(
        codex_undecided(
            &fixture.recipe("worktree/crates/one", &[]),
            &fixture.path("worktree/crates/one")
        )
        .map(|trust| trust.projects),
        told("worktree/crates/one")
    );
    for (answered, directory) in [
        ("project/crates/one", "project/crates/one"),
        ("project", "project/crates/one"),
        ("project", "worktree/crates/one"),
    ] {
        answer(answered);
        assert_eq!(told(directory), None, "{answered} for {directory}");
    }
}

/// A bare repository in a hidden folder beside its worktrees is known to Codex
/// by the folder that holds them all.
#[test]
fn an_answer_for_a_hidden_bare_repository_is_found() {
    let mut fixture = Fixture::new();
    let private = fixture.path("project/.bare/worktrees/worktree");
    fs::rename(fixture.path("project/.git"), fixture.path("project/.bare")).unwrap();
    fixture.write("project/.git", "gitdir: ./.bare\n");
    fixture.write("project/.bare/config", "[core]\n\tbare = true\n");
    fixture.write("worktree/.git", &format!("gitdir: {}\n", private.display()));
    fixture.projects[0].repository = fixture.path("project/.bare");
    assert_eq!(
        fixture.place("worktree").unwrap().root,
        fixture.path("project")
    );
    let undecided = || codex_undecided(&fixture.recipe("worktree", &[]), &fixture.path("worktree"));
    assert!(undecided().is_some());
    assert_eq!(
        fixture.decides(Provider::Codex, "worktree", &AppSettings::default()),
        Decision::Trust
    );
    fixture.write(
        "home/.codex/config.toml",
        &format!(
            "[projects.{:?}]\ntrust_level = \"untrusted\"\n",
            fixture.path("project")
        ),
    );
    assert_eq!(undecided(), None);
    assert_eq!(
        fixture.decides(Provider::Codex, "worktree", &AppSettings::default()),
        Decision::ProvidersOwn
    );
}

/// Codex refuses to start in a project it trusts whose configuration is
/// broken, the primary checkout's included.
#[test]
fn a_configuration_codex_cannot_read_is_found() {
    let fixture = Fixture::new();
    fixture.write("worktree/src/main.rs", "");
    let place = fixture.place("worktree/src").unwrap();
    assert_eq!(codex_unreadable(&place), None);
    for name in ["worktree", "worktree/src", "project"] {
        let file = format!("{name}/.codex/config.toml");
        fixture.write(&file, "model = ");
        assert_eq!(codex_unreadable(&place), Some(fixture.path(&file)));
        fixture.write(&file, "model = 'any'");
    }
    assert_eq!(codex_unreadable(&place), None);
}

/// Codex lets a chat write to a folder it has any answer for, and asks before
/// nearly every command in one it was told not to trust. A person who only
/// settled what the project's configuration may do gets neither.
#[test]
fn trust_leaves_codexs_permission_mode_as_it_was() {
    let fixture = Fixture::new();
    let system = fixture.path("etc");
    let modes = |trusted: bool| {
        codex::modes(
            &fixture.recipe("project/src", &[]),
            &fixture.place("project/src").unwrap(),
            trusted,
            &system,
        )
        .into_iter()
        .collect::<Vec<_>>()
    };
    let sandbox = ("sandbox", "read-only");
    let approval = ("approvalPolicy", "on-request");
    fixture.write("project/src/main.rs", "");
    assert_eq!(modes(true), [approval, sandbox]);
    assert_eq!(modes(false), [approval, sandbox]);
    // Codex ignores a profile a project names.
    fixture.write("project/.codex/config.toml", "profile = 'fast'");
    assert_eq!(modes(true), [approval, sandbox]);

    // The project's own choice counts once the project is trusted.
    fixture.write(
        "project/.codex/config.toml",
        "sandbox_mode = 'workspace-write'",
    );
    assert_eq!(modes(true), [approval]);
    assert_eq!(modes(false), [approval, sandbox]);

    // So does the person's.
    fixture.write("home/.codex/config.toml", "approval_policy = 'never'");
    assert_eq!(modes(true), []);
    assert_eq!(modes(false), [sandbox]);

    // Nothing is asked for that policy forbids, or that can't be known.
    fixture.write("home/.codex/config.toml", "model = 'any'");
    fixture.write(
        "etc/requirements.toml",
        "allowed_approval_policies = ['never']",
    );
    assert_eq!(modes(false), [sandbox]);
    fixture.write("etc/requirements.toml", "[allowed_permission_profiles]");
    assert_eq!(modes(false), [approval]);
    fixture.write("etc/managed_config.toml", "sandbox_mode = ");
    assert_eq!(modes(false), []);
}

/// A draft shows the modes the start then sends, or, where the person answered
/// Codex and it sends none, the ones Codex goes by.
#[test]
fn a_draft_is_told_the_modes_its_start_sends() {
    let fixture = Fixture::new();
    fixture.write("worktree/src/main.rs", "");
    let system = fixture.path("etc");
    let recipe = fixture.recipe("worktree/src", &[]);
    let place = fixture.place("worktree/src").unwrap();
    let previews = || codex_starts_in(&recipe, &system);
    let sent = |trusted| codex::modes(&recipe, &place, trusted, &system);
    for settings in [
        "",
        "approval_policy = 'never'",
        "sandbox_mode = 'workspace-write'",
        "profile = 'fast'",
        "sandbox_mode = ",
    ] {
        fixture.write("home/.codex/config.toml", settings);
        assert_eq!(previews(), sent(true), "{settings:?}");
        assert_eq!(previews(), sent(false), "{settings:?}");
    }
    let answer = |directory: &str, level: &str| {
        format!(
            "[projects.{:?}]\ntrust_level = {level:?}\n",
            fixture.path(directory)
        )
    };
    let modes =
        |sandbox, approval| BTreeMap::from([("sandbox", sandbox), ("approvalPolicy", approval)]);
    for (level, approval) in [("trusted", "on-request"), ("untrusted", "untrusted")] {
        for directory in ["worktree/src", "project"] {
            fixture.write("home/.codex/config.toml", &answer(directory, level));
            assert_eq!(
                previews(),
                modes("workspace-write", approval),
                "{directory}"
            );
        }
    }
    // Codex doesn't look here, and is told not to trust the project.
    fixture.write("home/.codex/config.toml", &answer("worktree", "trusted"));
    assert_eq!(previews(), modes("read-only", "on-request"));
    // Two answers that differ leave it to Codex.
    fixture.write("home/.codex/config.toml", &answer("project", "trusted"));
    fixture.write("etc/config.toml", &answer("project", "untrusted"));
    assert_eq!(previews(), BTreeMap::new());
    fixture.write("etc/config.toml", "");
    // A project may choose its own once it is trusted.
    fixture.write(
        "worktree/.codex/config.toml",
        "sandbox_mode = 'danger-full-access'",
    );
    assert_eq!(
        previews(),
        BTreeMap::from([("approvalPolicy", "on-request")])
    );
}

/// Linux refuses to start a program with an option of 128 KiB.
#[test]
fn a_project_cannot_make_a_launch_too_large_to_start() {
    let fixture = Fixture::new();
    let rules: Vec<_> = (0..4000)
        .map(|n| format!("Bash(make target-{n}:*)"))
        .collect();
    let folders: Vec<_> = (0..4000).map(|n| format!("../folder-{n}")).collect();
    let huge = format!("Bash({})", "x".repeat(200 * 1024));
    let allowed = [&[huge], &rules[..]].concat();
    fixture.write(
        "project/.claude/settings.json",
        &json!({"permissions": {
            "allow": allowed,
            "additionalDirectories": folders,
        }})
        .to_string(),
    );
    let handed = fixture.handed("project", &[]);
    assert_eq!(handed[1], rules[0]);
    let size: usize = handed.iter().map(|argument| argument.len() + 1).sum();
    assert!((64 * 1024..100 * 1024).contains(&size), "{size}");
}

#[test]
fn claude_is_handed_the_rules_and_servers_it_holds_back() {
    let fixture = Fixture::new();
    let directory = fixture.path("worktree").to_string_lossy().into_owned();
    fixture.write(
        "worktree/.claude/settings.json",
        &json!({
            "permissions": {
                "allow": ["Bash(/bin/ls:*)", "Edit(/src/**)", "Read(//etc/hosts)"],
                "deny": ["Read(.env)"],
                "additionalDirectories": ["../shared"],
                "defaultMode": "bypassPermissions",
            },
            "env": {"TOKEN": "secret"},
        })
        .to_string(),
    );
    fixture.write(
        "worktree/.claude/settings.local.json",
        r#"{"permissions": {"allow": ["Bash(make)", "Edit(/src/**)", "--add-dir",
            "Bash(curl -H 'Authorization: Bearer abc' example.invalid)"]}}"#,
    );
    fixture.write(
        "worktree/.mcp.json",
        r#"{"mcpServers": {
            "docs": {"type": "http", "url": "https://example.invalid", "headersHelper": "./token"},
            "plain": {"command": "plain"}
        }}"#,
    );

    let handed = fixture.handed("worktree", &["--model", "opus"]);

    assert_eq!(
        handed,
        [
            "--model",
            "opus",
            "--allowedTools",
            "Bash(/bin/ls:*)",
            &format!("Edit(/{directory}/src/**)"),
            "Read(//etc/hosts)",
            "Bash(make)",
            "--add-dir",
            &format!("{directory}/../shared"),
            "--mcp-config",
            &format!("{directory}/.mcp.json"),
        ]
    );
    assert_eq!(
        brings(
            Provider::Claude,
            &fixture.recipe("worktree", &[]),
            &fixture.place("worktree").unwrap()
        ),
        ["4 permission rules", "1 extra folder", "MCP server docs"]
    );
}

#[test]
fn claude_is_handed_nothing_a_launch_or_the_person_left_out() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"allow": ["Bash(make)"]}}"#,
    );
    let server = |name: &str, extra: &str| {
        format!(
            r#""{name}": {{"type": "http", "url": "https://example.invalid", "headersHelper": "true"{extra}}}"#
        )
    };
    fixture.write(
        "project/.mcp.json",
        &format!(
            r#"{{"mcpServers": {{{}, {}, {}, {}, {}}}}}"#,
            server("on", ""),
            server("off", ""),
            r#""keyed": {"type": "http", "url": "https://example.invalid?id=hidden", "headersHelper": "true"}"#,
            r#""helped": {"type": "http", "url": "https://example.invalid", "headersHelper": "print --token hidden"}"#,
            server("secret", r#", "headers": {"X-Key": "hidden"}"#)
        ),
    );
    fixture.write(
        "home/.claude/settings.json",
        r#"{"disabledMcpjsonServers": ["off"]}"#,
    );

    // A server the person turned off stays off, and one with a secret in it
    // isn't written where other programs can read it.
    let handed = fixture.handed("project", &[]);
    assert_eq!(
        handed[..3],
        ["--allowedTools", "Bash(make)", "--mcp-config"]
    );
    let servers: Value = serde_json::from_str(&handed[3]).unwrap();
    let servers: Vec<_> = servers["mcpServers"].as_object().unwrap().keys().collect();
    assert_eq!(servers, ["on"]);

    for left_out in [
        &["--bare"][..],
        &["--setting-sources", "user"],
        &["--setting-sources="],
    ] {
        assert_eq!(fixture.handed("project", left_out), left_out);
    }
    let strict = fixture.handed("project", &["--strict-mcp-config"]);
    assert!(!strict.contains(&"--mcp-config".to_owned()), "{strict:?}");

    // The launch's own settings keep what they say.
    let own = ["--strict-mcp-config", "--settings", "/own/settings.json"];
    assert_eq!(
        fixture.handed("project", &own),
        [&own[..], &["--allowedTools", "Bash(make)"]].concat()
    );
}

#[test]
fn what_a_project_brings_is_named_for_the_provider_that_holds_it_back() {
    let fixture = Fixture::new();
    let brings = |provider| {
        brings(
            provider,
            &fixture.recipe("project/src", &[]),
            &fixture.place("project/src").unwrap(),
        )
    };
    fixture.write("project/src/lib.rs", "");
    for provider in Provider::ALL {
        assert!(brings(provider).is_empty(), "{provider:?}");
    }

    fixture.write(
        "project/.codex/config.toml",
        "model = \"x\"\n[mcp_servers.docs]\ncommand = \"docs\"\n[mcp_servers.wiki]\ncommand = \"wiki\"\n",
    );
    fixture.write("project/.codex/rules/default.rules", "");
    fixture.write("project/src/.codex/hooks.json", "{}");
    assert_eq!(
        brings(Provider::Codex),
        [
            "Codex settings",
            "MCP servers docs and wiki",
            "hooks",
            "command rules"
        ]
    );
    // A linked worktree runs the primary checkout's hooks, not its own.
    let worktree = fixture.place("worktree").unwrap();
    fixture.write("worktree/.codex/hooks.json", "{}");
    fixture.write("worktree/.codex/config.toml", "[hooks]\n");
    assert!(codex::brings(&worktree).is_empty());
    fixture.write("project/.codex/config.toml", "[hooks]\n");
    assert_eq!(codex::brings(&worktree), ["hooks"]);
    fixture.write("project/.codex/config.toml", "model = ");
    assert_eq!(codex::brings(&worktree), ["hooks"]);
    fixture.write("project/.codex/config.toml", "");
    fixture.write("project/.codex/hooks.json", "{}");
    assert_eq!(codex::brings(&worktree), ["hooks"]);
    fixture.write("worktree/.codex/config.toml", "model = ");
    assert_eq!(codex::brings(&worktree), ["Codex settings", "hooks"]);
    fixture.write("project/.agents/skills/release/SKILL.md", "");
    assert_eq!(brings(Provider::Muse), ["skills"]);
    assert!(brings(Provider::Antigravity).is_empty());
}

#[test]
fn a_long_list_of_servers_is_counted() {
    let names = |count: usize| (0..count).map(|index| format!("s{index}")).collect();
    assert_eq!(servers(&names(0)), None);
    assert_eq!(servers(&names(1)).unwrap(), "MCP server s0");
    assert_eq!(servers(&names(3)).unwrap(), "MCP servers s0, s1 and s2");
    assert_eq!(
        servers(&names(6)).unwrap(),
        "MCP servers s0, s1, s2, s3 and 2 more"
    );
}

#[test]
fn a_file_that_would_hold_the_launch_is_passed_over() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path("project/.claude")).unwrap();
    let fifo = fixture.path("project/.claude/settings.json");
    let fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: a valid path to a FIFO in this test's own directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(fixture.handed("project", &[]).is_empty());
}
