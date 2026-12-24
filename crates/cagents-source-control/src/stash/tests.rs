use super::*;
use cagents::{
    process::{ProcessFailure, ProcessOutput},
    repository::test_fixture::git::{IsolatedExecutor, git, git_output, service},
};
use std::{fs, path::PathBuf, sync::Arc};

/// A repository whose `main` has "one" in `tracked`.
struct Fixture {
    _directory: tempfile::TempDir,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path().join("work");
        git(directory.path(), &["init", "-b", "main", "work"]);
        for (key, value) in [
            ("user.name", "Fixture"),
            ("user.email", "fixture@example.invalid"),
        ] {
            git(&work, &["config", key, value]);
        }
        let fixture = Self {
            _directory: directory,
            work,
        };
        fixture.write("tracked", "one\n");
        git(&fixture.work, &["add", "tracked"]);
        git(&fixture.work, &["commit", "-m", "first"]);
        fixture
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.work.join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.work.join(name)).ok()
    }

    fn status(&self) -> String {
        String::from_utf8(git_output(&self.work, &["status", "--porcelain"])).unwrap()
    }

    fn push(&self, message: &str) -> MutationOutcome {
        Stashes::new(&service(), &self.work)
            .push(message, &CancellationToken::new())
            .unwrap()
    }

    fn list(&self) -> Vec<Stash> {
        Stashes::new(&service(), &self.work)
            .list(&CancellationToken::new())
            .unwrap()
    }

    fn messages(&self) -> Vec<String> {
        self.list().into_iter().map(|stash| stash.message).collect()
    }

    fn restore(&self, stash: &Stash) -> MutationOutcome {
        Stashes::new(&service(), &self.work)
            .restore(&stash.oid, &CancellationToken::new())
            .unwrap()
    }

    fn drop(&self, stash: &Stash) -> MutationOutcome {
        Stashes::new(&service(), &self.work)
            .drop(&stash.oid, &CancellationToken::new())
            .unwrap()
    }
}

fn applied(outcome: &MutationOutcome) -> bool {
    matches!(outcome, MutationOutcome::Applied { .. })
}

