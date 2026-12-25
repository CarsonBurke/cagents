use super::*;
use crate::process::{CancellationToken, DEFAULT_STDERR_LIMIT};
use crate::repository::{MAX_FILE_INVENTORY_OUTPUT_BYTES, RecordedWork, RepositoryService};
use crate::worktree_content::{FINISHED_REFS, Operation, SNAPSHOT_REFS};
use std::path::Path;
use std::time::Duration;

fn command(directory: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command
        // Detached auto-maintenance would race the object-store assertions.
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-C",
        ])
        .arg(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@localhost")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@localhost");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        command.env_remove(name);
    }
    command
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = command(directory).args(arguments).output().unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

/// A repository on `main` with `a.txt`, `d/c.txt` and `e/x.txt`, and a linked
/// worktree `wt` on `feature` at the same commit.
struct Fixture {
    _root: tempfile::TempDir,
    repository: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::build("repository", &[])
    }

    fn with_init(options: &[&str]) -> Self {
        Self::build("repository", options)
    }

    fn build(name: &str, options: &[&str]) -> Self {
        Self::with_base(name, options, |repository| {
            write(repository, "a.txt", "a\n");
            write(repository, "d/c.txt", "c\n");
            write(repository, "e/x.txt", "x\n");
            commit(repository, "base");
        })
    }

    fn with_base(name: &str, options: &[&str], create_base: impl FnOnce(&Path)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let repository = base.join(name);
        let mut init = vec!["init", "-q", "-b", "main"];
        init.extend_from_slice(options);
        init.push(repository.to_str().unwrap());
        git(&base, &init);
        create_base(&repository);
        let worktree = base.join("wt");
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        Self {
            _root: root,
            repository,
            worktree,
        }
    }

    fn request(&self) -> Request {
        Request {
            path: self.worktree.clone(),
            targets: Vec::new(),
            merged_head: None,
        }
    }

    fn inspect(&self) -> Inspection {
        self.inspect_with(&self.request())
    }

    fn inspect_with(&self, request: &Request) -> Inspection {
        inspect(request, &CancellationToken::new()).unwrap()
    }

    fn admin(&self) -> PathBuf {
        PathBuf::from(git(&self.worktree, &["rev-parse", "--absolute-git-dir"]))
    }

    /// Makes a commit without changes and names it.
    fn empty_commit(&self, message: &str) -> String {
        let arguments = ["commit", "-q", "--allow-empty", "-m", message];
        git(&self.worktree, &arguments);
        self.head()
    }

    fn abandoned(&self, stays: bool) -> Result<Vec<String>, String> {
        let common = self.repository.join(".git");
        let cancellation = CancellationToken::new();
        abandoned(&self.worktree, &common, &self.admin(), stays, &cancellation)
            .map_err(|error| error.to_string())
    }

    fn head(&self) -> String {
        git(&self.worktree, &["rev-parse", "HEAD"])
    }

    /// Lands everything `feature` adds onto `main` as one squash commit.
    fn squash(&self) {
        git(&self.repository, &["merge", "-q", "--squash", "feature"]);
        git(&self.repository, &["commit", "-q", "-m", "squash feature"]);
    }
}

fn write(directory: &Path, path: &str, content: &str) {
    let path = directory.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn commit(directory: &Path, message: &str) {
    git(directory, &["add", "-A"]);
    git(directory, &["commit", "-q", "-m", message]);
}

fn blocker(inspection: &Inspection) -> &Blocker {
    match &inspection.verdict {
        Verdict::Blocked(blocker) => blocker,
        verdict => panic!("expected a refusal, got {verdict:?}"),
    }
}

const UNSAVED: Verdict = Verdict::Unsaved {
    uncommitted: true,
    unreachable: false,
    beyond_snapshot: false,
};
const DISCARD_ONLY: Verdict = Verdict::Unsaved {
    uncommitted: true,
    unreachable: false,
    beyond_snapshot: true,
};

#[test]
fn a_squash_merged_branch_is_landed() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "feature.txt", "one\n");
    commit(&fixture.worktree, "one");
    write(&fixture.worktree, "a.txt", "a2\n");
    commit(&fixture.worktree, "two");
    fixture.squash();

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::Landed);
    assert_eq!(inspection.landed_in.as_deref(), Some("refs/heads/main"));
    assert_eq!(inspection.branch.as_deref(), Some("feature"));
    assert_eq!(inspection.head, Some(fixture.head()));
    assert!(inspection.token.is_some());
}

#[test]
fn a_rebase_merged_branch_is_landed() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "feature.txt", "one\n");
    commit(&fixture.worktree, "one");
    write(&fixture.worktree, "a.txt", "a2\n");
    commit(&fixture.worktree, "two");
    write(&fixture.repository, "main.txt", "main\n");
    commit(&fixture.repository, "main moves on");
    git(&fixture.repository, &["cherry-pick", "main..feature"]);

    assert_eq!(fixture.inspect().verdict, Verdict::Landed);
}

#[test]
fn a_merged_then_reverted_branch_is_landed_by_ancestry() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "feature.txt", "one\n");
    commit(&fixture.worktree, "one");
    write(&fixture.repository, "main.txt", "main\n");
    commit(&fixture.repository, "main moves on");
    git(
        &fixture.repository,
        &["merge", "-q", "--no-ff", "-m", "merge", "feature"],
    );
    git(
        &fixture.repository,
        &["revert", "--no-edit", "-m", "1", "HEAD"],
    );

    // The commits stay in the target's history, where a revert can be undone.
    assert_eq!(fixture.inspect().verdict, Verdict::Landed);
}

#[test]
fn a_reverted_squash_keeps_the_commits() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "feature.txt", "one\n");
    commit(&fixture.worktree, "one");
    fixture.squash();
    git(&fixture.repository, &["revert", "--no-edit", "HEAD"]);

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::CommitsKept);
    assert_eq!(inspection.landed_in, None);
}

#[test]
fn a_squash_rewritten_since_on_the_target_is_not_proven() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "one");
    fixture.squash();
    write(&fixture.repository, "a.txt", "rewritten\n");
    commit(&fixture.repository, "rewrite");

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn a_partly_landed_branch_keeps_the_commits() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    let first = fixture.head();
    write(&fixture.worktree, "two.txt", "two\n");
    commit(&fixture.worktree, "two");
    git(&fixture.repository, &["cherry-pick", &first]);

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn a_clean_unlanded_branch_keeps_the_commits() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::CommitsKept);
    assert_eq!((inspection.staged, inspection.modified), (0, 0));
}

#[test]
fn uncommitted_changes_already_on_the_target_are_landed() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    fixture.squash();
    write(&fixture.repository, "later.txt", "later\n");
    write(&fixture.repository, "a.txt", "a2\n");
    commit(&fixture.repository, "later");
    write(&fixture.worktree, "later.txt", "later\n");
    write(&fixture.worktree, "a.txt", "a2\n");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::Landed);
    assert_eq!((inspection.modified, inspection.untracked), (1, 1));
}

#[test]
fn uncommitted_changes_missing_from_the_target_are_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    fixture.squash();
    write(&fixture.worktree, "a.txt", "edited\n");
    git(&fixture.worktree, &["add", "a.txt"]);
    write(&fixture.worktree, "d/c.txt", "edited\n");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    assert_eq!((inspection.staged, inspection.modified), (1, 1));
}

#[test]
fn undoing_a_landed_commit_in_the_worktree_is_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "a2\n");
    commit(&fixture.worktree, "change");
    fixture.squash();
    // The target has the change; the worktree's edit undoes it.
    write(&fixture.worktree, "a.txt", "a\n");

    assert_eq!(fixture.inspect().verdict, UNSAVED);
}

#[test]
fn a_worktree_with_no_tracked_files_still_detects_untracked_work() {
    let fixture = Fixture::with_base("repository", &[], |repository| {
        git(
            repository,
            &["commit", "-q", "--allow-empty", "-m", "empty"],
        );
    });

    let clean = fixture.inspect();
    assert_eq!(clean.verdict, Verdict::Landed);
    assert_eq!((clean.staged, clean.modified, clean.untracked), (0, 0, 0));
    assert!(clean.token.is_some());

    write(&fixture.worktree, "notes/new.txt", "twelve bytes");
    let dirty = fixture.inspect();
    assert_eq!(dirty.verdict, UNSAVED);
    assert_eq!((dirty.staged, dirty.modified, dirty.untracked), (0, 0, 1));
    assert_eq!(dirty.untracked_bytes, 12);
    assert_ne!(dirty.token, clean.token);
}

