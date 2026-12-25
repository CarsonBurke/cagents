#![cfg(target_os = "linux")]
//! `cagents daemon language-server`, as a window on another computer uses it
//! over SSH: a greeting, one request on stdin, a marked reply, then the server's
//! own bytes.

use crate::startup_environment::Home;
use cagents::language_server::{MARKER, Reply, Request, write_chunks, write_heartbeat};
use std::{
    fs,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    output: mpsc::Receiver<Vec<u8>>,
    received: Vec<u8>,
}

impl Helper {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .args(["daemon", "language-server"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0; 8192];
            while let Ok(count @ 1..) = stdout.read(&mut buffer) {
                if sender.send(buffer[..count].to_vec()).is_err() {
                    return;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            output,
            received: Vec::new(),
        }
    }

    fn reply(&mut self) -> Reply {
        let line = self.line();
        serde_json::from_str(line.strip_prefix(MARKER).expect("a marked reply")).unwrap()
    }

    fn request(&mut self, request: &Request) -> Reply {
        assert_eq!(self.reply(), Reply::Listening);
        let mut line = serde_json::to_vec(request).unwrap();
        line.push(b'\n');
        self.stdin.as_mut().unwrap().write_all(&line).unwrap();
        self.reply()
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        while self.received.len() < count {
            self.receive();
        }
        self.received.drain(..count).collect()
    }

    fn line(&mut self) -> String {
        loop {
            if let Some(end) = self.received.iter().position(|byte| *byte == b'\n') {
                let line = self.take(end + 1);
                return String::from_utf8(line).unwrap().trim_end().to_owned();
            }
            self.receive();
        }
    }

    fn receive(&mut self) {
        let bytes = self
            .output
            .recv_timeout(TIMEOUT)
            .expect("the helper ended or stopped answering");
        self.received.extend(bytes);
    }

    fn exits(&mut self) -> bool {
        until(|| self.child.try_wait().unwrap().is_some())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Its input ending is what lets the helper end its server too.
        self.stdin = None;
        if !self.exits() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Whether `pid` still runs. One that ended may stay a zombie until whatever
/// it was handed to reaps it.
fn runs(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| !rest.trim_start().starts_with(['Z', 'X']))
    })
}

/// The helper's command with its login `PATH` already known, so no case runs
/// the login shell of the person testing.
fn command(home: &Home) -> Command {
    let mut command = home.command(Path::new(env!("CARGO_BIN_EXE_cagents")));
    command.env("CAGENTS_LOGIN_PATH_ADOPTED", "1");
    command
}

fn serve(command: &[&str], root: &Path) -> Request {
    Request::Start {
        command: command.iter().map(|word| (*word).to_owned()).collect(),
        root: root.to_owned(),
    }
}

#[test]
fn a_window_can_ask_which_folder_a_server_runs_in() {
    let home = Home::new();
    let worktree = home.path().join("project");
    fs::create_dir_all(worktree.join("package/src")).unwrap();
    fs::write(worktree.join("package/marker.toml"), "").unwrap();
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&worktree, &link).unwrap();
    let worktree = worktree.canonicalize().unwrap();
    assert_eq!(
        Helper::start(&mut command(&home)).request(&Request::FindRoot {
            worktree: link,
            path: "package/src/file.txt".into(),
            markers: vec!["marker.toml".into()],
        }),
        Reply::Root {
            root: worktree.join("package"),
            worktree,
        }
    );
}

#[test]
fn a_program_is_never_taken_from_the_project() {
    let home = Home::new();
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    let program = project.join("cagents-fixture-server");
    fs::write(&program, "#!/bin/sh\nexec cat\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = command(&home);
    // An empty and a relative entry both name the working directory.
    command
        .env("PATH", ":.:/usr/bin:/bin")
        .current_dir(&project);
    assert_eq!(
        Helper::start(&mut command).request(&serve(&["cagents-fixture-server"], &project)),
        Reply::Missing {
            program: "cagents-fixture-server".into()
        }
    );
}

#[test]
fn a_server_gets_exactly_the_bytes_the_window_sent() {
    let home = Home::new();
    let mut helper = Helper::start(&mut command(&home));
    assert_eq!(
        helper.request(&serve(&["sh", "-c", "pwd; exec cat"], home.path())),
        Reply::Ready
    );
    assert_eq!(
        Path::new(&helper.line()),
        home.path().canonicalize().unwrap()
    );
    let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(200_000).collect();
    let stdin = helper.stdin.as_mut().unwrap();
    for part in bytes.chunks(70_001) {
        write_chunks(stdin, part).unwrap();
        write_heartbeat(stdin).unwrap();
    }
    assert!(helper.take(bytes.len()) == bytes, "the bytes changed");
    helper.stdin = None;
    assert!(helper.exits(), "the helper outlived its input");
    assert!(helper.child.wait().unwrap().success());
}

#[test]
fn the_server_and_what_it_started_end_with_the_windows_input() {
    let home = Home::new();
    let mut helper = Helper::start(&mut command(&home));
    // The server ignores its input ending and being asked to stop, and so
    // does the process it started.
    let script = "trap '' TERM HUP; sleep 600 & echo $$ $!; while :; do sleep 600; done";
    assert_eq!(
        helper.request(&serve(&["sh", "-c", script], home.path())),
        Reply::Ready
    );
    let started: Vec<u32> = helper
        .line()
        .split(' ')
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(started.len(), 2);
    assert!(started.iter().all(|pid| runs(*pid)));
    helper.stdin = None;
    assert!(helper.exits(), "the helper outlived its input");
    for pid in started {
        assert!(until(|| !runs(pid)), "process {pid} outlived the helper");
    }
}

#[test]
fn an_unread_stderr_does_not_keep_a_server_running() {
    let home = Home::new();
    let (unread, stderr) = cagents::descriptor::pipe(false).unwrap();
    // SAFETY: F_GETPIPE_SZ takes no argument, and the descriptor is open.
    let room = unsafe { libc::fcntl(stderr.as_raw_fd(), libc::F_GETPIPE_SZ) };
    let mut stderr = fs::File::from(stderr);
    // Full, so that anything written after this waits for a reader.
    stderr
        .write_all(&vec![0; usize::try_from(room).unwrap()])
        .unwrap();
    let mut command = command(&home);
    command.stderr(stderr);
    let mut helper = Helper::start(&mut command);
    assert_eq!(
        helper.request(&serve(
            &["sh", "-c", "echo $$; exec sleep 600"],
            home.path()
        )),
        Reply::Ready
    );
    let server = helper.line().parse().unwrap();
    // No chunk is this long, which is worth a message.
    helper
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&u32::MAX.to_be_bytes())
        .unwrap();
    assert!(helper.exits(), "the helper waited for stderr");
    assert!(!runs(server), "the server outlived the helper");
    drop(unread);
}

#[test]
fn an_agent_cannot_start_a_server() {
    let home = Home::new();
    let started = home.path().join("started");
    let script = format!("touch '{}'", started.display());
    let mut request = serde_json::to_vec(&serve(&["sh", "-c", &script], home.path())).unwrap();
    request.push(b'\n');
    let mut child = command(&home)
        .args(["daemon", "language-server"])
        .env(cagents::agent_execution::AUTHORITY_ENV, "planted")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It may refuse before it reads anything.
    let _ = child.stdin.take().unwrap().write_all(&request);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!started.exists());
}
