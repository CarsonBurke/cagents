use super::*;
use std::path::PathBuf;

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(directory)
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A repository with a linked worktree on `topic`, which has one commit.
struct Fixture {
    _root: tempfile::TempDir,
    repository: PathBuf,
    worktree: PathBuf,
    private: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let (repository, worktree) = (base.join("repository"), base.join("worktree"));
        git(&base, &["init", "-q", "-b", "main", "repository"]);
        let fixture = Self {
            _root: root,
            private: repository.join(".git/worktrees/worktree"),
            repository,
            worktree,
        };
        fixture.commit_in(&fixture.repository, "base");
        git(
            &fixture.repository,
            &["worktree", "add", "-q", "-b", "topic", "../worktree"],
        );
        fixture.commit("work");
        fixture
    }

    fn commit_in(&self, directory: &Path, message: &str) -> String {
        git(directory, &["commit", "-q", "--allow-empty", "-m", message]);
        git(directory, &["rev-parse", "HEAD"])
    }

    fn commit(&self, message: &str) -> String {
        self.commit_in(&self.worktree, message)
    }

    fn held(&self) -> Result<(), String> {
        ensure_held(&self.worktree, &CancellationToken::new())
    }

    fn stays(&self, why: &str) {
        let error = self.held().unwrap_err();
        assert!(error.contains(why), "{error}");
    }

    fn log(&self) -> PathBuf {
        self.private.join("logs/HEAD")
    }
}

const NOWHERE: &str = "is on no branch or tag";

#[test]
fn a_commit_made_on_no_branch_keeps_the_worktree_until_something_holds_it() {
    let fixture = Fixture::new();
    assert_eq!(fixture.held(), Ok(()));
    git(&fixture.worktree, &["switch", "-q", "--detach"]);
    let idea = fixture.commit("idea");
    git(&fixture.worktree, &["switch", "-q", "topic"]);
    fixture.stays(NOWHERE);
    fixture.stays(&idea[..12]);
    // A remote's branch may go with the next fetch.
    git(
        &fixture.repository,
        &["update-ref", "refs/remotes/origin/idea", &idea],
    );
    fixture.stays(NOWHERE);
    git(&fixture.repository, &["tag", "idea", &idea]);
    assert_eq!(fixture.held(), Ok(()));
    git(&fixture.repository, &["tag", "-d", "idea"]);
    git(
        &fixture.repository,
        &["update-ref", "refs/remotes/origin/main", &idea],
    );
    assert_eq!(fixture.held(), Ok(()));
}

#[test]
fn an_amended_or_reset_commit_keeps_the_worktree() {
    let fixture = Fixture::new();
    git(
        &fixture.worktree,
        &["commit", "-q", "--amend", "--allow-empty", "-m", "reworded"],
    );
    fixture.stays(NOWHERE);

    let fixture = Fixture::new();
    git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
    fixture.stays(NOWHERE);
}

#[test]
fn a_commit_that_only_orig_head_or_rebase_head_names_keeps_the_worktree() {
    let fixture = Fixture::new();
    let elsewhere = git(
        &fixture.repository,
        &["commit-tree", "-m", "elsewhere", "HEAD^{tree}"],
    );
    for name in ["ORIG_HEAD", "REBASE_HEAD"] {
        let named = fixture.private.join(name);
        fs::write(&named, format!("{elsewhere}\n")).unwrap();
        fixture.stays(NOWHERE);
        fs::write(&named, "").unwrap();
        fixture.stays(&format!("{name} can't be read"));
        fs::remove_file(&named).unwrap();
        assert_eq!(fixture.held(), Ok(()));
    }
}

