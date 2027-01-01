use super::*;
use cagents::{
    process::{ProcessFailure, ProcessOutput},
    repository::test_fixture::git::{IsolatedExecutor, git, git_output, service},
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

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

/// Prints what happened instead, for the assertion that fails on it.
fn applied(outcome: &MutationOutcome) -> bool {
    let applied = matches!(outcome, MutationOutcome::Applied { .. });
    if !applied {
        eprintln!("not applied: {outcome:?}");
    }
    applied
}

fn refused(outcome: MutationOutcome) -> String {
    match outcome {
        MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } => reason,
        other => panic!("not refused: {other:?}"),
    }
}

/// What a change that was made says went wrong with it.
fn partial(outcome: MutationOutcome) -> String {
    match outcome {
        MutationOutcome::PartiallyApplied { failures, .. } => failures[0].to_string(),
        other => panic!("not partial: {other:?}"),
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
    let reason = partial(fixture.restore(&stash));
    assert!(reason.contains("conflicts"), "{reason}");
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
    let reason = partial(fixture.restore(&stash));
    assert!(reason.contains("staged"), "{reason}");
    assert_eq!(fixture.read("other").as_deref(), Some("new\n"));
    assert_eq!(fixture.read("tracked").as_deref(), Some("moved on\n"));
    // Nothing else has what was staged.
    assert_eq!(fixture.messages(), ["staged"]);
}

/// Someone else changes the list right before this process first drops.
struct Interrupted<F> {
    change: F,
    done: AtomicBool,
}

impl<F: Fn() + Send + Sync> ProcessExecutor for Interrupted<F> {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        if command.arguments.iter().any(|argument| argument == "drop")
            && !self.done.swap(true, Ordering::Relaxed)
        {
            (self.change)();
        }
        IsolatedExecutor.execute(command, cancellation)
    }
}

/// Drops `stash` while `change` happens, which has to work, and gives what is
/// listed then.
fn dropped_while(
    fixture: &Fixture,
    stash: &Stash,
    change: impl Fn() + Send + Sync + 'static,
) -> Vec<Stash> {
    let interrupted = RepositoryService::new(
        "git",
        Arc::new(Interrupted {
            change,
            done: AtomicBool::new(false),
        }),
    );
    let outcome = Stashes::new(&interrupted, &fixture.work)
        .drop(&stash.oid, &CancellationToken::new())
        .unwrap();
    assert!(applied(&outcome), "{outcome:?}");
    fixture.list()
}

fn sorted(stashes: &[Stash]) -> Vec<&str> {
    let mut messages = stashes
        .iter()
        .map(|stash| stash.message.as_str())
        .collect::<Vec<_>>();
    messages.sort_unstable();
    messages
}

#[test]
fn dropping_never_loses_a_stash_made_meanwhile() {
    // The agent's stash takes the first place, whichever is dropped.
    for (dropped, left) in [(0, "older"), (1, "newer")] {
        let fixture = Fixture::new();
        for (content, message) in [("two\n", "older"), ("three\n", "newer")] {
            fixture.write("tracked", content);
            assert!(applied(&fixture.push(message)));
        }
        let listed = fixture.list();
        let work = fixture.work.clone();
        let after = dropped_while(&fixture, &listed[dropped], move || {
            fs::write(work.join("tracked"), "an agent's\n").unwrap();
            git(&work, &["stash", "push", "--message", "an agent's"]);
        });
        assert_eq!(sorted(&after), ["an agent's", left]);
        let kept = after.iter().find(|stash| stash.message == left).unwrap();
        assert_eq!(kept, &listed[1 - dropped]);
    }
}

#[test]
fn dropping_never_takes_the_next_stash_for_one_that_went_meanwhile() {
    let fixture = Fixture::new();
    for (content, message) in [("two\n", "older"), ("three\n", "newer")] {
        fixture.write("tracked", content);
        assert!(applied(&fixture.push(message)));
    }
    let listed = fixture.list();
    let work = fixture.work.clone();
    let after = dropped_while(&fixture, &listed[0], move || {
        git(&work, &["stash", "drop", "stash@{0}"]);
    });
    assert_eq!(after, listed[1..]);
}

