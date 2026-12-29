//! Run exact fixture cases outside the parallel libtest process. FD_CLOEXEC
//! cannot stop an unrelated fork from briefly inheriting a live descriptor.
use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::Duration,
};

/// What would lead a case out of its empty home, to the saved conversations,
/// accounts and settings of whoever runs it: reading many took longer than a
/// case may.
pub(crate) const OUTSIDE_HOME: [&str; 9] = [
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CODEX_SQLITE_HOME",
    "GH_CONFIG_DIR",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
];

// Isolate before application code snapshots GIT_CONFIG_PARAMETERS/COUNT. A
// launch-only executor scrub cannot undo their later controlled re-export.
//
// `qualified` starts with the calling crate's name, as `module_path!()` does;
// libtest names a case without it. Callers are in this crate and the UI crate.
pub fn isolated_fixture_case(qualified: &str) -> bool {
    let case = qualified
        .split_once("::")
        .map_or(qualified, |(_crate, case)| case);
    if std::env::var("CAGENTS_PR_FIXTURE_CASE").as_deref() == Ok(case) {
        assert!(
            std::env::vars_os().all(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_")),
            "owning child must start before any ambient Git configuration is captured"
        );
        for (marker, setting) in [
            ("CAGENTS_PR_FIXTURE_RUNTIME", "XDG_RUNTIME_DIR"),
            ("CAGENTS_PR_FIXTURE_DATA", "XDG_DATA_HOME"),
            ("CAGENTS_PR_FIXTURE_HOME", "HOME"),
        ] {
            let path = std::env::var_os(marker).expect("owned isolated fixture directory");
            assert_eq!(std::env::var_os(setting), Some(path.clone()));
            let metadata = fs::metadata(path).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.mode() & 0o777, 0o700);
        }
        for setting in OUTSIDE_HOME {
            assert_eq!(
                std::env::var_os(setting),
                None,
                "{setting} leaves the fixture home"
            );
        }
        return false;
    }
    let runtime = crate::test_fixture::tempdir_with_prefix("cagents-pr-runtime-").unwrap();
    let data = crate::test_fixture::tempdir_with_prefix("cagents-pr-data-").unwrap();
    let home = crate::test_fixture::tempdir_with_prefix("cagents-pr-home-").unwrap();
    let mut command = CommandSpec::new(std::env::current_exe().unwrap())
        .args([
            case,
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "--color=never",
        ])
        .env("CAGENTS_PR_FIXTURE_CASE", case)
        .env("CAGENTS_PR_FIXTURE_RUNTIME", runtime.path())
        .env("CAGENTS_PR_FIXTURE_DATA", data.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("CAGENTS_PR_FIXTURE_HOME", home.path())
        .env("XDG_DATA_HOME", data.path())
        .env("HOME", home.path())
        .timeout(Duration::from_secs(90))
        .output_limits(1024 * 1024, 1024 * 1024);
    for setting in OUTSIDE_HOME {
        command = command.env_remove(setting);
    }
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command = command.env_remove(name);
        }
    }
    // Reuse the existing bounded executor instead of writing an unbounded
    // child stream to disk. Private files contain only the bounded result.
    let (success, stdout, stderr, status) =
        match SystemProcessExecutor.execute(&command, &CancellationToken::default()) {
            Ok(output) => (
                output.success,
                output.stdout,
                output.stderr,
                format!("exit {:?}, signal {:?}", output.exit_code, output.signal),
            ),
            Err(failure) => (
                false,
                failure.stdout,
                failure.stderr,
                format!("{:?}: {}", failure.kind, failure.message),
            ),
        };
    for (name, bytes) in [("case.stdout", &stdout), ("case.stderr", &stderr)] {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(runtime.path().join(name))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(success, "owning case {case}: {status}\n{stdout}\n{stderr}");
    assert!(
        stdout
            .lines()
            .any(|line| line.contains(&format!("test {case} ... ok"))),
        "actual named owning test did not pass: {stdout}\n{stderr}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
        "exact selector must run one owning case: {stdout}\n{stderr}"
    );
    // The outer harness owns the result stream. Keep successful child output
    // private so its libtest summary cannot be mistaken for another outer test.
    // The assertions above include both bounded streams when the child fails.
    true
}
