//! Shared lifecycle for private daemon integration tests.
use super::{
    hosted_agent_cleanup,
    private_cli_capture::{self, PrivateEnvironment},
};
use serde_json::Value;
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::Path,
    process::{Child, Command, ExitStatus, Output},
    thread,
    time::{Duration, Instant},
};

#[path = "../../../../tests/support/retained_fixture.rs"]
pub(super) mod retained_fixture;

pub(super) struct Options {
    pub daemon_environment: PrivateEnvironment,
    pub cli_environment: PrivateEnvironment,
    pub readiness_timeout: Duration,
    pub command_timeout: Duration,
    pub close_timeout: Duration,
}

pub(super) struct PrivateHostFixture {
    pub root: tempfile::TempDir,
    daemon: Option<Child>,
    agents: hosted_agent_cleanup::Agents,
    options: Options,
}

impl PrivateHostFixture {
    pub fn new_unstarted(options: Options) -> Self {
        // On macOS, `$TMPDIR` (`/var/folders/.../T/`) plus the fixture socket
        // name can exceed Darwin's 104-byte `SUN_LEN`.
        #[cfg(target_os = "macos")]
        let parent = Path::new("/tmp").canonicalize().unwrap();
        #[cfg(not(target_os = "macos"))]
        let parent = std::env::temp_dir().canonicalize().unwrap();
        Self::new_unstarted_in(&parent, options)
    }

