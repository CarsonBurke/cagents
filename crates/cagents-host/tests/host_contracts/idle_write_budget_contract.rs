#![cfg(target_os = "linux")]
//! Fails when an idle `cagentsd` writes more than its budget (#12118).
//!
//! Uses Linux's `/proc/PID/io` counters — the same counters that diagnosed the
//! steady-state disk wear in #12118 — across a real isolated daemon with an
//! open Git repository and linked worktree. Places the fixture on disk-backed
//! `/var/tmp` when available and flushes startup pages via `syncfs` before
//! observing the idle window so both `write_bytes` (storage I/O) and `wchar`
//! (write syscalls) are non-vacuous and free of delayed startup writeback.

use crate::{
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{self, DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment},
};
use std::{
    fs::{self, File},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// How long the settled idle daemon is observed with no user or agent activity.
/// Long enough to catch any 1 s, 2 s, or 5 s periodic write or flush loop.
const IDLE_WINDOW: Duration = Duration::from_secs(6);

/// Maximum wait after startup for one-time initialization writes (initial
/// database creation, first scan, and status snapshot) to finish settling.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Consecutive quiet intervals required before beginning the idle window.
const QUIET_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum allowed storage bytes written (`write_bytes`) by an idle daemon
/// across [`IDLE_WINDOW`]. Once startup settles and is synced, an idle daemon
/// must not write to disk.
const MAX_IDLE_WRITE_BYTES: u64 = 0;

/// Maximum allowed bytes passed to write syscalls (`wchar`) by an idle daemon
/// across [`IDLE_WINDOW`]. Kept well below a single 4 KiB SQLite page write so
/// even un-flushed write loops fail immediately (including on `tmpfs`).
const MAX_IDLE_WCHAR: u64 = 1024;

/// Maximum allowed write syscalls (`syscw`) by an idle daemon across
/// [`IDLE_WINDOW`].
const MAX_IDLE_SYSCW: u64 = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ProcIo {
    wchar: u64,
    syscw: u64,
    write_bytes: u64,
    cancelled_write_bytes: u64,
}

impl ProcIo {
    fn read(pid: u32) -> Result<Self, String> {
        let text = fs::read_to_string(format!("/proc/{pid}/io"))
            .map_err(|error| format!("read /proc/{pid}/io: {error}"))?;
        let mut io = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let parsed = value
                .trim()
                .parse::<u64>()
                .map_err(|error| format!("parse /proc/{pid}/io {key}: {error}"))?;
            match key.trim() {
                "wchar" => io.wchar = parsed,
                "syscw" => io.syscw = parsed,
                "write_bytes" => io.write_bytes = parsed,
                "cancelled_write_bytes" => io.cancelled_write_bytes = parsed,
                _ => {}
            }
        }
        Ok(io)
    }

    fn delta_since(self, earlier: Self) -> Self {
        Self {
            wchar: self.wchar.saturating_sub(earlier.wchar),
            syscw: self.syscw.saturating_sub(earlier.syscw),
            write_bytes: self.write_bytes.saturating_sub(earlier.write_bytes),
            cancelled_write_bytes: self
                .cancelled_write_bytes
                .saturating_sub(earlier.cancelled_write_bytes),
        }
    }
}

/// Prefer disk-backed `/var/tmp` so `/proc/PID/io` `write_bytes` observes real
/// block-device I/O rather than `tmpfs` (where `write_bytes` is always 0).
fn fixture_parent() -> PathBuf {
    let var_tmp = Path::new("/var/tmp");
    if var_tmp.is_dir()
        && let Ok(canonical) = var_tmp.canonicalize()
    {
        return canonical;
    }
    std::env::temp_dir().canonicalize().unwrap()
}

/// Flushes dirty page-cache data on the filesystem holding `dir` so buffered
/// `synchronous=NORMAL` startup writes do not flush asynchronously into the
/// idle measurement window via Linux's 5 s dirty-writeback timer.
fn sync_fixture_fs(dir: &Path) {
    if let Ok(file) = File::open(dir) {
        // SAFETY: `file` is a valid open directory fd for the duration of the call.
        unsafe {
            libc::syncfs(file.as_raw_fd());
        }
    }
}