#[test]
fn untracked_files_are_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "notes/new.txt", "twelve bytes");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    assert_eq!(inspection.untracked, 1);
    assert_eq!(inspection.untracked_bytes, 12);
}

#[test]
fn ignored_files_are_listed_and_bound_by_the_token() {
    let fixture = Fixture::new();
    write(&fixture.repository, ".gitignore", "*.log\nbuild/\n");
    commit(&fixture.repository, "ignore");
    git(&fixture.worktree, &["merge", "-q", "--ff-only", "main"]);
    write(&fixture.worktree, "build/out/x.o", "x");
    write(&fixture.worktree, "a.log", "log");

    let first = fixture.inspect();
    assert_eq!(first.verdict, Verdict::Landed);
    assert_eq!(first.ignored_total, 2);
    assert!(first.ignored.contains(&IgnoredEntry {
        path: "a.log".into(),
        directory: false
    }));
    assert!(first.ignored.contains(&IgnoredEntry {
        path: "build/".into(),
        directory: true
    }));

    write(&fixture.worktree, "b.log", "log");
    let second = fixture.inspect();
    assert_eq!(second.verdict, Verdict::Landed);
    assert_ne!(first.token, second.token);
}

/// What `--landed` finds in a worktree that a person may have made.
fn made(fixture: &Fixture) -> Vec<String> {
    let found = fixture.inspect();
    assert_eq!(found.verdict, Verdict::Landed);
    let disposable = crate::repository::default_disposable_ignored_directories();
    let (made, unlisted) =
        crate::repository::ignored_beyond(&disposable, &found.ignored, found.ignored_total);
    assert_eq!(unlisted, 0);
    made.into_iter().map(str::to_owned).collect()
}

/// A fixture whose worktree and `main` both have `files`, added whatever is
/// ignored.
fn with_tracked(files: &[(&str, &str)]) -> Fixture {
    let fixture = Fixture::new();
    for (path, content) in files {
        write(&fixture.repository, path, content);
        git(&fixture.repository, &["add", "--force", path]);
    }
    commit(&fixture.repository, "tracked");
    git(&fixture.worktree, &["merge", "-q", "--ff-only", "main"]);
    fixture
}

#[test]
fn what_tools_make_again_is_not_a_persons() {
    let fixture = with_tracked(&[(".gitignore", "*.pyc\ntarget/\n")]);
    let worktree = &fixture.worktree;
    write(worktree, "target/debug/output", "made");
    write(worktree, ".venv/.gitignore", "# Made by venv\r\n*\r\n");
    write(worktree, ".venv/bin/python", "made");
    write(worktree, ".venv/pyvenv.cfg", "made");
    // More than an inspection lists.
    for index in 0..LISTED {
        write(worktree, &format!("tools/__pycache__/{index}.pyc"), "made");
    }
    assert_eq!(made(&fixture), Vec::<String>::new());
    // What changes in them is still another state of the worktree.
    let before = fixture.inspect().token;
    write(worktree, ".venv/added", "mine");
    assert_ne!(before, fixture.inspect().token);

    write(worktree, "tools/kept.pyc", "mine");
    write(worktree, "tools/__pycache__/deep/kept.pyc", "mine");
    assert_eq!(
        made(&fixture),
        ["tools/__pycache__/deep/kept.pyc", "tools/kept.pyc"]
    );
}

/// A fixture whose main checkout and worktree both have the ignored `files`,
/// as setup copies them.
fn with_copies(files: &[&str]) -> Fixture {
    let fixture = with_tracked(&[(".gitignore", ".env\n*.pem\nsecrets/\n")]);
    for checkout in [&fixture.repository, &fixture.worktree] {
        for file in files {
            write(checkout, file, "copied");
        }
    }
    fixture
}

#[test]
fn an_unchanged_copy_of_the_main_checkouts_file_is_nothing_to_lose() {
    let fixture = with_copies(&[
        ".env",
        "config/a.pem",
        "config/deep/b.pem",
        "secrets/a/key",
        "secrets/other",
    ]);
    let copies = fixture.inspect();
    assert_eq!((copies.ignored, copies.ignored_total), (Vec::new(), 0));

    // A person's own files beside them stay, and so do the folders around.
    write(&fixture.worktree, ".env", "edited");
    write(&fixture.worktree, "config/deep/mine.pem", "mine");
    assert_eq!(made(&fixture), [".env", "config/deep/mine.pem"]);
    write(&fixture.worktree, "secrets/a/mine", "mine");
    assert_eq!(made(&fixture), [".env", "config/deep/mine.pem", "secrets/"]);
}

#[test]
fn a_copy_that_differs_once_judged_is_another_state_of_the_worktree() {
    let fixture = with_copies(&[".env", "secrets/key"]);
    let judged = fixture.inspect().token;
    assert_eq!(judged, fixture.inspect().token);
    // The worktree itself is as it was, but its copy is now the only one.
    write(&fixture.repository, ".env", "edited");
    assert_ne!(judged, fixture.inspect().token);
    write(&fixture.repository, ".env", "copied");
    assert_eq!(judged, fixture.inspect().token);
    write(&fixture.worktree, "secrets/key", "edited");
    assert_ne!(judged, fixture.inspect().token);
}

#[test]
fn what_is_no_plain_unchanged_copy_is_a_persons() {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{PermissionsExt, symlink},
    };
    let set_mode = |path: PathBuf, mode| {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    };
    // Each gets the main checkout and the worktree.
    type Change<'a> = &'a dyn Fn(&Path, &Path);
    let changes: [(&str, Change); 9] = [
        ("edited here", &|_, worktree| {
            write(worktree, "config/a.pem", "edited");
        }),
        ("edited there", &|main, _| {
            write(main, "config/a.pem", "edited");
        }),
        ("missing there", &|main, _| {
            fs::remove_file(main.join("config/a.pem")).unwrap();
        }),
        ("a link here", &|main, worktree| {
            fs::remove_file(worktree.join("config/a.pem")).unwrap();
            symlink(main.join("config/a.pem"), worktree.join("config/a.pem")).unwrap();
        }),
        ("a link there", &|main, _| {
            fs::rename(main.join("config/a.pem"), main.join("config/b.pem")).unwrap();
            symlink("b.pem", main.join("config/a.pem")).unwrap();
        }),
        ("behind a link there", &|main, _| {
            fs::rename(main.join("config"), main.join("elsewhere")).unwrap();
            symlink("elsewhere", main.join("config")).unwrap();
        }),
        ("the same file", &|main, worktree| {
            fs::remove_file(worktree.join("config/a.pem")).unwrap();
            fs::hard_link(main.join("config/a.pem"), worktree.join("config/a.pem")).unwrap();
        }),
        ("executable here", &|_, worktree| {
            set_mode(worktree.join("config/a.pem"), 0o755);
        }),
        ("in another checkout there", &|main, _| {
            write(main, "config/.git", "gitdir: /elsewhere\n");
        }),
    ];
    for (name, change) in changes {
        let fixture = with_copies(&["config/a.pem"]);
        change(&fixture.repository, &fixture.worktree);
        assert_eq!(made(&fixture), ["config/a.pem"], "{name}");
    }

    // Root reads any file.
    if unsafe { libc::geteuid() } != 0 {
        let fixture = with_copies(&["config/a.pem"]);
        for checkout in [&fixture.repository, &fixture.worktree] {
            set_mode(checkout.join("config/a.pem"), 0o000);
            assert_eq!(made(&fixture), ["config/a.pem"]);
            set_mode(checkout.join("config/a.pem"), 0o644);
        }
    }
}

#[test]
fn copies_past_what_one_look_compares_are_a_persons() {
    let fixture = with_copies(&[]);
    for checkout in [&fixture.repository, &fixture.worktree] {
        for name in ["a.pem", "b.pem"] {
            let file = std::fs::File::create(checkout.join(name)).unwrap();
            file.set_len(9 << 20).unwrap();
        }
    }
    assert_eq!(made(&fixture), ["b.pem"]);
}

