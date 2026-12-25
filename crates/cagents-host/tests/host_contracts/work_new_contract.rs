//! `cagents work new` against a daemon of its own: where the worktree goes,
//! what starts it, what its setup does and what a stopped command leaves.
use crate::{
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment, capture},
};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(90);

/// The person's own shell, whatever runs these tests.
const PERSON: PrivateEnvironment = PrivateEnvironment {
    inherit_authority: false,
    ..DEFAULT_CLI_ENVIRONMENT
};

const DAEMON: PrivateEnvironment = PrivateEnvironment {
    adopted_path: true,
    ..PERSON
};

struct Project {
    fixture: PrivateHostFixture,
    path: PathBuf,
}

impl Project {
    /// A repository with one commit, not open anywhere yet.
    fn new() -> Self {
        let fixture = PrivateHostFixture::new_unstarted(Options {
            daemon_environment: DAEMON,
            cli_environment: PERSON,
            readiness_timeout: Duration::from_secs(30),
            command_timeout: TIMEOUT,
            close_timeout: Duration::from_secs(20),
        });
        fixture.init_project("main", true);
        let path = fixture.root.path().join("project");
        Self { fixture, path }
    }

    fn open(mut self) -> Self {
        self.fixture.start_daemon();
        self.fixture
            .cli(&["project", "open", self.path.to_str().unwrap()]);
        self
    }

    fn git(&self, arguments: &[&str]) -> String {
        let git = DAEMON
            .spec(self.fixture.root.path(), Path::new("/usr/bin/git"))
            .cwd(&self.path)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(arguments.iter().copied());
        let output = capture(git, Instant::now() + TIMEOUT).unwrap();
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A remote with the project's `main`, already fetched.
    fn add_origin(&self) -> PathBuf {
        let remote = self.fixture.root.path().join("remote.git");
        let path = remote.to_str().unwrap();
        self.git(&["init", "--quiet", "--bare", "--template=", path]);
        self.git(&["remote", "add", "origin", path]);
        self.git(&["push", "--quiet", "origin", "main"]);
        self.git(&["fetch", "--quiet", "origin"]);
        remote
    }

    fn arguments<'a>(&'a self, rest: &[&'a str]) -> Vec<&'a str> {
        let project = self.path.to_str().unwrap();
        let mut arguments = vec!["work", "new", "--project", project];
        arguments.extend(rest);
        arguments
    }

    fn new_worktree(&self, rest: &[&str]) -> Value {
        self.fixture.cli(&self.arguments(rest))
    }

    /// The error a refused command reports, which leaves standard output
    /// empty for a script that reads the path from it.
    fn refused(&self, rest: &[&str]) -> Value {
        let output = self.fixture.output(&self.arguments(rest));
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let response: Value = serde_json::from_slice(&output.stderr).unwrap();
        response["error"].clone()
    }

    fn setup_file(&self, content: &str) {
        fs::create_dir_all(self.path.join(".cagents")).unwrap();
        fs::write(self.path.join(".cagents/worktree.toml"), content).unwrap();
    }
}

fn path(data: &Value) -> PathBuf {
    data["path"].as_str().unwrap().into()
}

#[test]
fn work_new_makes_a_worktree_where_the_settings_say() {
    let project = Project::new();
    let places = project.fixture.root.path().join("places");
    let settings = project
        .fixture
        .root
        .path()
        .join("config")
        .join(cagents::instance::storage_name());
    fs::create_dir_all(&settings).unwrap();
    fs::write(
        settings.join("settings.toml"),
        format!("managed_worktree_directory = {places:?}\n"),
    )
    .unwrap();
    project.git(&["branch", "waiting"]);
    let project = project.open();
    let head = project.git(&["rev-parse", "main"]);

    let made = project.new_worktree(&["fix/login"]);
    let login = places.join("fix/login");
    assert_eq!(path(&made), login, "{made}");
    assert_eq!(made["branch"], "fix/login");
    assert_eq!(made["head"], head.as_str());
    assert_eq!(made["warnings"], serde_json::json!([]));
    assert_eq!(made["setup"]["status"], "none");
    let checked_out = ["-C", login.to_str().unwrap(), "branch", "--show-current"];
    assert_eq!(project.git(&checked_out), "fix/login");

    // One that has a worktree says where, and changes nothing.
    let worktrees = project.git(&["worktree", "list"]);
    let refused = project.refused(&["fix/login"]);
    assert_eq!(refused["kind"], "work_new_checked_out");
    assert_eq!(refused["details"]["path"], login.to_str().unwrap());
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains(login.to_str().unwrap()), "{message}");
    assert_eq!(project.git(&["worktree", "list"]), worktrees);

    // One that exists without a worktree is checked out as it is, so it can't
    // be given a base.
    let refused = project.refused(&["waiting", "--base", "main"]);
    assert_eq!(refused["kind"], "work_new_refused");
    let waiting = project.new_worktree(&["waiting"]);
    assert_eq!(waiting["branch"], "waiting");
    assert_eq!(path(&waiting), places.join("waiting"));

    // A base that is only blank, as from an unset variable, isn't the default.
    for base in ["", " "] {
        let refused = project.refused(&["blank", "--base", base]);
        assert_eq!(refused["kind"], "usage");
    }
    assert!(!places.join("blank").exists());

    // Without --json, only the path is printed, so `cd "$(…)"` works.
    let arguments = project.arguments(&["plain"]);
    let command = PERSON
        .spec(project.fixture.root.path(), crate::cli::cagents())
        .args(arguments);
    let output = capture(command, Instant::now() + TIMEOUT).unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n", places.join("plain").display())
    );
}

