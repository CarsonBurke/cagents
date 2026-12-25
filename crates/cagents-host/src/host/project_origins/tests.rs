use super::*;
use crate::test_fixture::write_script;
use std::{fs, process::Command};

const URL: &str = "https://github.com/Acme/App.git";
const APP: &str = "https://github.com/acme/app";

/// Runs Git in `directory` as nobody's own configuration has it.
fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "protocol.file.allow=always"])
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(directory: &Path) -> String {
    git(
        directory,
        &["commit", "-q", "--allow-empty", "-m", "change"],
    );
    git(directory, &["rev-parse", "HEAD"])
}

fn roots(commits: &[&String]) -> History {
    History::Roots(commits.iter().map(|&commit| commit.clone()).collect())
}

/// Projects in a folder of their own, and the programs that are asked of them,
/// each of which writes down what it was asked.
struct Computer {
    directory: tempfile::TempDir,
    origins: Origins,
    cancel: CancellationToken,
    projects: Vec<Registered>,
    histories: BTreeSet<PathBuf>,
    short: Duration,
}

impl Computer {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let this = Self {
            directory,
            origins: Origins::default(),
            cancel: CancellationToken::new(),
            projects: Vec::new(),
            histories: BTreeSet::new(),
            short: Duration::from_secs(30),
        };
        this.program(
            "git",
            "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null\n\
             case \"$*\" in\n\
             *--stdin*) input=$(cat); echo \"$input\" >> \"$log\"\n\
             echo \"$input\" | git \"$@\"; exit;;\n\
             esac\n\
             exec git \"$@\"",
        );
        this.program("ssh", "exit 1");
        this
    }

    /// Has `name` run `script`, which `$log` names the log for.
    fn program(&self, name: &str, script: &str) {
        let log = self.path("asked");
        write_script(
            &self.path(name),
            &format!(
                "#!/bin/sh\nlog='{}'\necho \"{name} $*\" >> \"$log\"\n{script}\n",
                log.display()
            ),
        )
        .unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().canonicalize().unwrap().join(name)
    }

    fn register(&mut self, path: PathBuf) {
        self.projects.push(Registered {
            path,
            closed: false,
            listed: true,
        });
    }

    /// A project whose origin is `url`, with one commit.
    fn project(&mut self, name: &str, url: &str) -> PathBuf {
        let path = self.path(name);
        fs::create_dir(&path).unwrap();
        git(&path, &["init", "-q", "-b", "main"]);
        git(&path, &["remote", "add", "origin", url]);
        commit(&path);
        self.register(path.clone());
        path
    }

    fn read(&self, fresh: bool) -> Vec<Project> {
        self.read_all(fresh).0
    }

    fn read_all(&self, fresh: bool) -> (Vec<Project>, BTreeSet<LeftOut>) {
        self.origins
            .read_with(&self.projects, &self.histories, fresh, || {
                assert!(
                    self.origins.cache.try_lock().is_err(),
                    "the time to read runs while another request reads"
                );
                let mut reader = Reader::new(&self.cancel);
                reader.git = self.path("git");
                reader.ssh = self.path("ssh");
                reader.short = self.short;
                reader
            })
    }

    fn origins(&self) -> Vec<Origin> {
        let projects = self.read(false);
        projects.into_iter().map(|project| project.origin).collect()
    }

    /// What the first project's history is.
    fn history(&self, fresh: bool) -> History {
        self.read(fresh)[0].history.clone()
    }

    /// What was asked since the last call.
    fn asked(&self) -> String {
        let log = self.path("asked");
        let asked = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(log);
        asked
    }
}

fn address() -> Origin {
    Origin::Address(APP.into())
}

#[test]
fn a_project_is_read_again_only_when_its_settings_changed() {
    let mut computer = Computer::new();
    let app = computer.project("app", URL);
    computer.project("notes", "https://example.com/notes");
    fs::create_dir(computer.path("folder")).unwrap();
    computer.register(computer.path("folder"));
    computer.register(computer.path("gone"));
    let broken = computer.path("broken");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join(".git"), "gitdir: /nowhere/at/all\n").unwrap();
    computer.register(broken);
    let first = [
        address(),
        Origin::Unlisted,
        Origin::Folder,
        Origin::Missing,
        Origin::Unread,
    ];
    assert_eq!(computer.origins(), first);
    computer.asked();
    assert_eq!(computer.origins(), first);
    assert_eq!(computer.asked(), "");

    git(&app, &["remote", "remove", "origin"]);
    assert_eq!(computer.origins()[0], Origin::NoOrigin);
    assert_eq!(computer.asked().matches("get-url").count(), 1);

    // A window that connects has everything looked at again.
    computer.read(true);
    assert!(computer.asked().contains("get-url"));
}

