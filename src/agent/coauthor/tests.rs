use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

fn changed(credit: bool, current: Option<&str>) -> Option<Change> {
    change(credit, current.map(OsStr::new))
}

fn set(value: &str) -> Option<Change> {
    Some(Change::Set(value.into()))
}

fn hook() -> String {
    hook_entries().join(" ")
}

#[test]
fn appends_after_existing_entries_and_keeps_them() {
    let person = "'http.extraHeader=Authorization: Bearer token' 'a.b'='c'";
    assert_eq!(
        changed(true, Some(person)),
        set(&format!("{person} {}", hook()))
    );
    assert_eq!(changed(true, None), set(&hook()));
    assert!(hook().starts_with("'hook.cagents-coauthor.event=commit-msg' "));
    assert!(hook().contains(TRAILER));
}

#[test]
fn registering_twice_changes_nothing() {
    let mut environment = BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]);
    apply_to_map(true, &mut environment);
    let once = environment.clone();
    assert_eq!(changed(true, Some(&environment[ENVIRONMENT])), None);
    apply_to_map(true, &mut environment);
    assert_eq!(environment, once);
    assert_eq!(environment["PATH"], "/usr/bin");
}

#[test]
fn off_adds_nothing_to_an_environment_without_the_hook() {
    assert_eq!(changed(false, None), None);
    assert_eq!(changed(false, Some("'user.name=Person'")), None);
}

#[test]
fn off_removes_an_inherited_hook_and_keeps_what_else_is_there() {
    // `git -c` appended its own entry after ours in between.
    let inherited = format!("'a.b=1' {} 'c.d'='2'", hook());
    assert_eq!(changed(false, Some(&inherited)), set("'a.b=1' 'c.d'='2'"));
    assert_eq!(
        without_hook(&inherited).as_deref(),
        Some("'a.b=1' 'c.d'='2'")
    );
    assert_eq!(changed(false, Some(&hook())), Some(Change::Remove));
    assert_eq!(without_hook(&hook()), None);
    assert_eq!(without_hook("'a.b=1'").as_deref(), Some("'a.b=1'"));

    let mut environment = BTreeMap::new();
    apply_to_map(true, &mut environment);
    apply_to_map(false, &mut environment);
    assert!(environment.is_empty(), "{environment:?}");
}

#[test]
fn leaves_a_value_git_would_refuse_alone() {
    for value in ["'a.b=1", "'a.b=1' \\"] {
        assert_eq!(changed(true, Some(value)), None, "{value}");
    }
}

/// Git, run in `repository` with only `environment` and a private home.
fn git(repository: &Path, home: &Path, environment: &BTreeMap<String, String>) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(repository)
        .env_clear()
        .envs(environment)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_EDITOR", "true")
        .env("GIT_AUTHOR_NAME", "Person")
        .env("GIT_AUTHOR_EMAIL", "person@example.com")
        .env("GIT_COMMITTER_NAME", "Person")
        .env("GIT_COMMITTER_EMAIL", "person@example.com");
    command
}

