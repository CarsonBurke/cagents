//! Real-binary Darwin admission tests for supervised trial daemons and
//! takeover windows while `current` still points to the prior version.

use super::{HostLease, RuntimePaths, SOCKET_FILE_NAME, lease_handoff, new_host_session_proof};
use crate::instance::{self, DaemonAdmissionGuard, WindowLease};
use std::{
    env,
    fs::{self, File},
    os::unix::{
        fs::{PermissionsExt, symlink},
        io::{AsRawFd, FromRawFd},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};

const ROLE_ENV: &str = "CAGENTS_TEST_DARWIN_TRIAL_ROLE";
const LEASE_FD_ENV: &str = "CAGENTS_TEST_DARWIN_TRIAL_LEASE_FD";

struct InstalledFixture {
    _temp: tempfile::TempDir,
    runtime: PathBuf,
    home: PathBuf,
    publication_lock: PathBuf,
    trial_daemon: PathBuf,
    trial_ui: PathBuf,
}

impl InstalledFixture {
    fn new(link_next: bool) -> Self {
        let temp = tempfile::tempdir_in("/private/tmp").unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let prefix = root.join("cagents-install");
        let runtime = root.join("rt");
        let home = root.join("home");
        let publication_lock = root.join("publication.lock");
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&home).unwrap();

        let self_exe = env::current_exe().unwrap();
        let versions = prefix.join("versions");
        let old_bin = versions.join("0.2.20/bin");
        let trial_bin = versions.join("0.2.21/bin");
        fs::create_dir_all(&old_bin).unwrap();
        fs::create_dir_all(&trial_bin).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&versions, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();

        for name in ["cagents", "cagentsd", "cagents-ui"] {
            fs::write(old_bin.join(name), b"placeholder").unwrap();
        }
        fs::write(trial_bin.join("cagents"), b"placeholder").unwrap();
        let trial_daemon = trial_bin.join("cagentsd");
        let trial_ui = trial_bin.join("cagents-ui");
        fs::copy(&self_exe, &trial_daemon).unwrap();
        fs::copy(&self_exe, &trial_ui).unwrap();

        symlink("versions/0.2.20", prefix.join("current")).unwrap();
        if link_next {
            symlink("versions/0.2.21", prefix.join("next")).unwrap();
        }

        Self {
            _temp: temp,
            runtime,
            home,
            publication_lock,
            trial_daemon,
            trial_ui,
        }
    }

    fn runtime_paths(&self) -> RuntimePaths {
        let directory = self.runtime.join(instance::runtime_subdirectory());
        RuntimePaths {
            socket: directory.join(SOCKET_FILE_NAME),
            lock: instance::daemon_lock_in(&self.runtime),
            directory,
        }
    }

    fn command(&self, program: &Path, test_name: &str, role: &str) -> Command {
        let mut command = Command::new(program);
        command
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env(
                crate::test_fixture::DARWIN_PUBLICATION_LOCK,
                &self.publication_lock,
            )
            .env(ROLE_ENV, role);
        command
    }

    fn assert_child_passes(&self, mut command: Command, label: &str) {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{label} failed ({:?}):\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "{label} did not execute child test:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn ordinary_unselected_daemon_is_refused() {
    if let Ok(role) = env::var(ROLE_ENV) {
        assert_eq!(role, "ordinary_daemon");
        let error = DaemonAdmissionGuard::acquire()
            .err()
            .expect("ordinary start of an unselected daemon must be refused");
        assert!(
            error.to_string().contains("installed build changed"),
            "unexpected refusal: {error}"
        );
        return;
    }
    let fixture = InstalledFixture::new(true);
    let name = std::thread::current().name().unwrap().to_owned();
    let command = fixture.command(&fixture.trial_daemon, &name, "ordinary_daemon");
    fixture.assert_child_passes(command, "ordinary_unselected_daemon");
}

#[test]
fn ordinary_unselected_window_is_refused() {
    if let Ok(role) = env::var(ROLE_ENV) {
        assert_eq!(role, "ordinary_window");
        let error = WindowLease::acquire(false, Some("primary"))
            .err()
            .expect("ordinary start of an unselected window must be refused");
        assert!(
            error.to_string().contains("installed build changed"),
            "unexpected refusal: {error}"
        );
        return;
    }
    let fixture = InstalledFixture::new(true);
    let name = std::thread::current().name().unwrap().to_owned();
    let mut command = fixture.command(&fixture.trial_ui, &name, "ordinary_window");
    // Environment variables alone must never exempt an unselected window.
    command
        .env("CAGENTS_WINDOW_CRASHED", "1")
        .env("CAGENTS_WINDOW_TRIED", "1");
    fixture.assert_child_passes(command, "ordinary_unselected_window");
}

#[test]
fn handed_over_supervised_daemon_is_admitted_only_with_valid_lease_and_trial_link() {
    if let Ok(role) = env::var(ROLE_ENV) {
        let paths = RuntimePaths::discover().unwrap();
        match role.as_str() {
            "unauthenticated_lease" => {
                // An unheld descriptor pointing at paths.lock must fail lease validation.
                let unheld = File::open(&paths.lock).unwrap();
                assert!(
                    lease_handoff::validate_supervised_lease(&unheld, &paths).is_err(),
                    "unheld lock file must be rejected as a supervised lease"
                );
            }
            "valid_trial" => {
                let raw_fd: i32 = env::var(LEASE_FD_ENV).unwrap().parse().unwrap();
                // SAFETY: parent passed this duplicated, non-CLOEXEC lease fd for this child.
                let lease = unsafe { File::from_raw_fd(raw_fd) };
                lease_handoff::validate_supervised_lease(&lease, &paths)
                    .expect("handed-over exclusive daemon lease must validate");
                let mut none = None;
                let _guard = DaemonAdmissionGuard::acquire_supervised(&mut none)
                    .expect("supervised trial daemon linked by `next` must be admitted");
            }
            "missing_trial_link" => {
                let raw_fd: i32 = env::var(LEASE_FD_ENV).unwrap().parse().unwrap();
                // SAFETY: parent passed this duplicated, non-CLOEXEC lease fd for this child.
                let lease = unsafe { File::from_raw_fd(raw_fd) };
                lease_handoff::validate_supervised_lease(&lease, &paths)
                    .expect("handed-over exclusive daemon lease must validate");
                let mut none = None;
                let error = DaemonAdmissionGuard::acquire_supervised(&mut none)
                    .err()
                    .expect("unreferenced version not in current/next/previous must be refused");
                assert!(
                    error.to_string().contains("installed build changed"),
                    "unexpected refusal: {error}"
                );
            }
            other => panic!("unexpected role {other}"),
        }
        return;
    }

    let name = std::thread::current().name().unwrap().to_owned();
    for (link_next, role) in [
        (true, "unauthenticated_lease"),
        (true, "valid_trial"),
        (false, "missing_trial_link"),
    ] {
        let fixture = InstalledFixture::new(link_next);
        let paths = fixture.runtime_paths();
        let proof = new_host_session_proof().unwrap();
        let host_lease = HostLease::acquire(&paths, &proof).unwrap();
        let mut command = fixture.command(&fixture.trial_daemon, &name, role);
        let inherited = (role != "unauthenticated_lease").then(|| host_lease.copy().unwrap());
        if let Some(ref copy) = inherited {
            let fd = copy.as_raw_fd();
            command.env(LEASE_FD_ENV, fd.to_string());
            // SAFETY: clear FD_CLOEXEC only on the duplicated descriptor in the child.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        fixture.assert_child_passes(command, role);
        drop(inherited);
        drop(host_lease);
    }
}

#[test]
fn handed_over_takeover_window_is_admitted_only_for_trial_link() {
    if let Ok(role) = env::var(ROLE_ENV) {
        match role.as_str() {
            "valid_trial" => {
                let lease = WindowLease::acquire_for_takeover("primary")
                    .expect("takeover window linked by `next` must be admitted");
                assert!(lease.is_trial_takeover());
            }
            "missing_trial_link" => {
                let error = WindowLease::acquire_for_takeover("primary")
                    .err()
                    .expect("unreferenced version not in current/next/previous must be refused");
                assert!(
                    error.to_string().contains("installed build changed"),
                    "unexpected refusal: {error}"
                );
            }
            other => panic!("unexpected role {other}"),
        }
        return;
    }

    let name = std::thread::current().name().unwrap().to_owned();
    for (link_next, role) in [(true, "valid_trial"), (false, "missing_trial_link")] {
        let fixture = InstalledFixture::new(link_next);
        let command = fixture.command(&fixture.trial_ui, &name, role);
        fixture.assert_child_passes(command, role);
    }
}
