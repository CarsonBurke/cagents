//! Compiled only into the library harness, so it runs once.
use super::retained_fixture::*;
use std::{
    io,
    path::Path,
    process::Command,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

/// Both generations escape the launcher's group. Killing the first reparents
/// the second to our private subreaper.
fn detached_family(root: &Path, outcome: &str) -> Family {
    let provider = r#"
import os, pathlib, sys, time
root = pathlib.Path(sys.argv[1])
if os.fork() == 0:
    os.setsid()
    (root / 'grandchild').write_text(str(os.getpid()))
else:
    (root / 'provider').write_text(str(os.getpid()))
time.sleep(600)
"#;
    let launcher = r#"
import pathlib, subprocess, sys, time
root = pathlib.Path(sys.argv[1])
subprocess.Popen(['/usr/bin/python3', '-c', sys.argv[2], str(root)],
                 start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
while not (root / 'grandchild').exists() or not (root / 'provider').exists():
    time.sleep(0.01)
if sys.argv[3] in ('timeout', 'signal'):
    time.sleep(600)
sys.exit(7 if sys.argv[3] == 'failure' else 0)
"#;
    let mut command = Command::new("/usr/bin/python3");
    command.args(["-c", launcher, root.to_str().unwrap(), provider, outcome]);
    Family::spawn(command).unwrap()
}

fn wait_for_family(root: &Path) -> Vec<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let processes = ["provider", "grandchild"]
            .map(|name| std::fs::read_to_string(root.join(name)).ok()?.parse().ok());
        if let [Some(provider), Some(grandchild)] = processes {
            return vec![provider, grandchild];
        }
        assert!(Instant::now() < deadline, "detached fixture never started");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_reaped(processes: &[i32], outcome: &str) {
    for pid in processes {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "{outcome} left detached process {pid} alive or unreaped"
        );
    }
}

#[test]
fn success_failure_panic_and_timeout_reap_detached_descendants() {
    if run_isolated() {
        return;
    }
    // A nested subreaper beneath the outer supervisor, so a regression in
    // Family itself cannot leak this test's processes.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    shutdown_on_signal().unwrap();
    for outcome in ["success", "failure", "panic", "timeout", "signal"] {
        let root = tempfile::tempdir().unwrap();
        let mut family = detached_family(root.path(), outcome);
        let processes = wait_for_family(root.path());
        match outcome {
            "panic" => {
                assert!(
                    std::panic::catch_unwind(move || {
                        let _family = family;
                        panic!("intentional fixture panic");
                    })
                    .is_err()
                );
            }
            "timeout" | "signal" => {
                let kind = if outcome == "signal" {
                    unsafe { libc::raise(libc::SIGTERM) };
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::TimedOut
                };
                assert_eq!(
                    family.finish(Duration::from_millis(30)).unwrap_err().kind(),
                    kind
                );
                drop(family);
                INTERRUPTED.store(false, Ordering::Relaxed);
            }
            _ => {
                let (status, killed) = family.finish(Duration::from_secs(10)).unwrap();
                assert_eq!(
                    status.code(),
                    Some(if outcome == "failure" { 7 } else { 0 })
                );
                assert_eq!(killed, 2, "{outcome} must report both survivors");
                // Still holding Family: finish() itself completed cleanup.
                assert_reaped(&processes, outcome);
            }
        }
        assert_reaped(&processes, outcome);
    }
}

const FAILURE_PROBE_ENV: &str = "CAGENTS_TEST_RETAINED_FIXTURE_FAILURE_PROBE";
const PROBE_STDOUT: &str = "retained fixture probe: body progress on stdout";
const PROBE_FAILURE: &str = "retained fixture probe: the body's own assertion";

#[test]
#[ignore = "child process for the retained fixture failure-capture test"]
fn failing_fixture_probe() {
    if std::env::var_os(FAILURE_PROBE_ENV).is_none() || run_isolated() {
        return;
    }
    // Only the worker gets here. Like a real fixture body, it writes to the
    // descriptors it inherited and then fails one of its own assertions.
    println!("{PROBE_STDOUT}");
    panic!("{PROBE_FAILURE}");
}

/// A failure inside the worker used to reach the lane log only on the
/// harness's raw stderr, interleaved with every other test's output, while
/// the failing test itself reported just the supervisor's exit status.
#[test]
fn a_fixture_failure_is_reported_in_the_failing_tests_captured_output() {
    let module = module_path!().split_once("::").unwrap().1;
    let probe = format!("{module}::failing_fixture_probe");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &probe, "--include-ignored", "--test-threads=1"])
        .env(FAILURE_PROBE_ENV, "1")
        // Capture is the behavior under test, whatever this run selected.
        .env_remove("RUST_TEST_NOCAPTURE")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "the probe must fail\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    // libtest prints each failing test's captured output under this heading.
    let captured = stdout
        .split_once(&format!("---- {probe} stdout ----"))
        .unwrap_or_else(|| panic!("no captured output for {probe}:\n{stdout}"))
        .1;
    for expected in [PROBE_STDOUT, PROBE_FAILURE, "fixture supervisor failed"] {
        assert!(
            captured.contains(expected),
            "{expected:?} missing from the captured output:\n{captured}"
        );
    }
    assert!(
        !stderr.contains(PROBE_FAILURE),
        "the fixture's failure escaped libtest's capture:\n{stderr}"
    );
}

#[test]
fn fixture_scratch_is_retired_only_after_a_settled_pass() {
    const OUTCOME: &str = "CAGENTS_TEST_RETAINED_SCRATCH_OUTCOME";
    const PARENT: &str = "CAGENTS_TEST_RETAINED_SCRATCH_PARENT";
    const SCRATCH: &str = "CAGENTS_TEST_RETAINED_SCRATCH_PATH";
    if let Ok(outcome) = std::env::var(OUTCOME) {
        let parent = std::path::PathBuf::from(std::env::var_os(PARENT).unwrap());
        if run_isolated_with_scratch(&parent, SCRATCH, "scratch-") {
            return;
        }
        let scratch = std::path::PathBuf::from(std::env::var_os(SCRATCH).unwrap());
        let family = detached_family(&scratch, "success");
        let processes = wait_for_family(&scratch);
        println!("fixture scratch owners: {} {}", processes[0], processes[1]);
        // The private supervisor owns these deliberately escaped fixture
        // processes once the worker returns, even when it panics.
        std::mem::forget(family);
        assert_eq!(outcome, "pass", "intentional fixture scratch failure");
        return;
    }

    let thread = std::thread::current();
    let exact = thread.name().unwrap();
    for outcome in ["pass", "fail"] {
        let parent = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", exact, "--nocapture", "--test-threads=1"])
            .env(OUTCOME, outcome)
            .env(PARENT, parent.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let transcript = format!("{stdout}\n{stderr}");
        assert_eq!(output.status.success(), outcome == "pass", "{transcript}");
        let processes = transcript
            .split_once("fixture scratch owners: ")
            .and_then(|(_, report)| report.lines().next())
            .unwrap_or_else(|| panic!("missing fixture descendant report\n{transcript}"))
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(processes.len(), 2);
        assert_reaped(&processes, outcome);
        let entries = std::fs::read_dir(parent.path())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        match outcome {
            "pass" => assert!(entries.is_empty()),
            _ => {
                let [entry] = entries.as_slice() else {
                    panic!("one failed scratch fixture")
                };
                assert!(entry.path().join("provider").is_file());
                assert!(entry.path().join("grandchild").is_file());
                assert!(transcript.contains("intentional fixture scratch failure"));
            }
        }
    }
}