/// The daemon may have been started from a Git hook, for one.
#[test]
fn an_inherited_git_environment_changes_no_answer() {
    let told = Command::new("git")
        .args(["rev-parse", "--local-env-vars"])
        .output()
        .unwrap();
    let command = alone(CommandSpec::new("git")).to_command();
    for name in String::from_utf8(told.stdout)
        .unwrap()
        .lines()
        .chain(OTHER_SSH)
    {
        assert!(
            command
                .get_envs()
                .any(|(removed, value)| removed == name && value.is_none()),
            "{name} is passed on"
        );
    }
}

#[test]
fn a_submodule_is_told_from_its_git_directory() {
    let mut computer = Computer::new();
    let library = computer.project("library", URL);
    let outer = computer.project("outer", "https://github.com/acme/outer");
    git(
        &outer,
        &["submodule", "add", "-q", library.to_str().unwrap(), "lib"],
    );
    git(&outer.join("lib"), &["remote", "set-url", "origin", URL]);
    git(&outer, &["commit", "-q", "-m", "library"]);
    git(&outer, &["worktree", "add", "-q", "../linked"]);
    let linked = computer.path("linked");
    git(&linked, &["submodule", "update", "-q", "--init"]);
    git(&linked.join("lib"), &["remote", "set-url", "origin", URL]);

    // One cloned in place keeps its own `.git`, and so does a clone that
    // is only inside another project's folder.
    for name in ["embedded", "beside"] {
        let path = outer.join(name);
        git(&outer, &["clone", "-q", library.to_str().unwrap(), name]);
        git(&path, &["remote", "set-url", "origin", URL]);
    }
    git(
        &outer,
        &["-c", "advice.addEmbeddedRepo=false", "add", "embedded"],
    );

    computer.projects.clear();
    for path in [
        outer.join("lib"),
        outer.join(".git/modules/lib"),
        linked.join("lib"),
        outer.join("embedded"),
        outer.join("beside"),
    ] {
        computer.register(path);
    }
    let submodule = Origin::Submodule;
    assert_eq!(
        computer.origins(),
        [
            submodule.clone(),
            submodule.clone(),
            submodule.clone(),
            submodule.clone(),
            address()
        ]
    );

    // Taken out of the checkout, its repository is still a submodule's.
    git(&outer, &["submodule", "deinit", "-q", "-f", "lib"]);
    assert_eq!(computer.origins()[..2], [Origin::Folder, submodule]);
}

#[test]
fn an_ssh_host_is_who_its_configuration_says() {
    let mut computer = Computer::new();
    computer.program(
        "ssh",
        "printf 'user git\\nhostname github.com\\nport 22\\n'",
    );
    computer.project("app", "git@work:Acme/App.git");
    computer.project("again", "git@work:acme/again");
    let own = computer.project("own", "git@work:acme/app");
    git(&own, &["config", "core.sshCommand", "ssh -F other"]);
    let origins = computer.origins();
    assert_eq!(origins[0], address());
    assert_eq!(origins[2], Origin::Unresolved("acme/app".into()));
    // One address is asked about once, however many projects have it.
    assert_eq!(computer.asked().matches("ssh -G").count(), 1);
}

#[test]
fn a_read_that_hangs_is_ended_and_joins_nothing() {
    let mut computer = Computer::new();
    computer.project("app", URL);
    computer.program("git", "exec sleep 60");
    computer.short = Duration::from_millis(200);
    let began = Instant::now();
    assert_eq!(computer.origins(), [Origin::Unread]);
    assert!(began.elapsed() < Duration::from_secs(30));
    // Nor is it tried again with every other project's change.
    computer.asked();
    assert_eq!(computer.origins(), [Origin::Unread]);
    assert_eq!(computer.asked(), "");
}

#[test]
fn a_read_cut_short_is_not_remembered() {
    let mut computer = Computer::new();
    computer.project("app", URL);
    computer.cancel.cancel();
    assert_eq!(computer.origins(), [Origin::Unread]);
    computer.cancel = CancellationToken::new();
    assert_eq!(computer.origins(), [address()]);
}