/// A removal and a listing find what `work new` made.
#[test]
fn work_list_and_rm_know_a_new_worktree() {
    let project = Project::new().open();
    let made = path(&project.new_worktree(&["short"]));
    let root = project.path.to_str().unwrap();
    let listed = project
        .fixture
        .cli(&["work", "list", "--fresh", "--project", root]);
    assert!(
        listed.to_string().contains(made.to_str().unwrap()),
        "{listed}"
    );
    let plan = project
        .fixture
        .cli(&["work", "rm", "short", "--project", root, "--dry-run"]);
    assert_eq!(plan["plan"]["inspection"]["path"], made.to_str().unwrap());
    assert!(made.join(".git").is_file());
}

#[test]
fn work_new_runs_setup_commands_only_once_they_are_trusted() {
    let project = Project::new();
    fs::write(project.path.join(".env"), "KEY=1").unwrap();
    project.setup_file("copy = [\".env\"]\nsetup = [\"echo made > ran\"]\n");
    let project = project.open();

    let made = project.new_worktree(&["untrusted"]);
    let worktree = path(&made);
    assert_eq!(made["setup"]["status"], "needs_trust", "{made}");
    assert_eq!(made["setup"]["commands"][0], "echo made > ran");
    assert_eq!(made["setup"]["copied"][0], ".env");
    assert_eq!(fs::read(worktree.join(".env")).unwrap(), b"KEY=1");
    assert!(!worktree.join("ran").exists());

    let root = project.path.to_str().unwrap();
    let trust = ["work", "setup", "trust", "--project", root];
    project.fixture.cli(&trust);
    let made = project.new_worktree(&["trusted"]);
    assert_eq!(made["setup"]["status"], "done", "{made}");
    assert_eq!(fs::read(path(&made).join("ran")).unwrap(), b"made\n");

    let made = project.new_worktree(&["bare", "--no-setup"]);
    assert_eq!(made["setup"]["status"], "skipped", "{made}");
    assert!(!path(&made).join(".env").exists());
    assert!(!path(&made).join("ran").exists());

    // A failure says so without taking the worktree away.
    project.setup_file("setup = [\"echo broken >&2; exit 3\"]\n");
    project.fixture.cli(&trust);
    let refused = project.refused(&["failing"]);
    assert_eq!(refused["kind"], "work_new_setup_failed");
    assert_eq!(refused["details"]["setup"]["stderr"], "broken\n");
    assert!(path(&refused["details"]).join(".git").is_file());

    // A file that can't be read is found before anything is made.
    project.setup_file("setup = nonsense");
    let worktrees = project.git(&["worktree", "list"]);
    assert_eq!(project.refused(&["unread"])["kind"], "work_setup");
    assert_eq!(project.git(&["worktree", "list"]), worktrees);
    project.new_worktree(&["unread", "--no-setup"]);
}