#[test]
fn what_is_staged_stays_staged_while_a_stash_comes_back() {
    let fixture = Fixture::new();
    git(&fixture.work, &["config", "stash.index", "true"]);
    fixture.write("tracked", "two\n");
    git(&fixture.work, &["add", "tracked"]);
    assert!(applied(&fixture.push("staged")));
    fixture.write("fresh", "mine\n");
    git(&fixture.work, &["add", "fresh"]);

    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.status(), "A  fresh\n M tracked\n");
}

#[test]
fn changes_to_the_same_file_come_first() {
    let fixture = Fixture::new();
    fixture.write("tracked", "stashed\n");
    fixture.write("notes", "stashed\n");
    assert!(applied(&fixture.push("mine")));
    fixture.write("tracked", "written since\n");

    let stash = fixture.list().remove(0);
    let reason = refused(fixture.restore(&stash));
    assert!(reason.contains("tracked"), "{reason}");
    assert_eq!(fixture.status(), " M tracked\n");
    assert_eq!(fixture.read("tracked").as_deref(), Some("written since\n"));
    assert_eq!(fixture.messages(), ["mine"]);
}

/// A submodule at `sub`, committed at the first of its two commits and checked
/// out at the second. Answers with both.
fn submodule(fixture: &Fixture) -> [String; 2] {
    let sub = fixture.work.join("sub");
    fs::create_dir(&sub).unwrap();
    git(&sub, &["init"]);
    let commit = |message| {
        git(&sub, &["commit", "--allow-empty", "-m", message]);
        String::from_utf8(git_output(&sub, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned()
    };
    let first = commit("first");
    git(&fixture.work, &["add", "sub"]);
    git(&fixture.work, &["commit", "-m", "submodule"]);
    [first, commit("second")]
}

#[test]
fn a_staged_submodule_comes_back() {
    let fixture = Fixture::new();
    submodule(&fixture);
    git(&fixture.work, &["add", "sub"]);
    fixture.write("tracked", "two\n");
    let before = fixture.status();
    assert_eq!(before, "M  sub\n M tracked\n");
    assert!(applied(&fixture.push("submodule")));
    // Git leaves its folder at the commit it had.
    assert_eq!(fixture.status(), " M sub\n");

    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.status(), before);
    assert!(fixture.list().is_empty());
}

#[test]
fn another_commit_staged_for_a_submodule_comes_first() {
    let fixture = Fixture::new();
    submodule(&fixture);
    git(&fixture.work, &["add", "sub"]);
    fixture.write("tracked", "two\n");
    assert!(applied(&fixture.push("submodule")));
    git(
        &fixture.work.join("sub"),
        &["commit", "--allow-empty", "-m", "third"],
    );
    git(&fixture.work, &["add", "sub"]);

    let stash = fixture.list().remove(0);
    let reason = refused(fixture.restore(&stash));
    assert!(reason.contains("changes to sub"), "{reason}");
    assert_eq!(fixture.status(), "M  sub\n");
    assert_eq!(fixture.messages(), ["submodule"]);
}

#[test]
fn a_stash_stays_while_only_it_has_a_submodule_s_staged_commit() {
    for committed in [false, true] {
        let fixture = Fixture::new();
        let [first, _] = submodule(&fixture);
        git(&fixture.work, &["add", "sub"]);
        fixture.write("tracked", "two\n");
        assert!(applied(&fixture.push("submodule")));
        if committed {
            git(&fixture.work, &["add", "sub"]);
            git(&fixture.work, &["commit", "-m", "second"]);
        } else {
            git(&fixture.work.join("sub"), &["checkout", &first]);
        }
        // Git can't bring back what was staged beside this.
        fixture.write("fresh", "mine\n");
        git(&fixture.work, &["add", "fresh"]);

        let stash = fixture.list().remove(0);
        let outcome = fixture.restore(&stash);
        assert_eq!(fixture.status(), "A  fresh\n M tracked\n");
        if committed {
            assert!(applied(&outcome), "{outcome:?}");
            assert!(fixture.list().is_empty());
        } else {
            let reason = partial(outcome);
            assert!(reason.contains("not what was staged"), "{reason}");
            assert_eq!(fixture.messages(), ["submodule"]);
        }
    }
}

/// With another file staged too, Git restores what was staged and says
/// nothing of the submodule.
#[test]
fn a_stash_stays_while_git_ignores_its_submodule() {
    let fixture = Fixture::new();
    submodule(&fixture);
    fixture.write(
        ".gitmodules",
        "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n",
    );
    git(&fixture.work, &["add", ".gitmodules"]);
    git(&fixture.work, &["commit", "-m", "ignored"]);
    git(&fixture.work, &["add", "--force", "sub"]);
    fixture.write("tracked", "two\n");
    git(&fixture.work, &["add", "tracked"]);
    assert!(applied(&fixture.push("submodule")));

    let stash = fixture.list().remove(0);
    let reason = partial(fixture.restore(&stash));
    assert!(reason.contains("staged for a submodule"), "{reason}");
    assert_eq!(fixture.read("tracked").as_deref(), Some("two\n"));
    assert_eq!(fixture.messages(), ["submodule"]);
}

#[test]
fn a_submodule_where_the_stash_has_a_file_is_never_lost() {
    for checked_out in [None, Some(0), Some(1)] {
        let fixture = Fixture::new();
        let commits = submodule(&fixture);
        let sub = fixture.work.join("sub");
        let aside = fixture.work.with_file_name("aside");
        fs::rename(&sub, &aside).unwrap();
        fixture.write("sub", "a file now\n");
        git(&fixture.work, &["add", "sub"]);
        assert!(applied(&fixture.push("file")));
        let stash = fixture.list().remove(0);

        let Some(at) = checked_out else {
            // Git left an empty folder for the submodule, and never lists
            // what is put there.
            fixture.write("sub/new", "only here\n");
            let reason = refused(fixture.restore(&stash));
            assert!(reason.contains("doesn't track what is in it"), "{reason}");
            assert_eq!(fixture.read("sub/new").as_deref(), Some("only here\n"));
            fs::remove_file(sub.join("new")).unwrap();
            assert!(applied(&fixture.restore(&stash)));
            assert_eq!(fixture.read("sub").as_deref(), Some("a file now\n"));
            continue;
        };
        fs::remove_dir(&sub).unwrap();
        fs::rename(&aside, &sub).unwrap();
        git(&sub, &["checkout", &commits[at]]);
        fixture.write("sub/new", "only here\n");
        let reason = refused(fixture.restore(&stash));
        assert!(reason.contains("Restoring could delete sub,"), "{reason}");
        assert_eq!(fixture.read("sub/new").as_deref(), Some("only here\n"));
        assert!(sub.join(".git").is_dir());
        assert_eq!(fixture.messages(), ["file"]);

        // Doing as it says is enough.
        fs::rename(&sub, &aside).unwrap();
        assert!(applied(&fixture.restore(&stash)));
        assert_eq!(fixture.read("sub").as_deref(), Some("a file now\n"));
        assert!(aside.join(".git").is_dir());
        assert!(fixture.list().is_empty());
    }
}

#[test]
fn a_file_written_again_with_the_same_text_is_no_change() {
    let fixture = Fixture::new();
    fixture.write("tracked", "two\n");
    assert!(applied(&fixture.push("file")));

    let tracked = fs::File::options()
        .write(true)
        .open(fixture.work.join("tracked"))
        .unwrap();
    tracked.set_modified(std::time::UNIX_EPOCH).unwrap();
    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.read("tracked").as_deref(), Some("two\n"));
    assert!(fixture.list().is_empty());
}