#[test]
fn a_commit_does_not_walk_the_history_again() {
    let mut computer = Computer::new();
    let app = computer.project("app", URL);
    let other = computer.project("other", "https://github.com/acme/other");
    let first = git(&app, &["rev-parse", "HEAD"]);
    assert_eq!(computer.history(false), History::Unread);
    assert!(
        !computer.asked().contains("rev-list"),
        "nobody asked for it"
    );

    computer.histories.insert(app.clone());
    assert_eq!(computer.history(false), roots(&[&first]));
    computer.asked();
    let second = commit(&app);
    assert_eq!(computer.history(false), roots(&[&first]));
    assert_eq!(computer.asked(), "");

    // Looked at again, only what is new is walked.
    assert_eq!(computer.history(true), roots(&[&first]));
    assert!(computer.asked().contains(&format!("{second}\n^{first}\n")));

    git(&app, &["checkout", "-q", "--orphan", "separate"]);
    let separate = commit(&app);
    assert_eq!(computer.history(true), roots(&[&first, &separate]));
    // A branch that is gone may take the first commit it had with it.
    git(&app, &["checkout", "-q", "main"]);
    git(&app, &["branch", "-q", "-D", "separate"]);
    assert_eq!(computer.history(true), roots(&[&first]));

    // Another's history isn't read. A closed project's is once it is asked for,
    // as it may be a second clone.
    computer.asked();
    assert!(
        !computer
            .read(true)
            .iter()
            .any(|project| { project.path == other && project.history != History::Unread })
    );
    computer.projects[0].closed = true;
    let projects = computer.read(true);
    assert!(projects[0].closed);
    assert_eq!(projects[0].history, roots(&[&first]));
}

/// Neither the path nor the number of a computer's projects hides a clone.
#[test]
fn a_project_that_cannot_be_listed_is_read_all_the_same() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};

    let mut computer = Computer::new();
    let app = computer.project("app", URL);
    let other = computer.project("other", "http://example.com/app");
    let unnamed = other.with_file_name(OsString::from_vec(b"other-\xff".to_vec()));
    if fs::rename(&other, &unnamed).is_err() {
        return; // Not every file system takes such a name.
    }
    let first = git(&unnamed, &["rev-parse", "HEAD"]);
    computer.projects[1].path = unnamed;
    computer.projects[1].listed = false;
    let left_out = |history| {
        BTreeSet::from([LeftOut {
            origin: Origin::Unlisted,
            history,
        }])
    };
    let (told, left) = computer.read_all(false);
    assert_eq!(told.len(), 1);
    assert_eq!(left, left_out(History::Unread));
    // Nobody can ask for its history by name, so any history asks for it.
    computer.histories.insert(app);
    assert_eq!(computer.read_all(false).1, left_out(roots(&[&first])));
}

/// An agent that commits and fetches all day has nothing read here.
#[test]
fn nothing_a_commit_or_a_fetch_writes_is_watched() {
    let mut computer = Computer::new();
    let app = computer.project("app", URL);
    let other = computer.project("other", "https://github.com/acme/other");
    let watched = || {
        let own = computer.directory.path().canonicalize().unwrap();
        let files: Vec<_> = watched(&computer.projects)
            .iter()
            .map(|target| target.path().to_owned())
            .filter(|path| path.starts_with(&own))
            .collect();
        assert_eq!(files.len(), 6);
        stamps(&files)
    };
    let before = watched();
    commit(&app);
    let from = format!("file://{}", other.display());
    let into = "+main:refs/remotes/origin/main";
    git(&app, &["fetch", "-q", &from, into]);
    git(&app, &["checkout", "-q", "-b", "topic"]);
    assert_eq!(watched(), before);
}

#[test]
fn a_clone_made_shallow_no_longer_tells_its_history() {
    let mut computer = Computer::new();
    let app = computer.project("app", URL);
    commit(&app);
    let from = format!("file://{}", app.display());
    git(&app, &["clone", "-q", &from, "../clone"]);
    let clone = computer.path("clone");
    git(&clone, &["remote", "set-url", "origin", URL]);
    computer.projects.clear();
    computer.register(clone.clone());
    computer.histories.insert(clone.clone());
    let first = git(&app, &["rev-parse", "HEAD~1"]);
    assert_eq!(computer.history(false), roots(&[&first]));
    git(&clone, &["fetch", "-q", "--depth=1", &from, "main"]);
    assert_eq!(computer.history(false), History::Shallow);
}

#[test]
fn a_password_in_an_origin_is_in_no_reply_or_log() {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    crate::test_tracing::with_thread_subscriber(subscriber, || {
        let mut computer = Computer::new();
        computer.project("app", "https://person:s3cret@github.com/acme/app");
        computer.project("own", "https://person:s3cret@example.com/acme/app");
        let told = computer.read(false);
        assert_eq!(told[0].origin, address());
        assert!(!format!("{told:?}").contains("s3cret"));

        // Nor when Git, which names the address, fails or doesn't end.
        for end in ["exit 128", "exec sleep 60"] {
            computer.short = Duration::from_secs(2);
            computer.program("git", &format!("echo 'https://person:s3cret@x' >&2\n{end}"));
            let told = computer.read(true);
            assert_eq!(told[0].origin, Origin::Unread);
            assert!(!format!("{told:?}").contains("s3cret"));
        }
        tracing::debug!("the end");
    });
    let logged = String::from_utf8(lock(&log.0).clone()).unwrap();
    assert!(logged.contains("the end"));
    assert!(
        !logged.contains("s3cret") && !logged.contains("person"),
        "{logged}"
    );
}
