#![cfg(target_os = "linux")]
//! `cagentsd --start-in DIR` serves the copies in DIR and touches nothing of
//! the person's.

use std::{
    fs,
    io::Read as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use cagents::{control::ControlClient, terminal_ipc::any_version::hello};

const PATIENCE: Duration = Duration::from_secs(30);

/// The person's directories, and one for copies.
struct Computer {
    root: tempfile::TempDir,
}

/// Those that `--start-in` must leave empty.
const THEIRS: [&str; 7] = ["home", "data", "config", "state", "cache", "tmp", "run"];

impl Computer {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let copies = ["copies", "copies/data", "copies/run"];
        for directory in THEIRS.into_iter().chain(copies) {
            let directory = root.path().join(directory);
            fs::create_dir(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    /// A service on what is in `directory`, whose standard input stays open.
    fn start_in(&self, directory: &Path) -> Service {
        Service(self.starting_in(directory).spawn().unwrap())
    }

    fn starting_in(&self, directory: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagentsd"));
        command
            .arg("--start-in")
            .arg(directory)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/false")
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("TMPDIR", self.path("tmp"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .current_dir(self.root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        command
    }

    fn assert_untouched(&self) {
        for directory in THEIRS {
            let found: Vec<_> = fs::read_dir(self.path(directory))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(found, Vec::<PathBuf>::new());
        }
    }
}

struct Service(Child);

impl Service {
    fn ended(&mut self) -> std::process::ExitStatus {
        let until = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < until, "the service goes on");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The processes that `pid` started, by their IDs.
fn children(pid: u32) -> String {
    fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .map(|task| fs::read_to_string(task.unwrap().path().join("children")).unwrap_or_default())
        .collect()
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_start_on_copies_serves_a_window_and_keeps_to_them() {
    let computer = Computer::new();
    let copies = computer.path("copies");
    let socket = copies.join("run/cagentsd.sock");
    // Once from the copies alone, and once more after it was killed.
    for _ in 0..2 {
        let mut service = computer.start_in(&copies);
        let until = Instant::now() + PATIENCE;
        while !hello(&socket, until).is_ok_and(|hello| hello.serving) {
            assert_eq!(service.0.try_wait().unwrap(), None);
            assert!(Instant::now() < until, "it never served");
            thread::sleep(Duration::from_millis(20));
        }
        let mut window = ControlClient::connect(&socket).unwrap();
        window.read_workspace_model().unwrap();
        assert!(window.list().unwrap().is_empty());
        assert_eq!(children(service.0.id()), "");
    }
    assert!(fs::read_dir(copies.join("data")).unwrap().next().is_some());
    computer.assert_untouched();

    // It ends with whoever asked.
    let mut service = computer.start_in(&copies);
    drop(service.0.stdin.take());
    service.ended();
}

#[test]
fn a_start_on_copies_refuses_what_is_saved_here() {
    let computer = Computer::new();
    // Data as a service here would keep it, reached as a copy would be.
    let saved = computer
        .path("data")
        .join(cagents::instance::storage_name());
    fs::create_dir(&saved).unwrap();
    let copies = computer.path("copies/data");
    fs::remove_dir(&copies).unwrap();
    std::os::unix::fs::symlink(&saved, &copies).unwrap();
    let mut service = computer.start_in(&computer.path("copies"));
    assert_eq!(service.ended().code(), Some(1));
    assert!(fs::read_dir(&saved).unwrap().next().is_none());
}

#[test]
fn a_start_on_copies_names_what_it_cannot_open() {
    let computer = Computer::new();
    let copies = computer.path("copies");
    // The ordinary start would put an empty store in its place.
    let schedules = copies.join("data/schedules.sqlite3");
    let garbage = "no database ".repeat(1000);
    fs::write(&schedules, &garbage).unwrap();
    fs::set_permissions(&schedules, fs::Permissions::from_mode(0o600)).unwrap();
    let mut command = computer.starting_in(&copies);
    let mut service = Service(command.stderr(Stdio::piped()).spawn().unwrap());
    assert_eq!(service.ended().code(), Some(1));
    let mut said = String::new();
    let mut errors = service.0.stderr.take().unwrap();
    errors.read_to_string(&mut said).unwrap();
    assert!(said.contains("schedules.sqlite3 can't be opened"), "{said}");
    assert_eq!(fs::read_to_string(&schedules).unwrap(), garbage);
    computer.assert_untouched();
}