/// Git itself refuses only while nothing of the file is staged in the stash.
#[test]
fn what_a_filter_keeps_out_of_git_is_never_overwritten() {
    let fixture = Fixture::new();
    git(
        &fixture.work,
        &["config", "filter.strip.clean", "sed /^out/d"],
    );
    fixture.write(".gitattributes", "*.nb filter=strip\n");
    fixture.write("book.nb", "code 1\n");
    git(&fixture.work, &["add", "."]);
    git(&fixture.work, &["commit", "-m", "book"]);
    fixture.write("book.nb", "code 2\n");
    git(&fixture.work, &["add", "book.nb"]);
    assert!(applied(&fixture.push("code")));

    let output = "code 1\nout mine\n";
    fixture.write("book.nb", output);
    let stash = fixture.list().remove(0);
    let refusal = refused(fixture.restore(&stash));
    assert!(
        refusal.starts_with("You have changes to book.nb"),
        "{refusal}"
    );
    assert_eq!(fixture.read("book.nb").as_deref(), Some(output));
    assert_eq!(fixture.list().len(), 1);
}

#[test]
fn a_tracked_file_beside_another_repository_comes_back() {
    let fixture = Fixture::new();
    let folder = fixture.work.join("folder");
    fs::create_dir(&folder).unwrap();
    fixture.write("folder/file", "one\n");
    git(&fixture.work, &["add", "folder"]);
    git(&fixture.work, &["commit", "-m", "folder"]);
    git(&folder, &["init"]);
    git(&folder, &["commit", "--allow-empty", "-m", "its own"]);
    fixture.write("folder/file", "two\n");
    assert!(applied(&fixture.push("file")));

    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.read("folder/file").as_deref(), Some("two\n"));
    assert!(folder.join(".git").is_dir());
    assert!(fixture.list().is_empty());
}