#[test]
fn a_file_nobody_knows_in_its_git_directory_keeps_the_worktree() {
    let fixture = Fixture::new();
    let write = |name: &str| {
        let file = fixture.private.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        file
    };
    // What Git and cagents leave there, and the lock the removal holds.
    for name in [
        "AUTO_MERGE",
        "COMMIT_EDITMSG",
        "FETCH_HEAD",
        "HEAD.lock",
        "MERGE_MODE",
        "MERGE_MSG",
        "MERGE_RR",
        "SQUASH_MSG",
        "cagents-offload-digests",
        "info/sparse-checkout",
    ] {
        write(name);
    }
    fs::create_dir_all(fixture.private.join("refs/bisect")).unwrap();
    assert_eq!(fixture.held(), Ok(()));
    for name in [
        "NOTES_MERGE_PARTIAL",
        "SAVED_HEAD",
        "index.lock",
        "info/notes.md",
        "logs/refs/worktree/mark",
        "notes.md",
        "refs/worktree/mark",
    ] {
        let file = write(name);
        fixture.stays(&format!("{name} in Git's directory for it"));
        fs::remove_file(file).unwrap();
        assert_eq!(fixture.held(), Ok(()), "{name}");
    }
    // Nor is a folder what its name says.
    fs::remove_file(fixture.private.join("MERGE_MSG")).unwrap();
    write("MERGE_MSG/notes.md");
    fixture.stays("MERGE_MSG in Git's directory for it");
}

/// Its folder stays once the discards in it are settled, and would otherwise
/// keep the worktree for good.
#[test]
fn only_a_discard_folder_without_use_keeps_no_worktree() {
    use std::time::{Duration, SystemTime};
    let fixture = Fixture::new();
    let store = discards::leave(&fixture.private, &fixture.worktree, "one");
    let batch = store.join("discard-one");
    fixture.stays("it keeps 1 discarded file for Undo");
    let dismissed = batch.join("dismissed");
    fs::write(&dismissed, "").unwrap();
    assert_eq!(fixture.held(), Ok(()));
    fs::remove_file(&dismissed).unwrap();
    fixture.stays("it keeps 1 discarded file for Undo");

    let expire = || {
        let ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        let folder = fs::File::open(&batch).unwrap();
        folder.set_modified(ago).unwrap();
    };
    expire();
    assert_eq!(fixture.held(), Ok(()));

    let name = store.file_name().unwrap().to_str().unwrap();
    let unknown = format!("{name} in Git's directory for it");
    // An undo set it aside, and may have the only copy.
    fs::write(batch.join("replaced-0"), "newer").unwrap();
    expire();
    fixture.stays(&unknown);
    fs::remove_file(batch.join("replaced-0")).unwrap();
    let paths = batch.join("original-paths");
    let whole = fs::read(&paths).unwrap();
    fs::write(&paths, "cut").unwrap();
    fixture.stays("can't be read");
    // Of a checkout that was elsewhere.
    fs::write(&paths, "cagents-discard-v1 0 0\0/elsewhere\0draft\0").unwrap();
    fixture.stays(&unknown);
    fs::write(&paths, whole).unwrap();
    expire();
    assert_eq!(fixture.held(), Ok(()));

    fs::remove_dir_all(&batch).unwrap();
    assert!(store.join("lock").exists());
    assert_eq!(fixture.held(), Ok(()));
    fs::write(store.join("notes.md"), "").unwrap();
    fixture.stays(&unknown);
    fs::remove_file(store.join("notes.md")).unwrap();
    // Another user's.
    fs::rename(&store, fixture.private.join(".cagents-discard-4000000000")).unwrap();
    fixture.stays(".cagents-discard-4000000000 in Git's directory for it");
}