#[test]
fn without_a_main_checkout_nothing_is_a_copy() {
    let fixture = with_copies(&[]);
    let base = fixture.repository.parent().unwrap();
    let bare = base.join("bare.git");
    let from = fixture.repository.to_str().unwrap();
    git(
        base,
        &["clone", "-q", "--bare", from, bare.to_str().unwrap()],
    );
    // Here Git names the Git directory where the main checkout should be.
    let separate = base.join("separate.git");
    let checkout = base.join("checkout");
    let option = format!("--separate-git-dir={}", separate.display());
    git(
        base,
        &["clone", "-q", &option, from, checkout.to_str().unwrap()],
    );
    write(&checkout, ".env", "copied");
    for repository in [&bare, &separate] {
        let worktree = repository.with_extension("wt");
        git(
            repository,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
            ],
        );
        for directory in [repository, &worktree] {
            write(directory, ".env", "copied");
        }
        let request = Request {
            path: worktree,
            targets: Vec::new(),
            merged_head: None,
        };
        let found = inspect(&request, &CancellationToken::new()).unwrap();
        assert_eq!(found.ignored_total, 1, "{found:?}");
    }
}

/// Each is a folder a build folder's name, or patterns alone, would call
/// disposable, with a file in it that nothing makes again.
#[test]
fn an_ignored_file_nothing_makes_again_is_always_named() {
    // Only the file is ignored.
    let fixture = with_tracked(&[(".gitignore", ".env\n")]);
    write(&fixture.worktree, "build/.env", "mine");
    assert_eq!(made(&fixture), ["build/.env"]);

    // A list of what is not ignored, around a tracked source folder and
    // around a new one.
    let fixture = with_tracked(&[
        (".gitignore", "*\n!*/\n!*.py\n!.gitignore\n"),
        ("src/build/m.py", "tracked"),
    ]);
    write(&fixture.worktree, "src/build/.env", "mine");
    write(&fixture.worktree, "build/notes.txt", "mine");
    assert_eq!(made(&fixture), ["build/notes.txt", "src/build/.env"]);

    // An ignored folder with a file that was added by force.
    let fixture = with_tracked(&[(".gitignore", "build/\n"), ("build/Dockerfile", "tracked")]);
    write(&fixture.worktree, "build/.env", "mine");
    assert_eq!(made(&fixture), ["build/.env"]);

    // An ignored folder of the person's own, though what is in it is named
    // like a build folder, and one that is empty so far.
    let fixture = with_tracked(&[(".gitignore", "scratch/\ntmp/\n")]);
    write(&fixture.worktree, "scratch/build/plan.md", "mine");
    std::fs::create_dir(fixture.worktree.join("tmp")).unwrap();
    assert_eq!(made(&fixture), ["scratch/", "tmp/"]);

    // A folder that ignores itself, but isn't one tools make.
    let fixture = with_tracked(&[(".gitignore", "target/\n")]);
    write(&fixture.worktree, "private/.gitignore", "*\n");
    write(&fixture.worktree, "private/plan.md", "mine");
    // One whose own list leaves something out.
    write(&fixture.worktree, ".venv/.gitignore", "*\n!kept/\n");
    write(&fixture.worktree, ".venv/bin/python", "made");
    let found = made(&fixture);
    assert!(found.contains(&"private/".to_owned()), "{found:?}");
    assert!(found.contains(&".venv/.gitignore".to_owned()), "{found:?}");

    // One whose own list, for the tab, isn't the one tools write.
    let fixture = with_tracked(&[(".gitignore", ".env\n.gitignore\n")]);
    write(&fixture.worktree, "build/.gitignore", "*\t\n");
    write(&fixture.worktree, "build/.env", "mine");
    let found = made(&fixture);
    assert!(found.contains(&"build/.env".to_owned()), "{found:?}");
}

#[cfg(target_os = "linux")] // APFS refuses names that aren't text.
#[test]
fn folders_whose_names_only_look_alike_are_told_apart() {
    let fixture = with_tracked(&[("readme", "tracked")]);
    let root = &fixture.worktree;
    let exclude = git(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    );
    std::fs::create_dir_all(Path::new(&exclude).parent().unwrap()).unwrap();
    std::fs::write(&exclude, b"build/\npriv\xff/\n").unwrap();
    for (folder, file) in [(&b"priv\xff"[..], "plan"), (b"priv\xfe/build", "output")] {
        let folder = root.join(OsStr::from_bytes(folder));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(file), "x").unwrap();
    }
    assert!(made(&fixture).contains(&"priv\u{fffd}/".to_owned()));
}

#[test]
fn a_checked_out_submodule_is_beyond_a_snapshot() {
    let fixture = Fixture::new();
    let head = fixture.head();
    git(
        &fixture.worktree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},sub"),
        ],
    );
    git(&fixture.worktree, &["commit", "-q", "-m", "gitlink"]);
    std::fs::create_dir_all(fixture.worktree.join("sub")).unwrap();
    assert!(!matches!(fixture.inspect().verdict, Verdict::Blocked(_)));

    git(
        &fixture.worktree,
        &["clone", "-q", fixture.repository.to_str().unwrap(), "sub"],
    );
    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, DISCARD_ONLY);
    assert_eq!(inspection.nested, ["sub/"]);
}

/// The project can ask Git to leave a submodule out of what it compares.
#[test]
fn a_staged_submodule_commit_is_unsaved_though_the_submodule_is_ignored() {
    let fixture = Fixture::new();
    let point = || {
        let entry = format!("160000,{},sub", fixture.head());
        git(
            &fixture.worktree,
            &["update-index", "--add", "--cacheinfo", &entry],
        );
    };
    write(
        &fixture.worktree,
        ".gitmodules",
        "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n",
    );
    git(&fixture.worktree, &["add", ".gitmodules"]);
    point();
    git(&fixture.worktree, &["commit", "-q", "-m", "a submodule"]);
    std::fs::create_dir(fixture.worktree.join("sub")).unwrap();
    let head = fixture.head();
    git(&fixture.repository, &["merge", "-q", "--ff-only", &head]);
    assert_eq!(fixture.inspect().staged, 0);

    point();
    let inspection = fixture.inspect();
    assert_eq!(inspection.staged, 1);
    assert!(
        matches!(
            inspection.verdict,
            Verdict::Unsaved {
                uncommitted: true,
                ..
            }
        ),
        "{:?}",
        inspection.verdict
    );
}

/// `git submodule deinit` empties the folder, while the submodule's own
/// repository, with commits that may be nowhere else, stays in the worktree's
/// record and goes with it.
#[test]
fn a_submodule_no_longer_checked_out_is_unsaved() {
    let fixture = Fixture::new();
    let add = |name: &str| {
        git(
            &fixture.worktree,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "--quiet",
                "add",
                fixture.repository.to_str().unwrap(),
                name,
            ],
        );
    };
    add("libs/sub");
    add("shown");
    git(&fixture.worktree, &["commit", "-q", "-m", "submodules"]);
    // One still checked out is named once.
    assert_eq!(fixture.inspect().nested, ["libs/sub/", "shown/"]);

    git(
        &fixture.worktree,
        &["submodule", "--quiet", "deinit", "-f", "libs/sub"],
    );
    assert!(fixture.admin().join("modules/libs/sub/HEAD").exists());
    git(
        &fixture.worktree,
        &["submodule", "--quiet", "deinit", "-f", "shown"],
    );
    std::fs::remove_dir_all(fixture.admin().join("modules/shown")).unwrap();
    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, DISCARD_ONLY);
    assert_eq!(inspection.nested, ["libs/sub/"]);
}

#[test]
fn a_nested_repository_is_unsaved() {
    let fixture = Fixture::new();
    let nested = fixture.worktree.join("nested");
    git(&fixture.worktree, &["init", "-q", nested.to_str().unwrap()]);
    write(&nested, "f.txt", "f");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, DISCARD_ONLY);
    assert_eq!(inspection.nested, vec!["nested/".to_owned()]);
}

#[test]
fn an_ignored_nested_repository_is_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitignore", "vendor/\n");
    commit(&fixture.worktree, "ignore vendor");
    let nested = fixture.worktree.join("vendor");
    git(&fixture.worktree, &["init", "-q", nested.to_str().unwrap()]);

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, DISCARD_ONLY);
    assert_eq!(inspection.nested, vec!["vendor/".to_owned()]);
}

#[test]
fn files_outside_a_sparse_checkout_are_not_deletions() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["sparse-checkout", "set", "d"]);
    assert!(!fixture.worktree.join("e/x.txt").exists());

    let clean = fixture.inspect();
    assert_eq!(clean.verdict, Verdict::Landed);
    assert_eq!((clean.staged, clean.modified), (0, 0));

    write(&fixture.worktree, "e/new.txt", "new\n");
    let dirty = fixture.inspect();
    assert_eq!(dirty.verdict, UNSAVED);
    assert_eq!(dirty.untracked, 1);
}