#[test]
fn a_repository_beside_tracked_files_is_never_lost_with_their_folder() {
    let fixture = Fixture::new();
    let lib = fixture.work.join("lib");
    let nested = lib.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fixture.write("lib/nested/file", "one\n");
    git(&fixture.work, &["add", "lib"]);
    git(&fixture.work, &["commit", "-m", "lib"]);
    git(&nested, &["init"]);
    git(&nested, &["commit", "--allow-empty", "-m", "only here"]);

    let aside = fixture.work.with_file_name("aside");
    fs::rename(&lib, &aside).unwrap();
    fixture.write("lib", "a file now\n");
    git(&fixture.work, &["add", "--all", "lib"]);
    assert!(applied(&fixture.push("file")));
    fs::remove_dir_all(&lib).unwrap();
    fs::rename(&aside, &lib).unwrap();

    let stash = fixture.list().remove(0);
    let reason = refused(fixture.restore(&stash));
    assert!(
        reason.contains("Restoring could delete lib/nested/.git,"),
        "{reason}"
    );
    assert!(nested.join(".git").is_dir());
    assert_eq!(fixture.messages(), ["file"]);

    // Doing as it says is enough.
    fs::rename(nested.join(".git"), &aside).unwrap();
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.read("lib").as_deref(), Some("a file now\n"));
    assert!(aside.join("HEAD").is_file());
    assert!(fixture.list().is_empty());
}

#[test]
fn a_repository_beside_files_in_a_tracked_files_place_is_never_stashed_away() {
    for repository in ["tracked", "tracked/nested"] {
        let fixture = Fixture::new();
        let before = fixture.read("tracked");
        let nested = fixture.work.join(repository);
        let file = format!("{repository}/file");
        fs::remove_file(fixture.work.join("tracked")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fixture.write(&file, "staged\n");
        git(&fixture.work, &["add", "--all", "tracked"]);
        git(&nested, &["init"]);
        git(&nested, &["commit", "--allow-empty", "-m", "only here"]);

        let reason = refused(fixture.push("file"));
        assert!(
            reason.contains(&format!("Stashing could delete {repository}/.git,")),
            "{reason}"
        );
        assert!(nested.join(".git").is_dir());
        assert!(fixture.list().is_empty());

        // Doing as it says is enough.
        let aside = fixture.work.with_file_name("aside");
        fs::rename(nested.join(".git"), &aside).unwrap();
        assert!(applied(&fixture.push("file")));
        assert_eq!(fixture.read("tracked"), before);
        assert!(aside.join("HEAD").is_file());
        let stash = fixture.list().remove(0);
        assert!(applied(&fixture.restore(&stash)));
        assert_eq!(fixture.read(&file).as_deref(), Some("staged\n"));
    }
}

#[test]
fn a_repository_above_or_below_a_stashed_file_is_never_touched() {
    for (stashed, repository) in [("folder/file", "folder"), ("tracked", "tracked/nested")] {
        let fixture = Fixture::new();
        fs::create_dir(fixture.work.join("folder")).unwrap();
        fixture.write("folder/file", "one\n");
        git(&fixture.work, &["add", "folder"]);
        git(&fixture.work, &["commit", "-m", "folder"]);
        fixture.write(stashed, "two\n");
        assert!(applied(&fixture.push("file")));

        git(&fixture.work, &["rm", stashed]);
        let nested = fixture.work.join(repository);
        fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init"]);
        git(&nested, &["commit", "--allow-empty", "-m", "only here"]);
        git(&fixture.work, &["add", repository]);
        git(&fixture.work, &["commit", "-m", "repository"]);

        let stash = fixture.list().remove(0);
        let reason = refused(fixture.restore(&stash));
        assert!(
            reason.contains(&format!("Restoring could delete {repository},")),
            "{reason}"
        );
        assert_eq!(fixture.status(), "");
        assert!(nested.join(".git").is_dir());
        assert_eq!(fixture.messages(), ["file"]);
    }
}

#[test]
fn a_file_that_became_a_folder_comes_back_as_one() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.work.join("tracked")).unwrap();
    fs::create_dir(fixture.work.join("tracked")).unwrap();
    fixture.write("tracked/inside", "new\n");
    // Git couldn't bring back what it doesn't track there.
    let reason = refused(fixture.push("folder"));
    assert!(reason.contains("tracked"), "{reason}");
    assert!(fixture.list().is_empty());

    git(&fixture.work, &["add", "--all"]);
    assert!(applied(&fixture.push("folder")));
    assert_eq!(fixture.read("tracked").as_deref(), Some("one\n"));

    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.read("tracked/inside").as_deref(), Some("new\n"));
}