#[test]
fn a_split_index_and_a_file_monitor_keep_no_worktree_but_what_looks_like_them_does() {
    let fixture = Fixture::new();
    git(&fixture.repository, &["config", "core.splitIndex", "true"]);
    fs::write(fixture.worktree.join("file"), "content\n").unwrap();
    git(&fixture.worktree, &["add", "file"]);
    git(&fixture.worktree, &["update-index", "--split-index"]);
    fixture.commit("a file");
    let shared = fs::read_dir(&fixture.private)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.starts_with("sharedindex."))
        .unwrap();
    // Bound where its path is short enough for any system.
    let short = fixture.repository.with_file_name("s");
    let _listener = std::os::unix::net::UnixListener::bind(&short).unwrap();
    let socket = fixture.private.join("fsmonitor--daemon.ipc");
    fs::rename(&short, &socket).unwrap();
    let cookies = fixture.private.join("fsmonitor--daemon/cookies");
    fs::create_dir_all(&cookies).unwrap();
    assert_eq!(fixture.held(), Ok(()));

    for name in [
        "sharedindex.bak",
        "sharedindex.",
        &shared[..shared.len() - 1],
        &format!("{shared}.bak"),
        &format!("info/{shared}"),
        "fsmonitor--daemon/notes.md",
        "fsmonitor--daemon/cookies/notes.md",
    ] {
        let file = fixture.private.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        fixture.stays(&format!("{name} in Git's directory for it"));
        fs::remove_file(file).unwrap();
        assert_eq!(fixture.held(), Ok(()), "{name}");
    }
    fs::rename(&socket, fixture.private.join("other.ipc")).unwrap();
    fixture.stays("other.ipc in Git's directory for it");
    fs::remove_file(fixture.private.join("other.ipc")).unwrap();
    fs::write(&socket, "a person's\n").unwrap();
    fixture.stays("fsmonitor--daemon.ipc in Git's directory for it");
}

#[test]
fn a_setting_or_an_operation_of_its_own_keeps_the_worktree() {
    let fixture = Fixture::new();
    let settings = fixture.private.join("config.worktree");
    fs::write(&settings, "[core]\n\tsparseCheckout = true\n").unwrap();
    assert_eq!(fixture.held(), Ok(()));
    fs::write(&settings, "[user]\n\tname = Somebody\n").unwrap();
    fixture.stays("the setting user.name");
    fs::remove_file(&settings).unwrap();
    fs::write(fixture.private.join("MERGE_HEAD"), "").unwrap();
    fixture.stays("a merge is in progress");
}

#[test]
fn changes_that_a_merge_set_aside_keep_the_worktree() {
    let fixture = Fixture::new();
    let changes = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    fs::write(
        fixture.private.join("MERGE_AUTOSTASH"),
        format!("{changes}\n"),
    )
    .unwrap();
    fixture.stays("changes that a merge set aside");
}

#[test]
fn an_incomplete_log_keeps_the_worktree() {
    let fixture = Fixture::new();
    let whole = fs::read_to_string(fixture.log()).unwrap();
    let write = |log: &str| fs::write(fixture.log(), log).unwrap();
    let incomplete = "is incomplete";
    write("");
    fixture.stays(incomplete);
    write(whole.trim_end());
    fixture.stays(incomplete);
    write(&format!("{whole}\0\0\0\n"));
    fixture.stays(incomplete);
    // Expired from its start.
    write(whole.split_once('\n').unwrap().1);
    fixture.stays(incomplete);
    // One line is missing in between.
    write(&whole);
    fixture.commit("more");
    let longer = fs::read_to_string(fixture.log()).unwrap();
    let mut lines: Vec<_> = longer.lines().collect();
    lines.remove(lines.len() - 2);
    write(&format!("{}\n", lines.join("\n")));
    fixture.stays(incomplete);
    // The end is missing, so it was elsewhere since.
    write(&whole);
    fixture.stays("doesn't end at its commit");
    write(&longer);
    assert_eq!(fixture.held(), Ok(()));
    fs::remove_file(fixture.log()).unwrap();
    fixture.stays("can't be read");
}

#[test]
fn a_commit_git_no_longer_has_keeps_the_worktree() {
    let fixture = Fixture::new();
    let gone = "1".repeat(40);
    fs::write(fixture.private.join("ORIG_HEAD"), format!("{gone}\n")).unwrap();
    fixture.stays("its commits can't be read");
}

#[test]
fn a_renamed_branch_leaves_the_log_whole() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["branch", "-m", "renamed"]);
    fixture.commit("more");
    assert_eq!(fixture.held(), Ok(()));
}