#[test]
fn assume_unchanged_edits_are_seen() {
    let fixture = Fixture::new();
    git(
        &fixture.worktree,
        &["update-index", "--assume-unchanged", "a.txt"],
    );
    write(&fixture.worktree, "a.txt", "hidden edit\n");
    assert_eq!(git(&fixture.worktree, &["status", "--porcelain"]), "");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    assert_eq!(inspection.modified, 1);
    // The real index keeps its flag.
    assert!(git(&fixture.worktree, &["ls-files", "-v", "a.txt"]).starts_with("h "));
}

#[test]
fn a_racily_clean_edit_is_seen() {
    let fixture = Fixture::new();
    git(&fixture.repository, &["config", "core.trustctime", "false"]);
    git(
        &fixture.repository,
        &["config", "core.checkStat", "minimal"],
    );
    let file = fixture.worktree.join("a.txt");
    let past = std::time::SystemTime::UNIX_EPOCH
        + Duration::from_secs(
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - 100,
        );
    let set_mtime = |path: &Path| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(past)
            .unwrap();
    };
    set_mtime(&file);
    git(&fixture.worktree, &["update-index", "--refresh"]);
    // Same size and mtime: only the index being no newer than the entry
    // makes Git look at the content.
    std::fs::write(&file, "b\n").unwrap();
    set_mtime(&file);
    set_mtime(&fixture.admin().join("index"));

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    assert_eq!(inspection.modified, 1);
}

#[test]
fn a_detached_head_on_the_target_is_landed() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach", "main"]);

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::Landed);
    assert_eq!(inspection.branch, None);
}

#[test]
fn detached_commits_another_ref_reaches_are_kept() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn detached_commits_no_ref_reaches_are_unsaved() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");

    assert_eq!(
        fixture.inspect().verdict,
        Verdict::Unsaved {
            uncommitted: false,
            unreachable: true,
            beyond_snapshot: false,
        }
    );
}

/// A removal reads the content again after saving it.
#[test]
fn a_removals_own_snapshot_holds_nothing_for_it() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    let request = fixture.request();
    let cancellation = CancellationToken::new();
    let first = fixture.inspect();
    let taken = snapshot(
        &request,
        first.token.as_deref().unwrap(),
        &[],
        &cancellation,
    )
    .unwrap();

    let again = inspect_again(&request, Some(&taken), &cancellation).unwrap();
    assert_eq!((again.verdict, again.token), (first.verdict, first.token));
    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn in_progress_operations_block() {
    let fixture = Fixture::new();
    let admin = fixture.admin();
    for (name, operation) in [
        ("MERGE_HEAD", Operation::Merge),
        ("rebase-merge", Operation::Rebase),
        ("rebase-apply", Operation::Rebase),
        ("CHERRY_PICK_HEAD", Operation::CherryPick),
        ("REVERT_HEAD", Operation::Revert),
        ("BISECT_LOG", Operation::Bisect),
        ("sequencer", Operation::Sequencer),
    ] {
        let marker = admin.join(name);
        std::fs::write(&marker, "").unwrap();
        assert_eq!(
            blocker(&fixture.inspect()),
            &Blocker::Operation(operation),
            "{name}"
        );
        std::fs::remove_file(marker).unwrap();
    }
}

/// Only this file still names the changes, and nothing else tells of it.
#[test]
fn changes_that_a_merge_set_aside_block_until_they_are_in_the_stash() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "feature");
    write(&fixture.worktree, "b.txt", "committed\n");
    git(&fixture.worktree, &["add", "b.txt"]);
    commit(&fixture.worktree, "another file");
    write(&fixture.repository, "a.txt", "main\n");
    commit(&fixture.repository, "main");
    write(&fixture.worktree, "b.txt", "only here\n");
    let merge = command(&fixture.worktree)
        .args(["merge", "-q", "--squash", "--autostash", "main"])
        .output()
        .unwrap();
    assert!(!merge.status.success());
    git(
        &fixture.worktree,
        &["restore", "--staged", "--worktree", "."],
    );
    assert_eq!(git(&fixture.worktree, &["status", "--porcelain"]), "");
    assert_eq!(git(&fixture.worktree, &["stash", "list"]), "");

    let inspected = || inspect(&fixture.request(), &CancellationToken::new());
    let error = inspected().unwrap_err();
    assert!(matches!(error, ContentError::SetAside), "{error}");
    assert!(error.to_string().contains("`git merge --quit`"), "{error}");

    git(&fixture.worktree, &["merge", "--quit"]);
    assert_eq!(
        git(&fixture.worktree, &["show", "stash@{0}:b.txt"]),
        "only here"
    );
    inspected().unwrap();

    // That command does nothing about a damaged file, so another way is told.
    let file = fixture.admin().join("MERGE_AUTOSTASH");
    for damaged in ["", "damaged\n"] {
        std::fs::write(&file, damaged).unwrap();
        git(&fixture.worktree, &["merge", "--quit"]);
        let error = inspected().unwrap_err().to_string();
        assert!(error.contains("delete the file"), "{error}");
        assert!(error.contains(file.to_str().unwrap()), "{error}");
        assert!(!error.contains("merge --quit"), "{error}");
        std::fs::remove_file(&file).unwrap();
        inspected().unwrap();
    }
}

#[test]
fn unmerged_paths_block() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "feature");
    write(&fixture.repository, "a.txt", "main\n");
    commit(&fixture.repository, "main");
    let merge = command(&fixture.worktree)
        .args(["merge", "-q", "main"])
        .output()
        .unwrap();
    assert!(!merge.status.success());
    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::Operation(Operation::Merge)
    );

    std::fs::remove_file(fixture.admin().join("MERGE_HEAD")).unwrap();
    assert_eq!(blocker(&fixture.inspect()), &Blocker::Unmerged);
}

#[test]
fn a_custom_merge_driver_voids_the_proof() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "feature");
    write(&fixture.repository, "a.txt", "main\n");
    commit(&fixture.repository, "main");
    git(
        &fixture.repository,
        &["config", "merge.ours.driver", "true"],
    );
    write(
        &fixture.repository.join(".git/info"),
        "attributes",
        "* merge=ours\n",
    );
    // The trap is armed: merging the branch into main claims to change nothing.
    let main_tree = git(&fixture.repository, &["rev-parse", "main^{tree}"]);
    let merged = git(
        &fixture.repository,
        &["merge-tree", "--write-tree", "main", "feature"],
    );
    assert_eq!(merged, main_tree);

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn primary_and_locked_worktrees_block() {
    let fixture = Fixture::new();
    let primary = Request {
        path: fixture.repository.clone(),
        ..fixture.request()
    };
    assert_eq!(blocker(&fixture.inspect_with(&primary)), &Blocker::Primary);

    git(
        &fixture.repository,
        &["worktree", "lock", fixture.worktree.to_str().unwrap()],
    );
    assert_eq!(blocker(&fixture.inspect()), &Blocker::Locked);
}

#[test]
fn per_worktree_refs_block() {
    let fixture = Fixture::new();
    git(
        &fixture.worktree,
        &["update-ref", "refs/worktree/keep", "HEAD"],
    );

    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::WorktreeRefs("refs/worktree/keep".into())
    );
}

#[test]
fn a_present_skip_worktree_file_blocks() {
    let fixture = Fixture::new();
    git(
        &fixture.worktree,
        &["update-index", "--skip-worktree", "a.txt"],
    );

    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::SkipWorktree("a.txt".into())
    );
}

#[test]
fn reftable_repositories_block() {
    let fixture = Fixture::with_init(&["--ref-format=reftable"]);

    assert_eq!(blocker(&fixture.inspect()), &Blocker::RefStorage);
}

/// Every file in the repository's object store.
fn stored_objects(repository: &Path) -> std::collections::BTreeSet<PathBuf> {
    fn collect(directory: &Path, files: &mut std::collections::BTreeSet<PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                collect(&entry.path(), files);
            } else {
                files.insert(entry.path());
            }
        }
    }
    let mut files = std::collections::BTreeSet::new();
    collect(&repository.join(".git/objects"), &mut files);
    files
}