#[test]
fn files_in_a_tracked_file_s_place_are_never_lost() {
    for name in ["tracked/ignored", "tracked/ignored/file", "tracked/new"] {
        let fixture = Fixture::new();
        fixture.write(".git/info/exclude", "ignored\n");
        fs::remove_file(fixture.work.join("tracked")).unwrap();
        fs::create_dir_all(fixture.work.join(name).parent().unwrap()).unwrap();
        fixture.write(name, "only here\n");

        let reason = refused(fixture.push("folder"));
        assert!(reason.starts_with(name), "{reason}");
        assert_eq!(fixture.read(name).as_deref(), Some("only here\n"));
        assert!(fixture.list().is_empty());
    }
}

#[test]
fn a_repository_in_a_tracked_file_s_place_is_never_lost() {
    for (name, staged) in [
        ("tracked", false),
        ("tracked/nested", false),
        ("tracked/nested", true),
    ] {
        let fixture = Fixture::new();
        let nested = fixture.work.join(name);
        fs::remove_file(fixture.work.join("tracked")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init"]);
        git(&nested, &["commit", "--allow-empty", "-m", "only here"]);
        if staged {
            git(&fixture.work, &["add", name]);
        }

        let reason = refused(fixture.push("repository"));
        assert!(reason.contains("a Git repository of its own"), "{reason}");
        assert!(reason.contains(name), "{reason}");
        assert!(nested.join(".git").is_dir());
        assert!(fixture.list().is_empty());
    }
}

#[test]
fn an_ignored_file_in_a_folder_s_place_is_never_lost() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.work.join("d/s")).unwrap();
    fixture.write("d/s/a", "tracked\n");
    git(&fixture.work, &["add", "d"]);
    git(&fixture.work, &["commit", "-m", "folder"]);
    fixture.write(".git/info/exclude", "s\n");
    fs::remove_dir_all(fixture.work.join("d/s")).unwrap();
    fixture.write("d/s", "only here\n");

    let reason = refused(fixture.push("file"));
    assert!(reason.contains("d/s"), "{reason}");
    assert_eq!(fixture.read("d/s").as_deref(), Some("only here\n"));
    assert!(fixture.list().is_empty());
}

#[test]
fn a_folder_that_became_a_file_comes_back_as_one() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.work.join("d")).unwrap();
    fixture.write("d/a", "tracked\n");
    git(&fixture.work, &["add", "d"]);
    git(&fixture.work, &["commit", "-m", "folder"]);
    fs::remove_dir_all(fixture.work.join("d")).unwrap();
    fixture.write("d", "new\n");

    assert!(applied(&fixture.push("file")));
    assert_eq!(fixture.read("d/a").as_deref(), Some("tracked\n"));
    let stash = fixture.list().remove(0);
    assert!(applied(&fixture.restore(&stash)));
    assert_eq!(fixture.read("d").as_deref(), Some("new\n"));
}

