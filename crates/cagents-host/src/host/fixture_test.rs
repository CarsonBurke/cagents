//! Configuration shared by host unit tests that run their bodies in an exact
//! libtest child. Retained test families still use the retained subreaper.

use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, ExitStatus},
    time::{Duration, Instant},
};

pub(super) const MATCHED_HELPER: &str = "CAGENTS_TEST_RETAINED_ACTOR_HELPER";
pub(super) const DELEGATED_ENV: &[&str] = &[crate::agent_execution::AUTHORITY_ENV, MATCHED_HELPER];
pub(super) const RETAINED_ENV: &[&str] = &[
    crate::agent_execution::AUTHORITY_ENV,
    MATCHED_HELPER,
    crate::retained_fixture::OWNER_ENV,
];

pub(super) fn root(prefix: &str, parent: &Path) -> tempfile::TempDir {
    let directory = tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent.canonicalize().expect("canonical fixture parent"))
        .expect("create fixture root");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .expect("secure fixture root");
    directory
}

/// Preserve allowed variables through ordinary inheritance, including opaque
/// delegation. Values never enter the command's explicit environment.
pub(super) fn retain_env(mut command: CommandSpec, allowed: &[&str]) -> CommandSpec {
    for (key, _) in std::env::vars_os() {
        if !allowed.iter().any(|name| key == *name) {
            command = command.env_remove(key);
        }
    }
    command
}

pub(super) fn private_paths(mut command: CommandSpec, root: &Path, runtime: &Path) -> CommandSpec {
    for (key, path) in [
        ("HOME", root.join("home")),
        ("XDG_RUNTIME_DIR", runtime.to_owned()),
        ("XDG_DATA_HOME", root.join("data")),
        ("XDG_CONFIG_HOME", root.join("config")),
        ("XDG_CACHE_HOME", root.join("cache")),
    ] {
        crate::secure_file::prepare_private_directory(&path).expect("secure fixture directory");
        command = command.env(key, path);
    }
    crate::test_fixture::settle_fish(&root.join("cache")).expect("settle fish's cache");
    command
}

pub(super) fn libtest_name(name: &str) -> &str {
    name.strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
        .unwrap_or(name)
}

pub(super) fn exact(command: CommandSpec, name: &str) -> CommandSpec {
    command.args([
        "--exact",
        name,
        "--nocapture",
        "--test-threads=1",
        "--color=never",
    ])
}

fn one_passed(stdout: &[u8]) -> bool {
    // libtest exits successfully even when an exact selector finds no tests.
    String::from_utf8_lossy(stdout)
        .lines()
        .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;"))
}

pub(super) fn run(command: &CommandSpec) -> crate::process::ProcessOutput {
    let output = SystemProcessExecutor
        .execute(command, &CancellationToken::new())
        .unwrap_or_else(|error| {
            panic!(
                "{error}\n{}\n{}",
                String::from_utf8_lossy(&error.stdout),
                String::from_utf8_lossy(&error.stderr)
            )
        });
    assert_passed(command, output.success, &output.stdout, &output.stderr);
    output
}