#[test]
fn inspection_is_deterministic_and_writes_nothing() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    fixture.squash();
    write(&fixture.worktree, "a.txt", "edited\n");
    write(&fixture.worktree, "new.txt", "new\n");
    let objects = stored_objects(&fixture.repository);
    let index = std::fs::read(fixture.admin().join("index")).unwrap();

    let first = fixture.inspect();
    let second = fixture.inspect();
    assert_eq!(first, second);
    let added = stored_objects(&fixture.repository)
        .difference(&objects)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(added, Vec::<PathBuf>::new());
    assert_eq!(std::fs::read(fixture.admin().join("index")).unwrap(), index);
    let scratch = std::fs::read_dir(fixture.repository.join(".git"))
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("cagents-"))
        .count();
    assert_eq!(scratch, 0);
}

#[test]
fn the_token_follows_uncommitted_content() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "one\n");
    let first = fixture.inspect();
    write(&fixture.worktree, "a.txt", "two\n");
    let second = fixture.inspect();

    assert_eq!(first.verdict, second.verdict);
    assert_ne!(first.token, second.token);
}

#[test]
fn a_merged_pull_request_head_lands_the_commits() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "feature");
    // Merged with an edit on top, so no merge proof holds.
    write(&fixture.repository, "a.txt", "feature, amended\n");
    commit(&fixture.repository, "merge #1");
    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);

    // A pull request merged into another branch says nothing about main.
    let elsewhere = Request {
        merged_head: Some(fixture.head()),
        ..fixture.request()
    };
    assert_eq!(
        fixture.inspect_with(&elsewhere).verdict,
        Verdict::CommitsKept
    );
    let request = Request {
        targets: vec!["refs/heads/main".into()],
        ..elsewhere
    };
    let inspection = fixture.inspect_with(&request);
    assert_eq!(inspection.verdict, Verdict::Landed);
    assert_eq!(inspection.landed_in.as_deref(), Some("refs/heads/main"));
}

#[test]
fn a_further_target_lands_the_branch() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    git(&fixture.repository, &["checkout", "-q", "-b", "release"]);
    fixture.squash();
    git(&fixture.repository, &["checkout", "-q", "main"]);
    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);

    let request = Request {
        targets: vec!["refs/heads/release".into()],
        ..fixture.request()
    };
    let inspection = fixture.inspect_with(&request);
    assert_eq!(inspection.verdict, Verdict::Landed);
    assert_eq!(inspection.landed_in.as_deref(), Some("refs/heads/release"));
}

#[test]
fn a_snapshot_restores_index_worktree_and_untracked_files() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "staged\n");
    git(&fixture.worktree, &["add", "a.txt"]);
    write(&fixture.worktree, "a.txt", "unstaged\n");
    write(&fixture.worktree, "notes/new.txt", "new\n");
    let head = fixture.head();
    let request = fixture.request();
    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    let cancellation = CancellationToken::new();
    assert!(matches!(
        snapshot(&request, "stale", &[], &cancellation),
        Err(ContentError::Changed)
    ));

    let saved = snapshot(
        &request,
        inspection.token.as_deref().unwrap(),
        &[],
        &cancellation,
    )
    .unwrap();
    assert!(saved.refname.starts_with(SNAPSHOT_REFS));
    assert_eq!(
        git(&fixture.repository, &["rev-parse", &saved.refname]),
        saved.oid
    );
    // The snapshot's objects went to the repository, so inspecting again is
    // still the same plan.
    assert_eq!(fixture.inspect(), inspection);

    git(
        &fixture.repository,
        &[
            "worktree",
            "remove",
            "--force",
            fixture.worktree.to_str().unwrap(),
        ],
    );
    let restored = fixture.repository.with_file_name("restored");
    git(
        &fixture.repository,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            restored.to_str().unwrap(),
            &head,
        ],
    );
    git(&restored, &["stash", "apply", "--index", &saved.refname]);
    assert_eq!(
        std::fs::read_to_string(restored.join("a.txt")).unwrap(),
        "unstaged\n"
    );
    assert_eq!(git(&restored, &["show", ":a.txt"]), "staged");
    assert_eq!(
        std::fs::read_to_string(restored.join("notes/new.txt")).unwrap(),
        "new\n"
    );
    assert_eq!(
        git(
            &restored,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        "MM a.txt\n?? notes/new.txt"
    );
}

/// What a branch moved away from stays in its own log, until it goes too.
#[test]
fn only_the_last_commits_that_nothing_else_reaches_are_abandoned() {
    let fixture = Fixture::new();
    let abandoned = |stays| fixture.abandoned(stays);
    assert_eq!(abandoned(false), Ok(Vec::new()));

    fixture.empty_commit("one");
    let two = fixture.empty_commit("two");
    git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
    assert_eq!(abandoned(true), Ok(Vec::new()));
    assert_eq!(abandoned(false), Ok(vec![two]));

    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    let detached = fixture.empty_commit("detached");
    // HEAD's own commits are for the inspection to judge.
    assert!(!abandoned(true).unwrap().contains(&detached));
    git(&fixture.worktree, &["checkout", "-q", "feature"]);
    assert_eq!(abandoned(true), Ok(vec![detached.clone()]));
    let kept = format!("{SNAPSHOT_REFS}1-abc");
    git(&fixture.worktree, &["update-ref", &kept, &detached]);
    assert_eq!(abandoned(true), Ok(Vec::new()));
}

/// It says of one worktree that it could go, which must not be why another
/// can.
#[test]
fn the_record_of_a_finished_worktree_holds_no_commits() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    fixture.empty_commit("detached");
    let before = fixture.inspect();
    assert_eq!(
        before.verdict,
        Verdict::Unsaved {
            uncommitted: false,
            unreachable: true,
            beyond_snapshot: false,
        }
    );
    let record = |inspection: &Inspection| {
        snapshot_finished(
            &fixture.request(),
            inspection.token.as_deref().unwrap(),
            &[],
            &CancellationToken::new(),
        )
        .unwrap()
    };
    let name = record(&before).refname;
    assert!(name.starts_with(FINISHED_REFS), "{name}");
    let cancellation = CancellationToken::new();
    let service = crate::repository::RepositoryService::system("git");
    let worktree = service
        .list_worktrees(&fixture.repository, &cancellation)
        .unwrap()
        .into_iter()
        .find(|worktree| worktree.path == fixture.worktree)
        .unwrap();
    let left = fixture.head();
    for separators in [":", "="] {
        git(
            &fixture.repository,
            &["config", "trailer.separators", separators],
        );
        assert_eq!(fixture.inspect(), before);
        // What the window, the device service and a removal of a worktree
        // whose folder is gone ask.
        service
            .refuse_losing_detached_commits(&fixture.repository, &worktree, &cancellation)
            .unwrap_err();
        // Nor does it hold them once HEAD moved away from them.
        git(&fixture.worktree, &["checkout", "-q", "feature"]);
        assert_eq!(fixture.abandoned(true), Ok(vec![left.clone()]));
        git(&fixture.worktree, &["checkout", "-q", "--detach", &left]);
    }

    // An ordinary snapshot does hold them.
    let snapshot = name.replace(FINISHED_REFS, SNAPSHOT_REFS);
    git(&fixture.repository, &["update-ref", &snapshot, &name]);
    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
    git(&fixture.worktree, &["checkout", "-q", "feature"]);
    assert_eq!(fixture.abandoned(true), Ok(Vec::new()));
}

#[test]
fn a_record_is_forgotten_only_while_its_worktree_has_all_it_names() {
    let fixture = Fixture::new();
    let cancellation = CancellationToken::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    let left = fixture.empty_commit("left behind");
    git(&fixture.worktree, &["checkout", "-q", "feature"]);
    let token = fixture.inspect().token.unwrap();
    let record = |abandoned: &[String]| {
        snapshot_finished(&fixture.request(), &token, abandoned, &cancellation).unwrap()
    };
    let forgotten = |snapshot: &Snapshot| {
        let forgotten = forget(&fixture.worktree, &fixture.admin(), snapshot, &cancellation);
        let there = git(&fixture.repository, &["for-each-ref", &snapshot.refname]);
        assert_eq!(forgotten, there.is_empty());
        forgotten
    };
    assert!(forgotten(&record(std::slice::from_ref(&left))));
    // Without its log, HEAD is all it has.
    std::fs::remove_file(fixture.admin().join("logs/HEAD")).unwrap();
    assert!(forgotten(&record(&[])));
    assert!(!forgotten(&record(&[left])));
}