/// A script's `while read` loop goes on with its next line.
#[test]
fn setup_commands_leave_the_input_of_their_script_alone() {
    let project = Project::new();
    project.setup_file("setup = [\"cat > seen\"]\n");
    let project = project.open();
    let root = project.path.to_str().unwrap();
    project
        .fixture
        .cli(&["work", "setup", "trust", "--project", root]);
    // Without --json, which lets the commands print as they run.
    let command = PERSON
        .spec(project.fixture.root.path(), crate::cli::cagents())
        .args(project.arguments(&["looped"]))
        .stdin("next\n");
    let output = capture(command, Instant::now() + TIMEOUT).unwrap();
    assert!(output.status.success(), "{output:?}");
    let made = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end());
    assert_eq!(fs::read(made.join("seen")).unwrap(), b"");
}

/// `origin/foo` checks out the local `foo`, whose own commits a script must
/// not be told are new.
#[test]
fn work_new_for_a_remote_branch_keeps_what_the_local_one_is_ahead() {
    let project = Project::new();
    project.add_origin();
    project.git(&["push", "--quiet", "origin", "main:refs/heads/foo"]);
    let ahead = project.git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit-tree",
        "main^{tree}",
        "-p",
        "main",
        "-m",
        "ahead",
    ]);
    project.git(&["branch", "--no-track", "foo", &ahead]);
    let project = project.open();

    let made = project.new_worktree(&["origin/foo"]);
    assert_eq!(made["branch"], "foo");
    assert_eq!(made["head"], ahead.as_str());
    assert_eq!(project.git(&["rev-parse", "foo"]), ahead);
    for claim in ["new_branch", "base"] {
        assert!(made.get(claim).is_none(), "{made}");
    }
}

#[test]
fn work_new_without_a_connection_starts_from_the_last_fetch() {
    let project = Project::new();
    let remote = project.add_origin();
    fs::rename(&remote, remote.with_extension("away")).unwrap();
    let head = project.git(&["rev-parse", "origin/main"]);
    let project = project.open();

    let made = project.new_worktree(&["offline"]);
    assert_eq!(made["head"], head.as_str());
    // First, as it says what the worktree holds.
    let warning = made["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("starts from the copy fetched earlier"),
        "{made}"
    );
}

/// An agent's shell names its authority, and the daemon decides by that what
/// it may create. One it doesn't know creates nothing.
#[test]
fn work_new_inside_a_session_goes_by_its_authority() {
    let project = Project::new().open();
    let worktrees = project.git(&["worktree", "list"]);
    let command = PERSON
        .spec(project.fixture.root.path(), crate::cli::cagents())
        .arg("--json")
        .args(project.arguments(&["mine"]))
        .env(cagents::agent_execution::AUTHORITY_ENV, "unknown");
    let output = capture(command, Instant::now() + TIMEOUT).unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(project.git(&["worktree", "list"]), worktrees);
}

/// The daemon finishes a worktree whose command was stopped midway.
#[test]
fn a_stopped_work_new_leaves_a_whole_worktree() {
    fn wait_for(what: &str, mut happened: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !happened() {
            assert!(Instant::now() < deadline, "no {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let project = Project::new();
    let root = project.fixture.root.path().to_owned();
    let hooks = project.path.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    // Holds Git up until told, for at most a minute.
    let script = format!(
        "#!/bin/sh\ncd '{}' || exit 1\n: > began\nn=0\n\
         while [ ! -e go ] && [ \"$n\" -lt 600 ]; do sleep 0.1; n=$((n + 1)); done\n",
        root.display()
    );
    fs::write(&hook, script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let project = project.open();

    let mut command = PERSON
        .command(&root, crate::cli::cagents())
        .args(project.arguments(&["stopped"]))
        .spawn()
        .unwrap();
    wait_for("checkout", || root.join("began").exists());
    command.kill().unwrap();
    command.wait().unwrap();
    fs::write(root.join("go"), "").unwrap();

    // Git's record is locked for as long as the creation isn't settled.
    let worktree = project.path.join(".worktrees/stopped");
    wait_for("settled worktree", || {
        let listed = project.git(&["worktree", "list", "--porcelain"]);
        listed.contains(worktree.to_str().unwrap()) && !listed.contains("\nlocked")
    });
    let refused = project.refused(&["stopped"]);
    assert_eq!(refused["kind"], "work_new_checked_out");
    assert_eq!(
        project.git(&["-C", worktree.to_str().unwrap(), "status", "--porcelain"]),
        ""
    );
}