    pub fn new_unstarted_in(parent: &Path, options: Options) -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.path().join(".cagents-fixture-root"), "").unwrap();
        for directory in [
            "home", "run", "data", "config", "cache", "tmp", "project", "bin/lib",
        ] {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        fs::set_permissions(root.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.path().join("bin/lib/fixture-home.sh"),
            include_str!("../../../../tests/fixtures/lib/fixture-home.sh"),
        )
        .unwrap();
        Self {
            root,
            daemon: None,
            agents: Default::default(),
            options,
        }
    }

    pub fn init_project(&self, branch: &str, commit: bool) {
        let command = self
            .options
            .daemon_environment
            .spec(self.root.path(), Path::new("/usr/bin/git"))
            .cwd(self.root.path().join("project"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        let deadline = Instant::now() + self.options.command_timeout;
        let initialized = private_cli_capture::capture(
            command
                .clone()
                .args(["init", "--quiet", "--template="])
                .arg(format!("--initial-branch={branch}")),
            deadline,
        )
        .unwrap();
        assert!(
            initialized.status.success(),
            "private Git setup: {initialized:?}"
        );
        if commit {
            let output = private_cli_capture::capture(
                command.args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "fixture",
                ]),
                deadline,
            )
            .unwrap();
            assert!(output.status.success(), "private Git setup: {output:?}");
        }
    }

    pub fn start_daemon(&mut self) {
        self.start_daemon_with(|_| {});
    }

    pub fn start_daemon_with(&mut self, configure: impl FnOnce(&mut Command)) {
        let mut command = self
            .options
            .daemon_environment
            .command(self.root.path(), super::cli::cagentsd());
        configure(&mut command);
        self.start_command(command)
            .unwrap_or_else(|error| panic!("{error}"));
    }

    pub(super) fn start_command(&mut self, mut command: Command) -> Result<(), String> {
        if self.daemon.is_some() && !self.daemon_exited().map_err(|error| error.to_string())? {
            return Err("cannot replace a live private daemon".into());
        }
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.path().join("daemon.log"))
            .map_err(|error| format!("open private daemon log: {error}"))?;
        let log_start = log.metadata().map_err(|error| error.to_string())?.len();
        self.daemon = Some(
            command
                .stdout(log.try_clone().map_err(|error| error.to_string())?)
                .stderr(log)
                .spawn()
                .map_err(|error| format!("spawn private daemon: {error}"))?,
        );
        let deadline = Instant::now() + self.options.readiness_timeout;
        self.wait_for_daemon(deadline).map_err(|error| {
            format!(
                "{error}\nprivate daemon log:\n{}",
                self.daemon_log(log_start)
            )
        })
    }

    fn daemon_log(&self, start: u64) -> String {
        let mut bytes = Vec::new();
        if let Ok(mut file) = fs::File::open(self.root.path().join("daemon.log"))
            && file.seek(SeekFrom::Start(start)).is_ok()
        {
            let _ = file.take(32 * 1024).read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(super) fn ready_status(response: &Value) -> bool {
        // A live process may not have bound its endpoint yet.
        response["ok"] == true
            && response["data"]["running"] == true
            && response["data"]["daemon_version"]
                .as_str()
                .is_some_and(|version| !version.is_empty())
    }

    pub(super) fn socket_path(&self) -> std::path::PathBuf {
        self.root
            .path()
            .join("run")
            .join(cagents::instance::RUNTIME_SUBDIRECTORY)
            .join(cagents::terminal_ipc::SOCKET_FILE_NAME)
    }

    pub(super) fn socket_has_owned_peer(
        socket: &Path,
        child: u32,
        deadline: Instant,
    ) -> Result<bool, String> {
        let stream = match cagents::descriptor::with_socket_address(socket, |address| {
            cagents::control::connect_control_socket(
                address,
                deadline.saturating_duration_since(Instant::now()),
            )
        }) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(format!("connect to private daemon socket: {error}")),
        };
        let peer = cagents::daemon::peer_credentials(&stream)
            .map_err(|error| format!("identify private daemon socket peer: {error}"))?;
        if peer.pid != child || peer.uid != cagents::daemon::current_uid() {
            return Err(format!(
                "private daemon socket belongs to pid {} uid {}; expected owned child {child}\n{}",
                peer.pid,
                peer.uid,
                Self::listener_holders(socket, peer.pid),
            ));
        }
        Ok(true)
    }

    /// Who keeps the listener at `socket` open, and whether `listened`, the
    /// process that made it listen, still runs: a listener outlives its
    /// process only in a descriptor another holds.
    fn listener_holders(socket: &Path, listened: u32) -> String {
        let field = |pid: &str, name: &str| {
            fs::read_to_string(format!("/proc/{pid}/{name}"))
                .map(|text| text.replace('\0', " ").trim().to_owned())
                .unwrap_or_else(|error| format!("<{error}>"))
        };
        let mut report = format!(
            "pid {listened} that listened: {}\n",
            field(&listened.to_string(), "stat")
        );
        let path = socket.to_string_lossy();
        let inodes: Vec<String> = fs::read_to_string("/proc/net/unix")
            .unwrap_or_default()
            .lines()
            .filter(|line| line.ends_with(&*path))
            .filter_map(|line| line.split_whitespace().nth(6).map(str::to_owned))
            .collect();
        report.push_str(&format!("listening inodes at {path}: {inodes:?}\n"));
        let Ok(processes) = fs::read_dir("/proc") else {
            return report;
        };
        for process in processes.flatten() {
            let pid = process.file_name().to_string_lossy().into_owned();
            let Ok(descriptors) = fs::read_dir(process.path().join("fd")) else {
                continue;
            };
            for descriptor in descriptors.flatten() {
                let Ok(target) = fs::read_link(descriptor.path()) else {
                    continue;
                };
                let target = target.to_string_lossy();
                if inodes
                    .iter()
                    .any(|inode| target == format!("socket:[{inode}]"))
                {
                    report.push_str(&format!(
                        "held as fd {} by {}: {}\n  stat {}\n  wchan {}\n",
                        descriptor.file_name().to_string_lossy(),
                        pid,
                        field(&pid, "cmdline"),
                        field(&pid, "stat"),
                        field(&pid, "wchan"),
                    ));
                }
            }
        }
        report
    }

    fn verify_running_child(&mut self) -> Result<(), String> {
        match self.daemon.as_mut().unwrap().try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => Err(format!("private daemon exited before readiness: {status}")),
            Err(error) => Err(format!("could not inspect private daemon: {error}")),
        }
    }

    fn wait_for_daemon(&mut self, deadline: Instant) -> Result<(), String> {
        let socket = self.socket_path();
        let child = self.daemon_pid();
        let mut last_status = None;
        loop {
            self.verify_running_child()?;
            if Self::socket_has_owned_peer(&socket, child, deadline)? {
                // Status proves a request was served. Check the socket peer
                // before and after that RPC so another process cannot supply
                // readiness for the child this fixture owns.
                let result = private_cli_capture::capture(
                    self.cli_spec(&["--no-start", "daemon", "status"]),
                    deadline,
                );
                self.verify_running_child()?;
                let ready = result.as_ref().is_ok_and(|output| {
                    output.status.success()
                        && serde_json::from_slice::<Value>(&output.stdout).is_ok_and(|value| {
                            Self::ready_status(&value)
                                && value["data"]["socket"].as_str().map(Path::new)
                                    == Some(socket.as_path())
                        })
                });
                if ready && Self::socket_has_owned_peer(&socket, child, deadline)? {
                    self.verify_running_child()?;
                    return Ok(());
                }
                last_status = Some(result);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "private daemon readiness deadline expired: {last_status:?}"
                ));
            }
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }

    pub(super) fn cli_spec(&self, arguments: &[&str]) -> cagents::process::CommandSpec {
        self.options
            .cli_environment
            .spec(self.root.path(), super::cli::cagents())
            .arg("--json")
            .args(arguments.iter().copied())
    }

    fn command_deadline(&self, arguments: &[&str]) -> Instant {
        let timeout = if arguments.starts_with(&["agent", "close"]) {
            self.options.close_timeout
        } else {
            self.options.command_timeout
        };
        Instant::now() + timeout
    }

    #[allow(dead_code)] // the continuity contract uses decoded replies
    pub fn output(&self, arguments: &[&str]) -> Output {
        self.output_until(arguments, self.command_deadline(arguments))
    }

    pub fn output_until(&self, arguments: &[&str], deadline: Instant) -> Output {
        let output = private_cli_capture::capture(self.cli_spec(arguments), deadline)
            .unwrap_or_else(|failure| panic!("CLI failed: {arguments:?}: {failure:?}"));
        self.agents.observe(&output);
        output
    }

    pub fn cli(&self, arguments: &[&str]) -> Value {
        self.cli_until(arguments, self.command_deadline(arguments))
    }

    pub fn cli_until(&self, arguments: &[&str], deadline: Instant) -> Value {
        let output = self.output_until(arguments, deadline);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], true, "{response}");
        response["data"].clone()
    }

    pub fn daemon_pid(&self) -> u32 {
        self.daemon
            .as_ref()
            .expect("private daemon was never spawned")
            .id()
    }

    pub fn daemon_exited(&mut self) -> io::Result<bool> {
        self.daemon
            .as_mut()
            .expect("private daemon was never spawned")
            .try_wait()
            .map(|status| status.is_some())
    }

    fn wait_for_exit(&mut self, deadline: Instant) -> io::Result<ExitStatus> {
        let daemon = self
            .daemon
            .as_mut()
            .expect("private daemon was never spawned");
        loop {
            if let Some(status) = daemon.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "waiting for private daemon to exit",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[allow(dead_code)] // only the automation contract stops without killing
    pub fn wait_for_stopped_daemon(&mut self) {
        self.wait_for_exit(Instant::now() + Duration::from_secs(3))
            .unwrap();
    }

    #[allow(dead_code)] // only the crash-recovery contract awaits a fault-induced SIGKILL
    pub fn wait_for_sigkill(&mut self) {
        let status = self
            .wait_for_exit(Instant::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "expected private daemon to die by SIGKILL, got {status}"
        );
        self.wait_for_socket_release();
    }

    pub fn kill_daemon(&mut self) {
        self.daemon
            .as_mut()
            .expect("private daemon was never spawned")
            .kill()
            .unwrap();
        let status = self
            .wait_for_exit(Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        self.wait_for_socket_release();
    }

    fn wait_for_socket_release(&self) {
        // A child one of the daemon's threads had forked and not yet execed
        // holds a copy of every descriptor the daemon did, its listener and
        // lease among them, until it execs. Under load that outlasts the
        // daemon, and a daemon started meanwhile finds the socket served and
        // the lease held, so it refuses to start. A restart waits for both
        // to go.
        let socket = self.socket_path();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Self::socket_accepts(&socket)
            || cagents::daemon::HostLease::is_held_at(&socket).unwrap()
        {
            assert!(
                Instant::now() < deadline,
                "the killed daemon's listener or lease is still held\n{}",
                Self::listener_holders(&socket, self.daemon_pid())
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether a listener, any listener, takes connections at `socket`.
    fn socket_accepts(socket: &Path) -> bool {
        match cagents::descriptor::with_socket_address(socket, |address| {
            cagents::control::connect_control_socket(address, Duration::from_millis(100))
        }) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => true,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                false
            }
            Err(error) => panic!("connect to private daemon socket: {error}"),
        }
    }
}

impl Drop for PrivateHostFixture {
    fn drop(&mut self) {
        let panicking = thread::panicking();
        if panicking {
            self.root.disable_cleanup(true);
            hosted_agent_cleanup::diagnostics(self.root.path());
        }

        let Some(daemon) = self.daemon.as_mut() else {
            return;
        };
        let exited = daemon.try_wait().is_ok_and(|status| status.is_some());
        let pid = daemon.id();

        let mut failures = Vec::new();
        let owned_socket = !exited
            && Self::socket_has_owned_peer(
                &self.socket_path(),
                pid,
                Instant::now() + Duration::from_millis(100),
            )
            .unwrap_or(false);
        if owned_socket {
            // Public daemon stop preserves retained actors. Retire accepted
            // agents first, then stop even if agent cleanup was refused.
            if let Err(error) = self.agents.close(self.root.path()) {
                failures.push(error);
            }
            if let Err(error) = hosted_agent_cleanup::stop(self.root.path()) {
                failures.push(error);
            }
            if let Err(error) = self.wait_for_exit(Instant::now() + Duration::from_secs(3)) {
                failures.push(format!(
                    "private daemon did not exit after public cleanup: {error}"
                ));
            }
        } else if self.agents.has_accepted_agents() {
            failures.push("Private daemon disappeared before exact accepted-agent cleanup".into());
        }
        if !exited
            && matches!(self.daemon_exited(), Ok(false) | Err(_))
            && let Err(error) = self.daemon.as_mut().unwrap().kill().and_then(|()| {
                self.wait_for_exit(Instant::now() + Duration::from_secs(3))
                    .map(drop)
            })
        {
            failures.push(format!("terminate private daemon: {error}"));
        }
        if !failures.is_empty() {
            self.root.disable_cleanup(true);
            if !panicking {
                hosted_agent_cleanup::diagnostics(self.root.path());
            }
            let error = failures.join("; ");
            eprintln!(
                "Private cleanup evidence retained at {}: {error}",
                self.root.path().display()
            );
            if !panicking {
                panic!("private fixture cleanup failed: {error}");
            }
        }
    }
}