/// Git reads past what a crash leaves at a log's end, too.
#[test]
fn a_log_is_read_up_to_where_a_crash_cut_it() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    let left = fixture.empty_commit("left behind");
    git(&fixture.worktree, &["checkout", "-q", "feature"]);
    let log = fixture.admin().join("logs/HEAD");
    let whole = std::fs::read(&log).unwrap();
    for tail in [&b"\0\0\0\0"[..], &whole[..60]] {
        std::fs::write(&log, [&whole[..], tail].concat()).unwrap();
        assert_eq!(fixture.abandoned(true), Ok(vec![left.clone()]));
    }
    std::fs::write(&log, [&b"\0\0\0\0"[..], &whole[..]].concat()).unwrap();
    assert_eq!(fixture.abandoned(true), Ok(vec![left]));
    std::fs::write(&log, [&b"damaged\n"[..], &whole[..]].concat()).unwrap();
    let error = fixture.abandoned(true).unwrap_err();
    assert!(error.contains("can't be kept"), "{error}");
}

#[test]
fn what_git_no_longer_has_is_not_kept() {
    let fixture = Fixture::new();
    let one = fixture.empty_commit("one");
    let two = fixture.empty_commit("two");
    // It goes on listing them.
    git(&fixture.worktree, &["commit-graph", "write", "--reachable"]);
    git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
    let object = |commit: &str| {
        let objects = fixture.repository.join(".git/objects");
        objects.join(&commit[..2]).join(&commit[2..])
    };
    let aside = fixture.repository.join("aside");
    std::fs::rename(object(&two), &aside).unwrap();
    assert_eq!(fixture.abandoned(false), Ok(vec![one.clone()]));
    // A commit without its parent can't be read as a whole.
    std::fs::rename(&aside, object(&two)).unwrap();
    std::fs::rename(object(&one), &aside).unwrap();
    let error = fixture.abandoned(false).unwrap_err();
    assert!(error.contains("can't be kept"), "{error}");
}

/// Git takes a commit it can't read for one it no longer has.
#[test]
fn a_commit_that_cannot_be_read_is_not_taken_for_gone() {
    let fixture = Fixture::new();
    let left = fixture.empty_commit("left behind");
    git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
    let objects = fixture.repository.join(".git/objects");
    git(&fixture.repository, &["repack", "-adkq"]);
    git(&fixture.repository, &["prune-packed"]);
    assert_eq!(fixture.abandoned(false), Ok(vec![left.clone()]));

    // Copies of what everything else needs stay readable.
    let packs = || std::fs::read_dir(objects.join("pack")).unwrap().flatten();
    let pack = packs()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|kind| kind == "pack"))
        .unwrap();
    let aside = fixture.repository.join("aside.pack");
    std::fs::rename(&pack, &aside).unwrap();
    let unpack = command(&fixture.repository)
        .args(["unpack-objects", "-q"])
        .stdin(std::fs::File::open(&aside).unwrap())
        .status()
        .unwrap();
    assert!(unpack.success());
    std::fs::remove_file(objects.join(&left[..2]).join(&left[2..])).unwrap();
    let error = fixture.abandoned(false).unwrap_err();
    assert!(error.contains(".pack: "), "{error}");

    // Without its index either, there is nothing left of it to read.
    for entry in packs() {
        std::fs::remove_file(entry.path()).unwrap();
    }
    assert_eq!(fixture.abandoned(false), Ok(Vec::new()));

    let gone = fixture.repository.join("gone");
    std::fs::create_dir_all(objects.join("info")).unwrap();
    std::fs::write(
        objects.join("info/alternates"),
        format!("{}\n", gone.display()),
    )
    .unwrap();
    let error = fixture.abandoned(false).unwrap_err();
    assert!(error.contains("can't be kept"), "{error}");
}

/// Git complains of a repository it borrows from that is gone, and still
/// answers in full when nothing was borrowed.
#[test]
fn a_borrowed_repository_that_is_gone_matters_only_for_a_missing_commit() {
    let fixture = Fixture::new();
    let left = fixture.empty_commit("left behind");
    git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
    let objects = fixture.repository.join(".git/objects");
    let object = objects.join(&left[..2]).join(&left[2..]);
    let aside = fixture.repository.join("aside");
    std::fs::create_dir_all(objects.join("info")).unwrap();
    // Git words the two differently.
    for gone in ["gone", "gone/too/deep"] {
        let gone = fixture.repository.join(gone);
        let line = format!("{}\n", gone.display());
        std::fs::write(objects.join("info/alternates"), line).unwrap();
        assert_eq!(fixture.abandoned(false), Ok(vec![left.clone()]));

        std::fs::rename(&object, &aside).unwrap();
        let error = fixture.abandoned(false).unwrap_err();
        assert!(error.contains("can't be kept"), "{error}");
        std::fs::rename(&aside, &object).unwrap();
    }
}

#[test]
fn a_cancelled_search_is_no_unreadable_log() {
    let fixture = Fixture::new();
    let common = fixture.repository.join(".git");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(matches!(
        abandoned(
            &fixture.worktree,
            &common,
            &fixture.admin(),
            true,
            &cancellation
        ),
        Err(ContentError::Cancelled)
    ));
}

/// Such a repository is known by its Git directory, where Git then runs.
#[test]
fn a_missing_worktree_of_a_bare_repository_keeps_what_it_moved_away_from() {
    let fixture = Fixture::new();
    let bare = fixture.repository.with_file_name("bare.git");
    let linked = fixture.repository.with_file_name("linked");
    let (bare_name, linked_name) = (bare.to_str().unwrap(), linked.to_str().unwrap());
    git(
        &fixture.repository,
        &["clone", "-q", "--bare", ".", bare_name],
    );
    git(
        &bare,
        &["worktree", "add", "-q", "--detach", linked_name, "main"],
    );
    git(
        &linked,
        &["commit", "-q", "--allow-empty", "-m", "moved away from"],
    );
    let left = git(&linked, &["rev-parse", "HEAD"]);
    git(&linked, &["reset", "-q", "--hard", "main"]);
    let admin = PathBuf::from(git(&linked, &["rev-parse", "--absolute-git-dir"]));
    std::fs::remove_dir_all(&linked).unwrap();

    let cancellation = CancellationToken::new();
    let commits = abandoned(&bare, &bare, &admin, true, &cancellation).unwrap();
    assert_eq!(commits, [left.as_str()]);
    let records = crate::repository::RepositoryService::system("git")
        .list_worktrees(&bare, &cancellation)
        .unwrap();
    let record = records.iter().find(|record| record.path == linked).unwrap();
    let snapshot = crate::worktree_snapshot::save_abandoned(&bare, record, &commits, &cancellation)
        .unwrap()
        .unwrap();
    let kept = format!("{}^2^2", snapshot.refname);
    assert_eq!(git(&bare, &["rev-parse", &kept]), left);
    assert!(forget(&bare, &admin, &snapshot, &cancellation));
    assert_eq!(git(&bare, &["for-each-ref", SNAPSHOT_REFS]), "");
}

/// Its log may be all that knows some commits.
#[test]
fn the_record_of_a_missing_worktree_stays_where_its_log_cannot_be_read() {
    let fixture = Fixture::with_init(&["--ref-format=reftable"]);
    let work =
        RepositoryService::system("git").recorded_work(&fixture.admin(), &CancellationToken::new());
    assert_eq!(work.unwrap(), Some(RecordedWork::Reflogs));
}

#[test]
fn a_snapshot_of_a_blocked_worktree_is_refused() {
    let fixture = Fixture::new();
    git(
        &fixture.worktree,
        &["update-ref", "refs/worktree/keep", "HEAD"],
    );

    assert!(matches!(
        snapshot(&fixture.request(), "any", &[], &CancellationToken::new()),
        Err(ContentError::Blocked(Blocker::WorktreeRefs(_)))
    ));
}

#[test]
fn only_a_canonical_top_level_is_inspected() {
    let fixture = Fixture::new();
    let cancellation = CancellationToken::new();
    let link = fixture.worktree.with_file_name("link");
    std::os::unix::fs::symlink(&fixture.worktree, &link).unwrap();
    let linked = Request {
        path: link,
        ..fixture.request()
    };
    assert!(matches!(
        inspect(&linked, &cancellation),
        Err(ContentError::Path(_))
    ));
    let nested = Request {
        path: fixture.worktree.join("d"),
        ..fixture.request()
    };
    assert!(matches!(
        inspect(&nested, &cancellation),
        Err(ContentError::NotTopLevel(_))
    ));
}

