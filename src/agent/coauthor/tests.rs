use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).into(), (*value).into()))
        .collect()
}

fn config_entries(environment: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let count: usize = environment
        .get("GIT_CONFIG_COUNT")
        .map_or(0, |count| count.parse().unwrap());
    (0..count)
        .map(|index| {
            (
                environment[&format!("GIT_CONFIG_KEY_{index}")].clone(),
                environment[&format!("GIT_CONFIG_VALUE_{index}")].clone(),
            )
        })
        .collect()
}

#[test]
fn appends_after_existing_entries_and_keeps_them() {
    let mut environment = map(&[
        ("PATH", "/usr/bin"),
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_CONFIG_KEY_0", "http.extraHeader"),
        ("GIT_CONFIG_VALUE_0", "Authorization: Bearer token"),
        ("GIT_CONFIG_KEY_1", "commit.gpgsign"),
        ("GIT_CONFIG_VALUE_1", "false"),
    ]);
    apply_to_map(true, &mut environment);
    let entries = config_entries(&environment);
    assert_eq!(entries.len(), 4);
    assert_eq!(
        entries[..2],
        [
            (
                "http.extraHeader".into(),
                "Authorization: Bearer token".into()
            ),
            ("commit.gpgsign".into(), "false".into()),
        ]
    );
    assert_eq!(
        entries[2],
        ("hook.cagents-coauthor.event".into(), "commit-msg".into())
    );
    assert_eq!(entries[3].0, "hook.cagents-coauthor.command");
    assert!(entries[3].1.contains(TRAILER));
    assert_eq!(environment["PATH"], "/usr/bin");
}

#[test]
fn registering_twice_changes_nothing() {
    let mut environment = map(&[]);
    apply_to_map(true, &mut environment);
    let once = environment.clone();
    assert!(environment_changes(true, |name| environment.get(name).map(Into::into)).is_empty());
    apply_to_map(true, &mut environment);
    assert_eq!(environment, once);
}

#[test]
fn off_adds_nothing_to_an_environment_without_the_hook() {
    for entries in [
        &[][..],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "user.name"),
            ("GIT_CONFIG_VALUE_0", "Person"),
        ][..],
    ] {
        let environment = map(entries);
        assert!(
            environment_changes(false, |name| environment.get(name).map(Into::into)).is_empty()
        );
    }
}

#[test]
fn off_removes_an_inherited_hook_and_renumbers_what_follows() {
    let mut environment = map(&[("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "a.b")]);
    environment.insert("GIT_CONFIG_VALUE_0".into(), "1".into());
    apply_to_map(true, &mut environment);
    // Something launched in between appended its own entry after ours.
    environment.insert("GIT_CONFIG_COUNT".into(), "4".into());
    environment.insert("GIT_CONFIG_KEY_3".into(), "c.d".into());
    environment.insert("GIT_CONFIG_VALUE_3".into(), "2".into());

    apply_to_map(false, &mut environment);
    assert_eq!(
        config_entries(&environment),
        [("a.b".into(), "1".into()), ("c.d".into(), "2".into())]
    );
    assert!(!environment.contains_key("GIT_CONFIG_KEY_2"));
    assert!(!environment.contains_key("GIT_CONFIG_VALUE_3"));

    let mut only_ours = map(&[]);
    apply_to_map(true, &mut only_ours);
    apply_to_map(false, &mut only_ours);
    assert!(only_ours.is_empty(), "{only_ours:?}");
}

#[test]
fn leaves_entries_git_would_refuse_alone() {
    for entries in [
        &[("GIT_CONFIG_COUNT", "many")][..],
        &[("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "a.b")][..],
        &[("GIT_CONFIG_COUNT", "-1")][..],
    ] {
        let environment = map(entries);
        assert!(environment_changes(true, |name| environment.get(name).map(Into::into)).is_empty());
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

fn supports_configured_hooks() -> bool {
    let Ok(output) = Command::new("git").arg("--version").output() else {
        return false;
    };
    let version = String::from_utf8_lossy(&output.stdout);
    let mut parts = version
        .trim()
        .trim_start_matches("git version ")
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (2, 54)
}

#[test]
fn credits_each_kind_of_commit_once_and_only_new_commits() {
    if !supports_configured_hooks() {
        eprintln!("skipped: Git before 2.54 has no configured hooks");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repository");
    let home = root.path().join("home");
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    // The person's environment already carries its own configuration, as a
    // signing or hooks-path override would.
    let person = map(&[
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_CONFIG_KEY_0", "commit.gpgsign"),
        ("GIT_CONFIG_VALUE_0", "false"),
        ("GIT_CONFIG_KEY_1", "init.defaultBranch"),
        ("GIT_CONFIG_VALUE_1", "main"),
    ]);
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
        run(command)
    };
    let message = || as_person(&["log", "-1", "--format=%B"]);
    let credits = |message: &str| message.lines().filter(|line| *line == TRAILER).count();
    let touch = |name: &str| std::fs::write(repository.join(name), name).unwrap();

    as_person(&["init", "--quiet"]);
    touch("base");
    as_person(&["add", "base"]);
    as_person(&["commit", "--quiet", "-m", "Person's commit"]);
    assert_eq!(credits(&message()), 0, "the person's commit is unchanged");

    touch("one");
    as_agent(&["add", "one"]);
    as_agent(&["commit", "--quiet", "-m", "Agent's commit", "-m", "Body."]);
    let made = message();
    assert_eq!(credits(&made), 1, "{made}");
    assert!(made.starts_with("Agent's commit\n\nBody.\n\n"), "{made}");

    as_agent(&["commit", "--quiet", "--amend", "-m", "Amended"]);
    assert_eq!(credits(&message()), 1, "{}", message());
    as_agent(&["commit", "--quiet", "--amend", "--no-edit"]);
    assert_eq!(credits(&message()), 1, "{}", message());

    as_person(&["switch", "--quiet", "-c", "side"]);
    touch("side");
    as_person(&["add", "side"]);
    as_person(&["commit", "--quiet", "-m", "Person's side commit"]);
    as_person(&["switch", "--quiet", "main"]);
    as_agent(&["merge", "--quiet", "--no-ff", "--no-edit", "side"]);
    let merge = message();
    assert!(merge.starts_with("Merge branch 'side'"), "{merge}");
    assert_eq!(credits(&merge), 1, "{merge}");

    // Replaying the person's commit is not a commit the agent wrote.
    as_person(&["switch", "--quiet", "-c", "replay", "side~1"]);
    as_agent(&["cherry-pick", "side"]);
    assert_eq!(credits(&message()), 0, "{}", message());

    // A message left empty still aborts the commit.
    touch("two");
    as_agent(&["add", "two"]);
    let mut empty = git(&repository, &home, &agent);
    empty
        .args(["commit", "--quiet"])
        .env("GIT_EDITOR", "sh -c ': > \"$1\"' editor");
    assert!(!empty.output().unwrap().status.success());
}