#[test]
fn idle_daemon_writes_stay_within_budget() {
    let fixture_environment = PrivateEnvironment {
        adopted_path: true,
        ..DEFAULT_CLI_ENVIRONMENT
    };
    let parent = fixture_parent();
    let mut fixture = PrivateHostFixture::new_unstarted_in(
        &parent,
        Options {
            daemon_environment: fixture_environment,
            cli_environment: DEFAULT_CLI_ENVIRONMENT,
            readiness_timeout: Duration::from_secs(30),
            command_timeout: Duration::from_secs(60),
            close_timeout: Duration::from_secs(20),
        },
    );
    fixture.init_project("main", true);
    let project = fixture.root.path().join("project");
    let linked = project.join(".worktrees/idle-budget");
    let git = fixture_environment
        .spec(fixture.root.path(), Path::new("/usr/bin/git"))
        .cwd(&project)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let added = private_cli_capture::capture(
        git.args([
            "worktree",
            "add",
            "--quiet",
            "-b",
            "idle-budget",
            linked.to_str().unwrap(),
        ]),
        Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    assert!(added.status.success(), "create linked worktree: {added:?}");

    fixture.start_daemon();
    let pid = fixture.daemon_pid();

    // Open the project and trigger one initial Work board read so the scanner,
    // git watcher, notifications broker, and persistence stores are all active.
    let opened = fixture.output(&["--no-start", "project", "open", project.to_str().unwrap()]);
    assert!(
        opened.status.success(),
        "open project: {}",
        String::from_utf8_lossy(&opened.stderr)
    );
    let listed = fixture.output(&["--no-start", "work", "list"]);
    assert!(
        listed.status.success(),
        "initial work list: {}",
        String::from_utf8_lossy(&listed.stderr)
    );

    // Wait for one-time startup and initial scan writes to settle, then flush
    // any buffered startup pages before beginning the idle window.
    let settle_deadline = Instant::now() + SETTLE_TIMEOUT;
    let mut previous = ProcIo::read(pid).unwrap();
    let mut quiet_streak = 0u32;
    while Instant::now() < settle_deadline {
        thread::sleep(QUIET_INTERVAL);
        let current = ProcIo::read(pid).unwrap();
        if current.write_bytes == previous.write_bytes && current.wchar == previous.wchar {
            quiet_streak += 1;
            if quiet_streak >= 2 {
                break;
            }
        } else {
            quiet_streak = 0;
        }
        previous = current;
    }
    sync_fixture_fs(fixture.root.path());

    // Measure pure idle I/O with zero requests or agent activity.
    let before = ProcIo::read(pid).unwrap();
    thread::sleep(IDLE_WINDOW);
    let after = ProcIo::read(pid).unwrap();
    let delta = after.delta_since(before);

    eprintln!(
        "idle daemon write budget ({}s, root={}): write_bytes={} (max {}), wchar={} (max {}), syscw={} (max {})",
        IDLE_WINDOW.as_secs(),
        parent.display(),
        delta.write_bytes,
        MAX_IDLE_WRITE_BYTES,
        delta.wchar,
        MAX_IDLE_WCHAR,
        delta.syscw,
        MAX_IDLE_SYSCW,
    );
    assert!(
        delta.write_bytes == MAX_IDLE_WRITE_BYTES,
        "idle cagentsd wrote {} storage bytes in {}s (budget: {} bytes); delta={delta:?}",
        delta.write_bytes,
        IDLE_WINDOW.as_secs(),
        MAX_IDLE_WRITE_BYTES,
    );
    assert!(
        delta.wchar <= MAX_IDLE_WCHAR,
        "idle cagentsd issued {} wchar bytes across {} write syscalls in {}s (budget: {} bytes); delta={delta:?}",
        delta.wchar,
        delta.syscw,
        IDLE_WINDOW.as_secs(),
        MAX_IDLE_WCHAR,
    );
    assert!(
        delta.syscw <= MAX_IDLE_SYSCW,
        "idle cagentsd issued {} write syscalls in {}s (budget: {}); delta={delta:?}",
        delta.syscw,
        IDLE_WINDOW.as_secs(),
        MAX_IDLE_SYSCW,
    );

    // Non-vacuity check: prove that a real daemon state mutation is observed
    // by `/proc/PID/io` and exceeds the idle `wchar` budget.
    let closed = fixture.output(&[
        "--no-start",
        "project",
        "close",
        project.to_str().unwrap(),
        "--yes",
    ]);
    assert!(
        closed.status.success(),
        "close project for non-vacuity check: {}",
        String::from_utf8_lossy(&closed.stderr)
    );
    let after_write = ProcIo::read(pid).unwrap().delta_since(after);
    assert!(
        after_write.wchar > MAX_IDLE_WCHAR,
        "expected a real daemon state write to exceed idle wchar budget ({MAX_IDLE_WCHAR}), got {after_write:?}"
    );
}