pub(super) fn assert_passed(command: &CommandSpec, success: bool, stdout: &[u8], stderr: &[u8]) {
    assert!(
        success && one_passed(stdout),
        "exact host fixture {:?} failed or selected no test:\n{}\n{}",
        command.arguments,
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
}

/// A retained fixture may leave descendants holding its stdout and stderr
/// open. Use regular files and wait for the direct child independently.
/// The retained supervisor still owns and reaps escaped descendants.
pub(super) fn run_logged(
    command: &CommandSpec,
    root: &Path,
    stdout: &str,
    stderr: &str,
) -> LoggedOutput {
    let stdout = root.join(stdout);
    let stderr = root.join(stderr);
    let status = wait_logged(
        command,
        File::create(&stdout).expect("create fixture stdout"),
        File::create(&stderr).expect("create fixture stderr"),
    );
    LoggedOutput {
        status,
        stdout: fs::read(stdout).expect("read fixture stdout"),
        stderr: fs::read(stderr).expect("read fixture stderr"),
    }
}

pub(super) struct LoggedOutput {
    status: io::Result<ExitStatus>,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
}

impl LoggedOutput {
    pub(super) fn passed(&self) -> bool {
        self.status.as_ref().is_ok_and(ExitStatus::success) && one_passed(&self.stdout)
    }

    pub(super) fn assert_passed(&self, command: &CommandSpec) {
        if let Err(error) = &self.status {
            eprintln!("fixture child: {error}");
        }
        assert_passed(
            command,
            self.status.as_ref().is_ok_and(ExitStatus::success),
            &self.stdout,
            &self.stderr,
        );
    }
}

fn wait_logged(command: &CommandSpec, stdout: File, stderr: File) -> io::Result<ExitStatus> {
    struct RunningChild(Child);

    impl Drop for RunningChild {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                // to_command makes the child a group leader. The child has
                // not been reaped and therefore still reserves its group ID.
                crate::process::signal_process_group(self.0.id(), crate::process::SIGKILL);
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let deadline = Instant::now() + command.timeout.expect("bounded host fixture");
    let mut child = RunningChild(command.to_command().stdout(stdout).stderr(stderr).spawn()?);
    loop {
        if let Some(status) = child.0.try_wait()? {
            return Ok(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "host fixture timed out",
            ));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

#[test]
fn exact_child_uses_physical_private_paths_and_inherits_delegation() {
    const ROOT: &str = "CAGENTS_TEST_UNIT_FIXTURE_ROOT";
    const AUTHORITY_PRESENT: &str = "CAGENTS_TEST_UNIT_FIXTURE_AUTHORITY_PRESENT";
    let authority_present = std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some();
    if let Some(root) = std::env::var_os(ROOT) {
        let root = std::path::PathBuf::from(root);
        assert_eq!(root, root.canonicalize().unwrap());
        assert_eq!(
            std::env::var_os("HOME").unwrap(),
            root.join("home").into_os_string()
        );
        assert_eq!(
            std::env::var_os("XDG_RUNTIME_DIR").unwrap(),
            root.join("run").into_os_string()
        );
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::env::var(AUTHORITY_PRESENT).unwrap(),
            authority_present.to_string()
        );
        return;
    }

    let base = root("unit-fixture-", &std::env::temp_dir());
    let real = base.path().join("real");
    let alias = base.path().join("alias");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let directory = root("fixture-", &alias);
    let root = directory.path();
    assert_eq!(root.parent(), Some(real.as_path()));
    let name = libtest_name(concat!(
        module_path!(),
        "::exact_child_uses_physical_private_paths_and_inherits_delegation"
    ));
    let command = exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
    let command = retain_env(command, DELEGATED_ENV);
    assert!(
        !command
            .environment
            .contains_key(std::ffi::OsStr::new(crate::agent_execution::AUTHORITY_ENV))
    );
    let command = private_paths(command, root, &root.join("run"))
        .env(ROOT, root)
        .env(AUTHORITY_PRESENT, authority_present.to_string())
        .timeout(Duration::from_secs(15));
    run_logged(&command, root, "stdout.log", "stderr.log").assert_passed(&command);
}

#[test]
#[should_panic(expected = "failed or selected no test")]
fn exact_child_rejects_an_empty_selection() {
    let command = exact(
        CommandSpec::new(std::env::current_exe().unwrap()),
        "host::fixture_test::intentionally_missing",
    )
    .timeout(Duration::from_secs(15));
    run(&command);
}

/// Give only the fixture driver and its direct, matched CLI children
/// synthetic User scope on this test harness's daemon.
#[cfg(target_os = "linux")]
pub(super) fn synthetic_user_admission(owner: u32, cli: &Path) -> super::DaemonAdmission {
    use std::{os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};

    assert_eq!(unsafe { libc::getppid() }.cast_unsigned(), owner);
    let cli = fs::metadata(cli).unwrap();
    super::DaemonAdmission {
        _guard: cagents::instance::DaemonAdmissionGuard::acquire().unwrap(),
        lease: None,
        retirement_owned_by_updater: false,
        workspace_candidate: None,
        replaced_current: None,
        standby: None,
        supervision: Default::default(),
        fixture_provider_scheduler: false,
        fixture_user: Some(Arc::new(move |peer| {
            if unsafe { libc::getppid() }.cast_unsigned() != owner {
                return false;
            }
            if peer.pid == owner {
                return true;
            }
            let proc_dir = PathBuf::from(format!("/proc/{}", peer.pid));
            let direct_child = fs::read_to_string(proc_dir.join("status")).is_ok_and(|status| {
                status.lines().any(|line| {
                    line.strip_prefix("PPid:")
                        .and_then(|value| value.trim().parse().ok())
                        == Some(owner)
                })
            });
            direct_child
                && fs::metadata(proc_dir.join("exe"))
                    .is_ok_and(|image| (image.dev(), image.ino()) == (cli.dev(), cli.ino()))
        })),
    }
}