/// Without merge proofs a squash-merged branch still keeps its commits, and
/// landed content that is uncommitted here counts as unsaved.
#[test]
fn git_before_2_40_proves_no_merge() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "new\n");
    commit(&fixture.worktree, "feature");
    write(&fixture.repository, "a.txt", "new\n");
    commit(&fixture.repository, "squashed");
    let inspect = |version| {
        super::analyze_with(
            version,
            &fixture.request(),
            super::Objects::Quarantine,
            None,
            &CancellationToken::new(),
        )
        .unwrap()
        .inspection
        .verdict
    };
    assert_eq!(inspect("git version 2.40.0"), Verdict::Landed);
    assert_eq!(inspect("git version 2.39.5"), Verdict::CommitsKept);

    write(&fixture.repository, "d/c.txt", "landed\n");
    commit(&fixture.repository, "more");
    write(&fixture.worktree, "d/c.txt", "landed\n");
    assert_eq!(inspect("git version 2.40.0"), Verdict::Landed);
    assert!(matches!(
        inspect("git version 2.39.5"),
        Verdict::Unsaved {
            uncommitted: true,
            unreachable: false,
            beyond_snapshot: false
        }
    ));
}

#[test]
fn a_worktree_nested_in_an_ignored_directory_blocks() {
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitignore", ".worktrees/\n");
    commit(&fixture.worktree, "ignore worktrees");
    let inner = fixture.worktree.join(".worktrees/inner");
    git(
        &fixture.worktree,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "inner",
            inner.to_str().unwrap(),
        ],
    );

    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::NestedWorktree(".worktrees/inner/".into())
    );
}

#[test]
fn a_repository_deep_in_an_ignored_directory_is_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitignore", "build/\n");
    commit(&fixture.worktree, "ignore build");
    let nested = fixture.worktree.join("build/vendor/dependency");
    std::fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);

    let first = fixture.inspect();
    assert_eq!(first.verdict, DISCARD_ONLY);
    assert_eq!(first.nested, vec!["build/vendor/dependency/".to_owned()]);
    // Its content is not bound, but its presence is.
    std::fs::remove_dir_all(nested.join(".git")).unwrap();
    assert_ne!(fixture.inspect().token, first.token);
}

#[test]
fn files_in_an_uninitialized_submodule_directory_block() {
    let fixture = Fixture::new();
    let head = fixture.head();
    git(
        &fixture.worktree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},sub"),
        ],
    );
    git(&fixture.worktree, &["commit", "-q", "-m", "gitlink"]);
    write(&fixture.worktree, "sub/notes.txt", "invisible to Git\n");

    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::Submodule("sub".into())
    );
}

#[test]
fn attributes_asked_in_batches_answer_for_every_path() {
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitattributes", "*.nb filter=strip\n");
    let cancellation = CancellationToken::new();
    let git = Git {
        worktree: &fixture.worktree,
        index: None,
        quarantine: None,
        cancellation: &cancellation,
    };
    let paths = (0..5)
        .map(|number| format!("{number}.nb").into_bytes())
        .collect::<Vec<_>>();
    assert!(paths.len() > 2 * ATTRIBUTE_PATHS);
    let expected = paths
        .iter()
        .flat_map(|path| {
            [("filter", "strip"), ("ident", "unspecified")]
                .map(|(name, value)| (path.clone(), name.into(), value.into()))
        })
        .collect::<Vec<Attribute>>();
    assert_eq!(
        git.attributes(&paths, &["filter", "ident"], None).unwrap(),
        expected
    );
}

#[test]
fn a_listing_past_the_limit_is_refused_in_plain_words() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a-rather-long-name.txt", "new\n");
    let cancellation = CancellationToken::new();
    let git = Git {
        worktree: &fixture.worktree,
        index: None,
        quarantine: None,
        cancellation: &cancellation,
    };
    let listing = git.command(["ls-files", "-z", "--others"]);
    assert_eq!(listing.stdout_limit, MAX_FILE_INVENTORY_OUTPUT_BYTES);
    let listing = listing.output_limits(4, DEFAULT_STDERR_LIMIT);
    let error = git.checked(&listing).unwrap_err();
    assert!(matches!(error, ContentError::TooMuchToRead), "{error}");
    assert!(!error.to_string().contains("byte"), "{error}");
}

#[test]
fn content_a_clean_filter_drops_is_unsaved() {
    let fixture = Fixture::new();
    git(
        &fixture.repository,
        &["config", "filter.strip.clean", "grep -v '^OUTPUT'"],
    );
    git(
        &fixture.repository,
        &["config", "filter.strip.smudge", "cat"],
    );
    write(&fixture.worktree, ".gitattributes", "*.nb filter=strip\n");
    write(&fixture.worktree, "n.nb", "cell\n");
    commit(&fixture.worktree, "notebook");
    git(
        &fixture.repository,
        &["merge", "-q", "--ff-only", "feature"],
    );
    assert_eq!(fixture.inspect().verdict, Verdict::Landed);

    write(
        &fixture.worktree,
        "n.nb",
        "cell\nOUTPUT computed for hours\n",
    );
    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, DISCARD_ONLY);
    assert_eq!(inspection.filtered, vec!["n.nb".to_owned()]);
}

#[test]
fn a_lossless_filter_does_not_count_as_changes() {
    let fixture = Fixture::new();
    git(&fixture.repository, &["config", "filter.same.clean", "cat"]);
    git(
        &fixture.repository,
        &["config", "filter.same.smudge", "cat"],
    );
    write(&fixture.worktree, ".gitattributes", "*.bin filter=same\n");
    write(&fixture.worktree, "data.bin", "data\n");
    commit(&fixture.worktree, "data");
    fixture.squash();

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::Landed);
    assert!(inspection.filtered.is_empty());
}

#[test]
fn staged_content_the_worktree_reverted_is_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "staged\n");
    git(&fixture.worktree, &["add", "a.txt"]);
    write(&fixture.worktree, "a.txt", "a\n");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    assert_eq!((inspection.staged, inspection.modified), (1, 1));
}

#[test]
fn a_custom_driver_behind_a_builtin_name_voids_the_proof() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "feature");
    write(&fixture.repository, "a.txt", "main\n");
    commit(&fixture.repository, "main");
    git(
        &fixture.repository,
        &["config", "merge.text.driver", "true"],
    );
    write(
        &fixture.repository.join(".git/info"),
        "attributes",
        "* merge=text\n",
    );

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn an_undefined_merge_driver_falls_back_to_text() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    fixture.squash();
    // Git LFS's attribute without its driver configured merges as text.
    write(
        &fixture.repository.join(".git/info"),
        "attributes",
        "* merge=lfs\n",
    );

    assert_eq!(fixture.inspect().verdict, Verdict::Landed);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "APFS is case-insensitive by default, so A.txt replaces a.txt rather than joining it"
)]
fn files_differing_only_in_case_are_seen() {
    let fixture = Fixture::new();
    git(&fixture.repository, &["config", "core.ignoreCase", "true"]);
    write(&fixture.worktree, "A.txt", "another file\n");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, UNSAVED);
    assert_eq!(inspection.untracked, 1);
}

#[test]
fn replace_refs_cannot_fake_ancestry() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    let head = fixture.head();
    let main = git(&fixture.repository, &["rev-parse", "main"]);
    let fake = git(
        &fixture.repository,
        &[
            "commit-tree",
            "main^{tree}",
            "-p",
            &main,
            "-p",
            &head,
            "-m",
            "fake",
        ],
    );
    git(&fixture.repository, &["replace", &main, &fake]);
    assert!(
        command(&fixture.repository)
            .args(["merge-base", "--is-ancestor", &head, "main"])
            .status()
            .unwrap()
            .success()
    );

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn a_repository_path_with_a_colon_is_inspected() {
    let fixture = Fixture::build("co:lon", &[]);
    write(&fixture.worktree, "new.txt", "new\n");

    assert_eq!(fixture.inspect().verdict, UNSAVED);
}

#[test]
fn an_unremovable_directory_blocks() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let locked = fixture.worktree.join("locked");
    write(&locked, "secret.txt", "secret\n");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let inspection = fixture.inspect();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(
        blocker(&inspection),
        &Blocker::Unremovable("locked/".into())
    );
}