fn refused(outcome: MutationOutcome) -> String {
    match outcome {
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } => reason,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn everything_is_put_aside_and_comes_back_as_it_was() {
    let fixture = Fixture::new();
    fixture.write(".git/info/exclude", "ignored\n");
    fixture.write("ignored", "stays\n");
    fixture.write("staged", "new and staged\n");
    git(&fixture.work, &["add", "staged"]);
    fixture.write("tracked", "two\n");
    fixture.write("untracked", "new\n");
    let before = fixture.status();

    assert!(applied(&fixture.push("half done")));
    assert_eq!(fixture.status(), "");
    assert_eq!(fixture.read("ignored").as_deref(), Some("stays\n"));

    let [stash] = &fixture.list()[..] else {
        panic!("one stash");
    };
    assert_eq!(stash.message, "half done");
    assert_eq!(stash.branch.as_deref(), Some("main"));
    assert!(applied(&fixture.restore(stash)));
    assert_eq!(fixture.status(), before);
    assert_eq!(fixture.read("tracked").as_deref(), Some("two\n"));
    assert_eq!(fixture.read("untracked").as_deref(), Some("new\n"));
    assert!(fixture.list().is_empty());
}

#[test]
fn nothing_to_stash_says_so() {
    let fixture = Fixture::new();
    fixture.write("tracked", "two\n");
    assert!(applied(&fixture.push("earlier")));
    refused(fixture.push("nothing"));
    assert_eq!(fixture.messages(), ["earlier"]);
}

#[test]
fn a_stash_is_found_wherever_it_is_in_the_list() {
    let fixture = Fixture::new();
    for (content, message) in [("a\n", "oldest"), ("b\n", "middle"), ("c\n", "newest")] {
        fixture.write("tracked", content);
        assert!(applied(&fixture.push(message)));
    }
    let listed = fixture.list();
    assert!(applied(&fixture.drop(&listed[1])));
    assert_eq!(fixture.messages(), ["newest", "oldest"]);
    // It is gone already, which is what was asked for.
    assert!(applied(&fixture.drop(&listed[1])));
    assert_eq!(fixture.messages(), ["newest", "oldest"]);
    refused(fixture.restore(&listed[1]));

    assert!(applied(&fixture.restore(&listed[2])));
    assert_eq!(fixture.read("tracked").as_deref(), Some("a\n"));
    assert_eq!(fixture.messages(), ["newest"]);
}

#[test]
fn a_conflict_keeps_the_stash() {
    let fixture = Fixture::new();
    fixture.write("tracked", "mine\n");
    assert!(applied(&fixture.push("mine")));
    fixture.write("tracked", "theirs\n");
    git(&fixture.work, &["commit", "-am", "theirs"]);

    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    let conflicted = fixture.read("tracked").unwrap();
    assert!(conflicted.contains("mine\n") && conflicted.contains("theirs\n"));
    assert_eq!(fixture.messages(), ["mine"]);

    // Neither may run into unresolved conflicts.
    refused(fixture.push("conflicts"));
    refused(fixture.restore(&stash));
    assert_eq!(fixture.read("tracked").unwrap(), conflicted);
    assert_eq!(fixture.messages(), ["mine"]);
}

#[test]
fn a_new_file_never_replaces_one_that_is_there() {
    let fixture = Fixture::new();
    fixture.write("tracked", "two\n");
    fixture.write("notes", "stashed\n");
    assert!(applied(&fixture.push("notes")));
    fixture.write("notes", "written since\n");

    let stash = fixture.list().remove(0);
    let reason = refused(fixture.restore(&stash));
    assert!(reason.contains("notes"), "{reason}");
    assert_eq!(fixture.read("notes").as_deref(), Some("written since\n"));
    assert_eq!(fixture.read("tracked").as_deref(), Some("one\n"));
    assert_eq!(fixture.messages(), ["notes"]);
}

#[test]
fn changes_come_back_when_what_was_staged_no_longer_fits() {
    let fixture = Fixture::new();
    fixture.write("tracked", "staged\n");
    git(&fixture.work, &["add", "tracked"]);
    fixture.write("tracked", "one\n");
    fixture.write("other", "new\n");
    assert!(applied(&fixture.push("staged")));
    fixture.write("tracked", "moved on\n");
    git(&fixture.work, &["commit", "-am", "moved on"]);

    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.read("other").as_deref(), Some("new\n"));
    assert_eq!(fixture.read("tracked").as_deref(), Some("moved on\n"));
}

/// Someone else stashes right before this process drops.
struct Interrupted {
    work: PathBuf,
}

impl ProcessExecutor for Interrupted {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        if command.arguments.iter().any(|argument| argument == "drop") {
            fs::write(self.work.join("tracked"), "an agent's\n").unwrap();
            git(&self.work, &["stash", "push", "--message", "an agent's"]);
        }
        IsolatedExecutor.execute(command, cancellation)
    }
}

#[test]
fn dropping_never_loses_a_stash_made_meanwhile() {
    let fixture = Fixture::new();
    fixture.write("tracked", "two\n");
    assert!(applied(&fixture.push("mine")));
    fixture.write("tracked", "three\n");
    assert!(applied(&fixture.push("later")));
    let listed = fixture.list();

    // The agent's stash moves "mine" down, so its place now holds "later".
    let interrupted = RepositoryService::new(
        "git",
        Arc::new(Interrupted {
            work: fixture.work.clone(),
        }),
    );
    refused(
        Stashes::new(&interrupted, &fixture.work)
            .drop(&listed[1].oid, &CancellationToken::new())
            .unwrap(),
    );
    let mut messages = fixture.messages();
    messages.sort();
    assert_eq!(messages, ["an agent's", "later", "mine"]);
    let restored = fixture
        .list()
        .into_iter()
        .find(|stash| stash.message == "later")
        .unwrap();
    assert_eq!(restored.oid, listed[0].oid);
}

#[test]
fn subjects_say_the_branch_and_the_message() {
    assert_eq!(
        described("On fix/a: b: c"),
        (Some("fix/a".into()), "b: c".into())
    );
    assert_eq!(
        described("WIP on (no branch): 1234567 first"),
        (None, "1234567 first".into())
    );
    assert_eq!(described("by hand"), (None, "by hand".into()));
}