fn run(mut command: Command) -> String {
    let output = command.output().expect("run git");
    assert!(
        output.status.success(),
        "{command:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn refused(mut command: Command) -> String {
    let output = command.output().expect("run git");
    assert!(!output.status.success(), "{command:?} succeeded");
    String::from_utf8(output.stderr).unwrap()
}

fn supports_configured_hooks() -> bool {
    let Ok(output) = Command::new("git").arg("--version").output() else {
        return false;
    };
    git_version(&String::from_utf8_lossy(&output.stdout)) >= Some(GIT)
}

#[test]
fn reads_the_version_git_prints() {
    for (printed, version) in [
        ("git version 2.54.0\n", Some((2, 54))),
        ("git version 2.39.5 (Apple Git-154)\n", Some((2, 39))),
        ("git version 2.55-rc1\n", Some((2, 55))),
        ("git version 2.47.1.windows.1\n", Some((2, 47))),
        ("git version 3.0", Some((3, 0))),
        ("git version next", None),
        ("", None),
    ] {
        assert_eq!(git_version(printed), version, "{printed:?}");
    }
}

#[test]
fn credits_each_commit_an_agent_writes_once_and_no_other() {
    if !supports_configured_hooks() {
        eprintln!("skipped: Git before 2.54 has no configured hooks");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repository");
    let home = root.path().join("home");
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    // The person's environment already carries configuration of its own.
    let person = BTreeMap::from([(
        ENVIRONMENT.to_owned(),
        "'commit.gpgsign=false' 'init.defaultBranch'='main'".to_owned(),
    )]);
    let mut agent = person.clone();
    apply_to_map(true, &mut agent);
    let as_person = |arguments: &[&str]| {
        let mut command = git(&repository, &home, &person);
        command.args(arguments);
        run(command)
    };
    let as_agent = |arguments: &[&str]| {
        let mut command = git(&repository, &home, &agent);
        command.args(arguments);
        command
    };
    let message = || as_person(&["log", "-1", "--format=%B"]);
    let credits = || {
        let message = message();
        let count = message.lines().filter(|line| *line == TRAILER).count();
        (count, message)
    };
    let touch = |name: &str| std::fs::write(repository.join(name), name).unwrap();
    let commit_new = |name: &str, arguments: &[&str]| {
        touch(name);
        as_person(&["add", name]);
        let mut command = as_agent(&["commit", "--quiet"]);
        command.args(arguments);
        run(command);
    };

    as_person(&["init", "--quiet"]);
    touch("base");
    as_person(&["add", "base"]);
    as_person(&["commit", "--quiet", "-m", "Person's commit"]);
    assert_eq!(credits().0, 0, "the person's commit is unchanged");

    commit_new("one", &["-m", "Agent's commit", "-m", "Body."]);
    let (count, made) = credits();
    assert_eq!(count, 1, "{made}");
    assert!(made.starts_with("Agent's commit\n\nBody.\n\n"), "{made}");

    std::fs::write(root.path().join("message"), "From a file\n").unwrap();
    let file = root.path().join("message");
    commit_new("two", &["-F", file.to_str().unwrap()]);
    assert_eq!(credits().0, 1, "{}", credits().1);

    run(as_agent(&["commit", "--quiet", "--amend", "-m", "Amended"]));
    assert_eq!(credits().0, 1, "{}", credits().1);
    run(as_agent(&["commit", "--quiet", "--amend", "--no-edit"]));
    assert_eq!(credits().0, 1, "{}", credits().1);

    as_person(&["switch", "--quiet", "-c", "side"]);
    touch("side");
    as_person(&["add", "side"]);
    as_person(&["commit", "--quiet", "-m", "Person's side commit"]);
    as_person(&["switch", "--quiet", "main"]);
    run(as_agent(&[
        "merge",
        "--quiet",
        "--no-ff",
        "--no-edit",
        "side",
    ]));
    let (count, merge) = credits();
    assert!(merge.starts_with("Merge branch 'side'"), "{merge}");
    assert_eq!(count, 1, "{merge}");

    // Replaying or reverting a commit is not writing a message.
    as_person(&["switch", "--quiet", "-c", "replay", "side~1"]);
    run(as_agent(&["cherry-pick", "side"]));
    assert_eq!(credits().0, 0, "{}", credits().1);
    run(as_agent(&["revert", "--no-edit", "HEAD"]));
    assert_eq!(credits().0, 0, "{}", credits().1);
    // Rewording one during a rebase is.
    let mut reword = as_agent(&["rebase", "--quiet", "-i", "HEAD~1"]);
    reword.env(
        "GIT_SEQUENCE_EDITOR",
        "sh -c 'sed s/^pick/reword/ \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"' editor",
    );
    run(reword);
    assert_eq!(credits().0, 1, "{}", credits().1);

    // A message left empty, or the unedited template, still aborts.
    touch("three");
    as_person(&["add", "three"]);
    let mut empty = as_agent(&["commit", "--quiet"]);
    empty.env("GIT_EDITOR", "sh -c ': > \"$1\"' editor");
    assert!(refused(empty).contains("empty commit message"));
    std::fs::write(root.path().join("template"), "Template subject\n# Hint\n").unwrap();
    let mut template = as_agent(&["commit", "--quiet"]);
    template.env(
        ENVIRONMENT,
        format!("'commit.template=../template' {}", agent[ENVIRONMENT]),
    );
    assert!(refused(template).contains("did not edit the message"));
}