/// Mounts a file system inside the worktree, in a mount namespace of a child
/// test process where unprivileged namespaces allow.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs a Linux mount namespace; see darwin_mount_identity_separates_volumes"
)]
fn a_mount_inside_the_worktree_blocks() {
    const CHILD: &str = "CAGENTS_CONTENT_MOUNT_TEST";
    let unshare = || {
        let mut command = std::process::Command::new("unshare");
        command.args(["--user", "--map-root-user", "--mount"]);
        command
    };
    if std::env::var_os(CHILD).is_none() {
        if !unshare()
            .arg("true")
            .status()
            .is_ok_and(|status| status.success())
        {
            eprintln!("skipped: no unprivileged mount namespace");
            return;
        }
        let name = module_path!().split_once("::").unwrap().1;
        let output = unshare()
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{name}::a_mount_inside_the_worktree_blocks"),
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "the namespaced fixture failed: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let fixture = Fixture::new();
    let mount = fixture.worktree.join("cache/mounted");
    std::fs::create_dir_all(&mount).unwrap();
    let status = std::process::Command::new("mount")
        .args(["-t", "tmpfs", "-o", "size=1m", "fixture"])
        .arg(&mount)
        .status()
        .unwrap();
    assert!(status.success());

    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::MountPoint("cache/mounted/".into())
    );

    // A bind mount of the same file system has the same device; only its
    // mount, which kernels report since 5.8, tells it apart.
    if super::filesystem(&fixture.worktree)
        .unwrap()
        .is_none_or(|(_, _, mount)| mount.is_none())
    {
        eprintln!("bind mounts skipped: the kernel reports no mount IDs");
        return;
    }
    let mount_command = |arguments: &[&std::ffi::OsStr]| {
        let status = std::process::Command::new(arguments[0])
            .args(&arguments[1..])
            .status()
            .unwrap();
        assert!(status.success(), "{arguments:?}");
    };
    mount_command(&["umount".as_ref(), mount.as_os_str()]);
    let elsewhere = fixture.repository.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    mount_command(&[
        "mount".as_ref(),
        "--bind".as_ref(),
        elsewhere.as_os_str(),
        mount.as_os_str(),
    ]);
    assert_eq!(
        blocker(&fixture.inspect()),
        &Blocker::MountPoint("cache/mounted/".into())
    );
}

#[test]
fn a_remote_tracking_ref_does_not_keep_detached_commits() {
    let fixture = Fixture::new();
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    write(&fixture.worktree, "one.txt", "one\n");
    commit(&fixture.worktree, "one");
    git(
        &fixture.repository,
        &["update-ref", "refs/remotes/origin/gone", &fixture.head()],
    );

    assert_eq!(
        fixture.inspect().verdict,
        Verdict::Unsaved {
            uncommitted: false,
            unreachable: true,
            beyond_snapshot: false,
        }
    );
}

#[test]
fn a_driver_named_like_an_attribute_state_voids_the_proof() {
    let fixture = Fixture::new();
    write(&fixture.worktree, "a.txt", "feature\n");
    commit(&fixture.worktree, "feature");
    write(&fixture.repository, "a.txt", "main\n");
    commit(&fixture.repository, "main");
    git(
        &fixture.repository,
        &["config", "merge.unspecified.driver", "true"],
    );
    write(
        &fixture.repository.join(".git/info"),
        "attributes",
        "* merge=unspecified\n",
    );

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

/// A stand-in for Git LFS's clean filter: the pointer of what it reads.
// Like git-lfs, a file that already is a pointer cleans to itself. Machines with
// git-lfs configured globally would otherwise hide a fixture that re-hashes it.
const LFS_CLEAN: &str = "sh -c 'f=$(mktemp); cat >\"$f\"; \
    if head -n1 \"$f\" | grep -q \"^version https://git-lfs\"; then cat \"$f\"; else \
    printf \"version https://git-lfs.github.com/spec/v1\\noid sha256:%s\\nsize %s\\n\" \
    \"$(sha256sum \"$f\" | cut -d\" \" -f1)\" \"$(wc -c <\"$f\" | tr -d \" \")\"; fi; rm \"$f\"'";

#[test]
fn lfs_files_are_judged_by_their_pointer_without_smudging() {
    let fixture = Fixture::new();
    git(
        &fixture.repository,
        &["config", "filter.lfs.clean", LFS_CLEAN],
    );
    git(&fixture.repository, &["config", "filter.lfs.smudge", "cat"]);
    write(&fixture.worktree, ".gitattributes", "*.bin filter=lfs\n");
    write(&fixture.worktree, "asset.bin", "large asset\n");
    commit(&fixture.worktree, "asset");
    let pointer = git(&fixture.worktree, &["cat-file", "blob", "HEAD:asset.bin"]);
    assert!(pointer.starts_with("version https://git-lfs"));
    // A smudge would fetch a missing object; inspection never runs one.
    git(
        &fixture.repository,
        &["config", "filter.lfs.smudge", "false"],
    );

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::CommitsKept);
    assert!(inspection.filtered.is_empty());

    // A checkout that skipped smudging holds the pointer itself.
    write(&fixture.worktree, "asset.bin", &format!("{pointer}\n"));
    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn a_filtered_file_outside_a_sparse_checkout_is_skipped() {
    let fixture = Fixture::new();
    git(
        &fixture.repository,
        &["config", "filter.strip.clean", "cat"],
    );
    git(
        &fixture.repository,
        &["config", "filter.strip.smudge", "cat"],
    );
    write(&fixture.worktree, ".gitattributes", "*.nb filter=strip\n");
    write(&fixture.worktree, "e/n.nb", "cell\n");
    commit(&fixture.worktree, "notebook");
    git(&fixture.worktree, &["sparse-checkout", "set", "d"]);
    assert!(!fixture.worktree.join("e/n.nb").exists());

    assert_eq!(fixture.inspect().verdict, Verdict::CommitsKept);
}

#[test]
fn a_stale_ident_expansion_is_not_a_change() {
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitattributes", "*.c ident\n");
    write(&fixture.worktree, "main.c", "/* $Id$ */\n");
    commit(&fixture.worktree, "ident");
    // Git stores the stale expansion as `$Id$`, so the tree is unchanged.
    write(&fixture.worktree, "main.c", "/* $Id: stale $ */\n");

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, Verdict::CommitsKept);
    assert!(inspection.filtered.is_empty());
}

#[test]
fn a_bare_repository_in_an_ignored_directory_is_unsaved() {
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitignore", "tmp/\n");
    commit(&fixture.worktree, "ignore tmp");
    let bare = fixture.worktree.join("tmp/remote.git");
    git(
        &fixture.worktree,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );

    let inspection = fixture.inspect();
    assert_eq!(inspection.verdict, DISCARD_ONLY);
    assert_eq!(inspection.nested, vec!["tmp/remote.git/".to_owned()]);
}

#[test]
fn a_read_only_directory_blocks() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    write(&fixture.worktree, ".gitignore", "cache/\n");
    commit(&fixture.worktree, "ignore cache");
    let cache = fixture.worktree.join("cache/module");
    write(&cache, "module.go", "package module\n");
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o555)).unwrap();
    let inspection = fixture.inspect();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        blocker(&inspection),
        &Blocker::Unremovable("cache/module/".into())
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "APFS refuses names that are not UTF-8, so git cannot create the branch's loose ref"
)]
fn non_utf8_branch_inspection_refuses_lossy_fences() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let fixture = Fixture::new();
    let raw = OsStr::from_bytes(b"legacy-\xff");
    let output = command(&fixture.repository)
        .args([
            OsStr::new("branch"),
            OsStr::new("-m"),
            OsStr::new("feature"),
            raw,
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let request = Request {
        path: fixture.worktree.clone(),
        targets: vec![],
        merged_head: None,
    };
    let error = inspect(&request, &CancellationToken::new()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("git printed non-UTF-8 where a name was due"),
        "{error}"
    );
}

/// `/dev` is its own devfs mount, apart from the volume that holds the
/// temporary directory, while two paths on one volume share an identity. (The
/// system and data volumes of an APFS volume group report one identity, so `/`
/// cannot stand in for another mount here.)
#[cfg(target_os = "macos")]
#[test]
fn darwin_mount_identity_separates_volumes() {
    let fixture = Fixture::new();
    let mount = |path: &Path| {
        super::filesystem(path)
            .unwrap()
            .and_then(|(_, _, mount)| mount)
            .expect("Darwin reports every file system's identity")
    };
    let worktree = mount(&fixture.worktree);
    assert_eq!(worktree, mount(&fixture.repository));
    assert_ne!(worktree, mount(Path::new("/dev")));
    assert!(
        super::filesystem(&fixture.worktree.join("absent"))
            .unwrap()
            .is_none()
    );
}