#[test]
fn ignored_files_in_the_stash_s_way_are_never_lost() {
    // An ignored folder where the stash has a file, and the other way around.
    for (stashed, ignored) in [("x", "x/p"), ("n/new", "n")] {
        let fixture = Fixture::new();
        let write = |name: &str, content: &str| {
            fs::create_dir_all(fixture.work.join(name).parent().unwrap()).unwrap();
            fixture.write(name, content);
        };
        write(stashed, "stashed\n");
        git(&fixture.work, &["add", stashed]);
        assert!(applied(&fixture.push("mine")));
        if stashed.contains('/') {
            // Git may leave the folder it emptied.
            let _ = fs::remove_dir(fixture.work.join("n"));
        }
        fixture.write(".git/info/exclude", &format!("{ignored}\n"));
        write(ignored, "only here\n");

        let stash = fixture.list().remove(0);
        let reason = refused(fixture.restore(&stash));
        // A folder Git tracks nothing in is named as a whole.
        assert!(
            reason.starts_with(ignored.split('/').next().unwrap()),
            "{reason}"
        );
        assert_eq!(fixture.read(ignored).as_deref(), Some("only here\n"));
        assert_eq!(fixture.messages(), ["mine"]);
    }
}

#[test]
fn a_file_git_was_told_to_forget_comes_back_and_its_stash_stays() {
    let fixture = Fixture::new();
    git(&fixture.work, &["rm", "--cached", "tracked"]);
    fixture.write("tracked", "forgotten\n");
    assert!(applied(&fixture.push("forgotten")));

    let stash = fixture.list().remove(0);
    partial(fixture.restore(&stash));
    assert_eq!(fixture.read("tracked").as_deref(), Some("forgotten\n"));
    assert_eq!(fixture.messages(), ["forgotten"]);
}

#[test]
fn a_message_reads_the_same_whatever_encoding_the_log_has() {
    let fixture = Fixture::new();
    git(
        &fixture.work,
        &["config", "i18n.logOutputEncoding", "ISO-8859-1"],
    );
    fixture.write("tracked", "two\n");
    assert!(applied(&fixture.push("é.md")));
    assert_eq!(fixture.messages(), ["é.md"]);
}

#[test]
fn changes_git_was_told_to_ignore_are_never_lost() {
    let fixture = Fixture::new();
    git(
        &fixture.work,
        &["update-index", "--assume-unchanged", "tracked"],
    );
    fixture.write("tracked", "only here\n");
    fixture.write("untracked", "new\n");

    let reason = refused(fixture.push("everything"));
    assert!(reason.contains("tracked"), "{reason}");
    assert_eq!(fixture.read("tracked").as_deref(), Some("only here\n"));
    assert!(fixture.list().is_empty());
}

#[test]
fn a_message_is_found_however_git_lists_it() {
    let fixture = Fixture::new();
    fixture.write("tracked", "two\n");
    assert!(applied(&fixture.push("two  spaces.md")));
    assert_eq!(fixture.list().len(), 1);
}

#[test]
fn git_says_which_stash_it_dropped() {
    let oid = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(
        dropped(format!("Dropped stash@{{1}} ({oid})\n").as_bytes()),
        Some(Oid::parse(oid).unwrap())
    );
    assert_eq!(dropped(b""), None);
    assert_eq!(dropped(b"Dropped stash@{1}\n"), None);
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

#[test]
fn stashes_list_reports_parent_and_untracked_commits() {
    let fixture = Fixture::new();
    fixture.write("tracked", "modified\n");
    fixture.write("new-file.txt", "hello\n");
    assert!(applied(&fixture.push("with untracked")));
    let stashes = fixture.list();
    assert_eq!(stashes.len(), 1);
    assert!(
        stashes[0].parent.is_some(),
        "stash must report its base commit parent"
    );
    assert!(
        stashes[0].untracked.is_some(),
        "stash with untracked file must report its untracked root commit"
    );
}
