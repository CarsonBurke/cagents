use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tempfile::tempdir;

use super::*;
use crate::model::{TerminalContinuity, TerminalId};
use crate::terminal::ipc::TerminalCloseResult;

struct CloseSafetyShell {
    terminal: TerminalHandle,
    wakes: Receiver<()>,
    home: tempfile::TempDir,
}

impl CloseSafetyShell {
    fn spawn(program: &Path, arguments: &[&str]) -> Self {
        Self::spawn_with_proof(program, arguments, None)
    }

    fn spawn_with_proof(
        program: &Path,
        arguments: &[&str],
        proof: Option<&crate::model::HostSessionProof>,
    ) -> Self {
        Self::spawn_with_reservation(program, arguments, proof, None, None)
    }

    fn spawn_with_reservation(
        program: &Path,
        arguments: &[&str],
        proof: Option<&crate::model::HostSessionProof>,
        reservation: Option<crate::daemon::child_reaper::Reservation>,
        runtime: Option<&Path>,
    ) -> Self {
        let home = tempdir().unwrap();
        let config_home = home.path().join(".config");
        let cache_home = home.path().join(".cache");
        let data_home = home.path().join(".local/share");
        fs::create_dir_all(config_home.join("fish")).unwrap();
        crate::test_fixture::settle_fish(&cache_home).unwrap();
        fs::create_dir_all(&data_home).unwrap();
        fs::write(home.path().join(".inputrc"), "").unwrap();
        fs::write(home.path().join(".bashrc"), "set +H\nPS1='CLOSE_READY> '\n").unwrap();
        fs::write(
            config_home.join("fish/config.fish"),
            "function fish_prompt\nprintf 'CLOSE_READY> '\nend\n",
        )
        .unwrap();
        let mut launch = LaunchRecipe {
            unset_environment: Default::default(),
            program: program.to_string_lossy().into_owned(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            working_directory: home.path().into(),
            environment: BTreeMap::from([
                ("HOME".into(), home.path().to_string_lossy().into_owned()),
                (
                    "XDG_CONFIG_HOME".into(),
                    config_home.to_string_lossy().into_owned(),
                ),
                (
                    "XDG_CACHE_HOME".into(),
                    cache_home.to_string_lossy().into_owned(),
                ),
                (
                    "XDG_DATA_HOME".into(),
                    data_home.to_string_lossy().into_owned(),
                ),
                (
                    "INPUTRC".into(),
                    home.path().join(".inputrc").to_string_lossy().into_owned(),
                ),
            ]),
        };
        if let Some(runtime) = runtime {
            launch.environment.insert(
                "XDG_RUNTIME_DIR".into(),
                runtime.to_string_lossy().into_owned(),
            );
        }
        let (wake, wakes) = crossbeam_channel::unbounded();
        let mut session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        let mut config = TerminalConfig::default();
        if let Some(proof) = proof {
            session.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            };
            config.holder_recovery = Some(crate::terminal::holder::Recovery {
                source: session.clone(),
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: crate::terminal::TerminalSpawnOptions::default(),
                execution_environment: None,
                execution_recipe: None,
                archived_history: None,
                launched_ceiling: None,
            });
        }
        let terminal = TerminalHandle::spawn_with_execution_installed(
            session,
            config,
            None,
            move |_| {
                let _ = wake.send(());
            },
            move |handle| {
                *handle
                    .inner
                    .published
                    .test_holder_reservation
                    .lock()
                    .unwrap() = reservation;
                Ok(())
            },
        )
        .unwrap();
        // These tests assert what shutdown decides, not how fast a shared,
        // loaded host runs it. A test of a budget running out sets its own.
        terminal.set_shutdown_budget_for_test(ShutdownBudget::PATIENT);
        Self {
            terminal,
            wakes,
            home,
        }
    }

    fn shell(program: &Path) -> Self {
        let shell = Self::spawn(program, &[]);
        shell.wait_for_text("CLOSE_READY>");
        shell
    }

    fn wait_for(&self, description: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if ready() {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "Timed out waiting for {description}; screen:\n{}",
                self.screen()
            );
            // Output wakes accelerate observation. The timeout also polls
            // process state, which need not produce terminal output.
            let _ = self
                .wakes
                .recv_timeout(remaining.min(Duration::from_millis(10)));
        }
    }

    fn screen(&self) -> String {
        let snapshot = self.terminal.snapshot();
        let text = snapshot
            .lines
            .iter()
            .map(|line| {
                line.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.terminal.acknowledge_redraw(snapshot.generation);
        text
    }

    fn wait_for_text(&self, text: &str) {
        self.wait_for(text, || self.screen().contains(text));
    }

    fn assert_idle_shell_close_policy(&self) {
        #[cfg(target_os = "macos")]
        {
            // The path returned by proc_pidpath does not prove the shell's
            // mapped executable. Closing therefore requires confirmation.
            assert_eq!(
                self.terminal.close_checked(false),
                TerminalCloseResult::Active
            );
            assert_eq!(
                self.terminal.close_checked(true),
                TerminalCloseResult::Closed
            );
        }
        #[cfg(target_os = "linux")]
        {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let outcome = self.terminal.close_checked(false);
                if outcome == TerminalCloseResult::Closed {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "Timed out waiting for unconfirmed shell close: {outcome:?}; screen:\n{}",
                    self.screen()
                );
                let _ = self.wakes.recv_timeout(Duration::from_millis(10));
            }
        }
    }

    fn assert_child_requires_confirmation(&self, command: &[u8], marker: &str) {
        self.terminal.input(command).unwrap();
        self.wait_for_text(marker);
        let pid = fs::read_to_string(self.home.path().join("child.pid"))
            .unwrap()
            .parse()
            .unwrap();
        // The marker precedes exec. Wait for the actual long-running child,
        // rather than mistaking shell setup or echoed input for live work.
        let mut child = None;
        self.wait_for("child running sleep", || {
            child = matching_job(pid, Some("sleep"));
            child.is_some()
        });
        #[cfg(target_os = "linux")]
        let holder = holder_of(pid);
        assert_eq!(
            self.terminal.close_checked(false),
            TerminalCloseResult::Active
        );
        assert_eq!(
            self.terminal.close_checked(true),
            TerminalCloseResult::Closed
        );
        // The holder's tree decided every inspection; none fell back to the
        // census.
        #[cfg(target_os = "linux")]
        {
            let (decided, census) =
                close_processes::family_tree_outcomes_for_test(holder.0, holder.1);
            assert!(decided >= 2, "the tree decided {decided} inspections");
            assert_eq!(census, 0, "inspections fell back to the census");
        }
        assert!(
            child
                .unwrap()
                .0
                .wait_for_exit(Duration::from_secs(10))
                .unwrap()
        );
    }
}

impl Drop for CloseSafetyShell {
    fn drop(&mut self) {
        // Join teardown before the isolated HOME disappears, even on panic.
        let _ = self.terminal.close_checked(true);
        let _ = self.terminal.shutdown();
    }
}

/// The pid and start time of the holder of the terminal whose session
/// `pid` is in.
#[cfg(target_os = "linux")]
fn holder_of(pid: libc::pid_t) -> (libc::pid_t, u64) {
    let field = |pid: libc::pid_t, index: usize| -> u64 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, fields) = stat.rsplit_once(')').unwrap();
        fields
            .split_whitespace()
            .nth(index)
            .unwrap()
            .parse()
            .unwrap()
    };
    // The session's leader is the root, whose parent is its holder.
    let holder = field(field(pid, 3) as libc::pid_t, 1) as libc::pid_t;
    (holder, field(holder, 19))
}

fn installed_fish() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    [PathBuf::from("/bin"), PathBuf::from("/usr/bin")]
        .into_iter()
        .chain(std::env::split_paths(&path))
        .map(|directory| directory.join("fish"))
        .find(|path| {
            fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

#[test]
fn an_idle_shell_requires_the_platforms_executable_proof_for_unconfirmed_close() {
    CloseSafetyShell::shell(Path::new("/bin/bash")).assert_idle_shell_close_policy();
}

#[test]
fn an_idle_fish_requires_the_platforms_executable_proof_for_unconfirmed_close() {
    let Some(fish) = installed_fish() else { return };
    CloseSafetyShell::shell(&fish).assert_idle_shell_close_policy();
}

#[test]
fn replacing_the_fish_package_does_not_make_its_idle_shell_active() {
    let Some(fish) = installed_fish() else { return };
    let package = tempdir().unwrap();
    let installed = package.path().join("fish");
    crate::test_fixture::copy_program(&fish, &installed).unwrap();
    let shell = CloseSafetyShell::shell(&installed);
    // Model a package manager replacing an executable while the old, now
    // unlinked image is still mapped by an interactive shell.
    let replacement = package.path().join("fish.new");
    fs::copy(&fish, &replacement).unwrap();
    fs::rename(replacement, &installed).unwrap();
    // A shell that is still finishing its own startup work is legitimately
    // active, so this waits for it to settle exactly as the test for an
    // untouched fish does. Asserting on the first inspection made the result
    // depend on how much a given fish release does after its first prompt.
    shell.assert_idle_shell_close_policy();
}

#[test]
fn an_exec_replacement_cannot_inherit_the_shells_idle_close_authority() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.assert_child_requires_confirmation(
        b"printf '%s' \"$$\" > child.pid; printf 'READY_%s\\n' EXEC; exec sleep 120\n",
        "READY_EXEC",
    );
}

#[test]
fn checked_close_delivers_its_kill_provenance_before_reporting_completion() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    assert_eq!(
        shell.terminal.close_checked(cfg!(target_os = "macos")),
        TerminalCloseResult::Closed
    );
    // close_checked joins teardown; its Exited event is already observable
    // even though an application's async close-completion message is not.
    assert!(shell.terminal.events().try_iter().any(|event| matches!(
        event,
        TerminalEvent::Exited {
            intentional: true,
            signal: Some(_),
            ..
        }
    )));
}

#[test]
fn checked_close_reports_the_workers_answer_when_inspection_spends_its_whole_budget() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let (inspected, inspection) = crossbeam_channel::bounded(1);
    let (resume, resumed) = crossbeam_channel::bounded(1);
    *shell
        .terminal
        .inner
        .published
        .close_inspection_gate
        .lock()
        .unwrap() = Some((inspected, resumed));
    let outcome = std::thread::scope(|scope| {
        let close = scope.spawn(|| shell.terminal.close_checked(true));
        let deadline = inspection.recv_timeout(Duration::from_secs(10)).unwrap();
        // Hold the worker well past its own deadline, as a host too busy for
        // the inspection to finish would, but within the caller's guard.
        std::thread::sleep(
            (deadline + WORKER_REPLY_GUARD / 2).saturating_duration_since(Instant::now()),
        );
        resume.send(()).unwrap();
        close.join().unwrap()
    });
    // The worker's answer is the reason its inspection failed or expired.
    let TerminalCloseResult::Unknown(detail) = outcome else {
        panic!("a close past its deadline cannot be confirmed: {outcome:?}");
    };
    assert_ne!(
        detail,
        crossbeam_channel::RecvTimeoutError::Timeout.to_string(),
        "the caller stopped waiting before the worker answered"
    );
}

#[test]
fn a_shell_builtin_read_uses_the_same_close_policy_as_an_idle_shell() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell
        .terminal
        .input(b"printf 'READY_%s\\n' BUILTIN; read reply\n")
        .unwrap();
    shell.wait_for_text("READY_BUILTIN");
    // This deliberately does not attempt to classify in-shell execution.
    shell.assert_idle_shell_close_policy();
}

#[test]
fn a_foreground_child_requires_confirmation_and_confirmed_close_terminates_it() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.assert_child_requires_confirmation(
        b"sh -c 'printf \"%s\" \"$$\" > child.pid; printf \"READY_%s\\n\" FOREGROUND; exec sleep 120'\n",
        "READY_FOREGROUND",
    );
}

#[test]
fn a_background_child_requires_confirmation_and_confirmed_close_terminates_it() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.assert_child_requires_confirmation(
        b"sleep 120 & printf '%s' \"$!\" > child.pid; printf 'READY_%s\\n' BACKGROUND\n",
        "READY_BACKGROUND",
    );
}

#[test]
fn ordinary_shutdown_resumes_an_already_stopped_jobs_hangup_handler() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let child = shutdown_job(
        &shell,
        // The shell doesn't exit before its job, so bash's exit-time SIGCONT
        // to stopped jobs can't be what resumes it, and it exits once the job
        // does, which ends the grace there.
        b"trap 'while kill -0 $(cat child.pid) 2>/dev/null; do sleep 0.05; done; exit 0' HUP; bash -c 'trap \"printf hup > stopped-hup; exit 0\" HUP; echo $$ > child.pid; while :; do sleep 0.05; done' &\n",
        Some("bash"),
    );
    shell
        .terminal
        .input(b"kill -STOP $(cat child.pid)\n")
        .unwrap();
    let pid = fs::read_to_string(shell.home.path().join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    shell.wait_for("the already-stopped background job", || job_is_stopped(pid));
    let started = Instant::now();
    let outcome = shell.terminal.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed < ShutdownBudget::PATIENT.hangup_grace,
        "a family that exits on hangup must end the grace early: {elapsed:?}"
    );
    assert!(
        shell.home.path().join("stopped-hup").exists(),
        "an already-stopped job must run its HUP handler before shutdown completes: {outcome:?}"
    );
    assert!(outcome.is_ok(), "shutdown: {outcome:?}");
    assert_eq!(
        fs::read(shell.home.path().join("stopped-hup")).unwrap(),
        b"hup"
    );
    assert!(child.0.wait_for_exit(Duration::ZERO).unwrap());
}

#[test]
fn ordinary_shutdown_reserves_hangup_grace_when_capture_exhausts_its_deadline() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    // The handler needs longer than the product grace and runs independently
    // of when the test thread is scheduled to observe shutdown.
    shell.terminal.input(b"trap '/bin/sleep 1 && printf hup > delayed-capture-hup; exit 0' HUP; printf '%s' \"$$\" > root.pid; printf 'READY_%s\\n' DELAY; read reply\n").unwrap();
    shell.wait_for_text("READY_DELAY");
    let root = pin_shutdown_process(
        fs::read_to_string(shell.home.path().join("root.pid"))
            .unwrap()
            .parse()
            .unwrap(),
    );
    // Capture gets half a second, which the injected delay uses up; the
    // hangup grace and a patient confirmation still follow it.
    let capture_budget = Duration::from_millis(500);
    let budget = ShutdownBudget {
        deadline: ShutdownBudget::PATIENT.confirmation_reserve
            + ShutdownBudget::PATIENT.hangup_grace
            + capture_budget,
        ..ShutdownBudget::PATIENT
    };
    shell.terminal.set_shutdown_budget_for_test(budget);
    let (finished, capture_finished) = crossbeam_channel::bounded(1);
    *shell
        .terminal
        .inner
        .published
        .shutdown_census_delay
        .lock()
        .unwrap() = Some(finished);
    let started = Instant::now();
    let outcome = shell.terminal.shutdown();
    let remaining = capture_finished
        .try_recv()
        .expect("the injected census must reach its deadline");
    assert!(
        remaining <= capture_budget,
        "capture had {remaining:?} left from its {capture_budget:?} budget"
    );
    assert!(
        outcome.is_ok(),
        "shutdown: {outcome:?} after {:?}, including the capture delay this test injects; {}",
        started.elapsed(),
        shutdown_evidence(&shell)
    );
    assert!(root.0.wait_for_exit(Duration::ZERO).unwrap());
    let marker = fs::read(shell.home.path().join("delayed-capture-hup"));
    assert!(
        matches!(&marker, Ok(bytes) if bytes == b"hup"),
        "the shell's HUP handler must finish: {marker:?}; {}",
        shutdown_evidence(&shell)
    );
}

#[test]
fn ordinary_shutdown_allows_a_background_jobs_hangup_handler_to_finish() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let child = shutdown_job(
        &shell,
        b"trap 'exit 3' HUP; bash -c 'trap \"printf hup > graceful-hup; exit 0\" HUP; echo $$ > child.pid; printf READY_GRACEFUL; while :; do sleep 0.05; done' &\n",
        Some("bash"),
    );
    let started = Instant::now();
    let outcome = shell.terminal.shutdown();
    // A family that exits on hangup closes the PTY at once; shutdown must not
    // wait out the hangup grace, let alone the drain budget kept for jobs
    // that linger.
    let elapsed = started.elapsed();
    assert!(
        elapsed < ShutdownBudget::PATIENT.hangup_grace,
        "a family that exits on hangup must end the grace early: {elapsed:?}"
    );
    assert!(
        outcome.is_ok(),
        "shutdown: {outcome:?}; HUP marker: {:?}; events: {:?}",
        fs::read(shell.home.path().join("graceful-hup")),
        shell.terminal.events().try_iter().collect::<Vec<_>>()
    );
    assert_eq!(
        fs::read(shell.home.path().join("graceful-hup")).unwrap(),
        b"hup",
        "ordinary shutdown must let the job run its HUP handler before escalation"
    );
    assert!(child.0.wait_for_exit(Duration::ZERO).unwrap());
}

#[test]
fn ordinary_shutdown_stops_a_hup_ignoring_background_job_after_its_shell_exits() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let child = shutdown_background_job(&shell);
    let budget = ShutdownBudget::PATIENT_PRODUCT_GRACE;
    shell.terminal.set_shutdown_budget_for_test(budget);
    let started = Instant::now();
    assert!(shell.terminal.shutdown().is_ok());
    assert!(
        started.elapsed() >= budget.hangup_grace,
        "a HUP-ignoring job must receive the existing grace before escalation"
    );
    assert!(
        started.elapsed() < budget.deadline - budget.confirmation_reserve,
        "escalation must follow the hangup grace, not wait for the deadline"
    );
    assert!(
        child.0.wait_for_exit(Duration::ZERO).unwrap(),
        "ordinary shutdown reported success but left its HUP-ignoring background job running"
    );
}

/// Starts a process that leaves the shell's session, with `redirections` for
/// its stdio, and returns it once the shell is idle again.
///
/// `setsid -f` forks into a new session and is reparented. It is not a job of
/// this terminal: cleanup must neither signal it nor wait on it to confirm the
/// terminal's own family.
fn process_outside_the_session(shell: &CloseSafetyShell, redirections: &str) -> ShutdownJob {
    #[cfg(target_os = "linux")]
    let command = "setsid -f sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60'";
    #[cfg(target_os = "macos")]
    let command = {
        fs::write(
            shell.home.path().join("setsid.py"),
            r#"import os
import signal
import sys

signal.signal(signal.SIGHUP, signal.SIG_IGN)
if os.fork():
    os._exit(0)
os.setsid()
with open("child.pid", "w") as pid_file:
    pid_file.write(str(os.getpid()))
os.execl(sys.argv[1], sys.argv[1], "--exact", sys.argv[2])
"#,
        )
        .unwrap();
        // The kernel can withhold the environment of the system's own
        // programs, and with it the marker the holder knows its terminal's
        // processes by. It shows that of this test program.
        format!(
            "{STAND_IN}=stand-in.ready /usr/bin/python3 setsid.py '{}' {STAND_IN_TEST}",
            std::env::current_exe().unwrap().display()
        )
    };
    #[cfg(target_os = "linux")]
    let executable = "sleep".to_owned();
    #[cfg(target_os = "macos")]
    let executable = std::env::current_exe()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let line = format!("{command} {redirections}; printf 'READY_%s\\n' FORKED\n");
    let outside = shutdown_job(shell, line.as_bytes(), Some(&executable));
    // Until the process that forked it exits, it is that job's child.
    shell.wait_for_text("READY_FORKED");
    #[cfg(target_os = "macos")]
    {
        // The test harness prints before it runs the stand-in. Once the
        // shell's exit has revoked the terminal, that would end it.
        shell.wait_for("the stand-in to have printed all it does", || {
            shell.home.path().join("stand-in.ready").exists()
        });
        let marker = format!("{}=", holder::CUSTODY_MARKER_ENV);
        assert!(
            crate::process::inspect::arguments(outside.0.pid())
                .unwrap()
                .environment
                .iter()
                .any(|entry| entry.starts_with(marker.as_bytes())),
            "the holder can't report a process whose marker it can't read"
        );
    }
    outside
}

#[cfg(target_os = "macos")]
const STAND_IN: &str = "CAGENTS_TEST_PROCESS_OUTSIDE_THE_SESSION";
#[cfg(target_os = "macos")]
const STAND_IN_TEST: &str =
    "terminal::worker::close_tests::stands_in_for_a_process_outside_the_session";

/// The process [`process_outside_the_session`] starts, and nothing otherwise.
/// It writes the file it is given once it only sleeps.
#[cfg(target_os = "macos")]
#[test]
fn stands_in_for_a_process_outside_the_session() {
    if let Some(ready) = std::env::var_os(STAND_IN) {
        fs::write(ready, "").unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn ordinary_shutdown_leaves_a_process_that_left_the_session_holding_the_pty() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let outside = process_outside_the_session(&shell, "");
    let started = Instant::now();
    let outcome = shell.terminal.shutdown();
    let elapsed = started.elapsed();
    assert!(outcome.is_ok(), "shutdown: {outcome:?}");
    assert!(
        elapsed < ShutdownBudget::PATIENT.deadline / 2,
        "a PTY held outside the family must not delay shutdown: {elapsed:?}"
    );
    assert!(
        !outside.0.wait_for_exit(Duration::ZERO).unwrap(),
        "ordinary shutdown must not stop a process outside the terminal's family"
    );
}

/// The holder reports what outlives the root together with its exit, so a
/// natural end always knows about this process, while a shutdown may not yet.
#[test]
fn a_terminal_completes_while_a_process_that_left_its_session_runs_on() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let outside = process_outside_the_session(&shell, "</dev/null >/dev/null 2>&1");
    shell.terminal.input(b"exit 3\n").unwrap();
    let events = shell.terminal.events();
    shell.wait_for("the terminal to report its own end", || {
        events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Completed { exit_code: 3, .. }))
    });
    assert!(
        !outside.0.wait_for_exit(Duration::ZERO).unwrap(),
        "a terminal's end must not stop a process outside its family"
    );
}

#[test]
fn ordinary_shutdown_retains_the_cleanup_obligation_after_observing_shell_exit() {
    assert_cleanup_obligation_retained(false);
}

#[test]
fn natural_eof_retains_the_cleanup_obligation_for_a_job_without_pty_descriptors() {
    assert_cleanup_obligation_retained(true);
}

#[cfg(target_os = "linux")]
#[test]
fn natural_eof_waits_for_the_live_threads_of_a_redirected_job() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    fs::write(
        shell.home.path().join("job.py"),
        r#"import ctypes, os, signal, threading, time
signal.signal(signal.SIGHUP, signal.SIG_IGN)
threading.Thread(target=time.sleep, args=(60,)).start()
with open("child.pid", "w") as pid:
    print(os.getpid(), file=pid)
ctypes.CDLL(None).pthread_exit(None)
"#,
    )
    .unwrap();
    shell
        .terminal
        .input(b"/usr/bin/python3 job.py </dev/null >/dev/null 2>&1 &\n")
        .unwrap();
    let mut child = None;
    shell.wait_for("the job's thread-group leader to exit", || {
        let Some(pid) = fs::read_to_string(shell.home.path().join("child.pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
        else {
            return false;
        };
        let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
            return false;
        };
        if crate::model::agent_recovery::process_stat_fields(&stat)
            .and_then(|mut fields| fields.next())
            != Some("Z")
        {
            return false;
        }
        child = Some(pin_shutdown_process(pid));
        true
    });
    let child = child.unwrap();
    assert!(!child.0.exited().unwrap());
    shell.terminal.input(b"exit 3\n").unwrap();
    let events = shell.terminal.events();
    shell.wait_for("shell exit", || {
        events
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Exited { exit_code: 3, .. }))
    });
    let still_live = Instant::now() + Duration::from_millis(250);
    while let Ok(event) = events.recv_deadline(still_live) {
        assert!(
            !unconfirmed_child_cleanup(&event) && !matches!(event, TerminalEvent::Completed { .. }),
            "cleanup settled while the redirected job was live: {event:?}"
        );
    }
    // The remaining thread ends inside the cleanup budget, with no PTY event
    // to wake the worker. A session recheck must publish completion.
    assert!(child.0.signal(libc::SIGTERM).unwrap());
    shell.wait_for("cleanup to confirm the last thread exited", || {
        shell.terminal.is_completed()
    });
}

struct RegisteredShell {
    shell: CloseSafetyShell,
    reaper: crate::daemon::child_reaper::TestService,
    holders: PathBuf,
    _lease: crate::daemon::HostLease,
    _runtime: Option<tempfile::TempDir>,
}

fn registered_shell() -> RegisteredShell {
    let runtime = tempfile::Builder::new().prefix("tr-").tempdir().unwrap();
    let mut shell = registered_shell_in(runtime.path());
    shell._runtime = Some(runtime);
    shell
}

fn registered_shell_in(runtime: &Path) -> RegisteredShell {
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
    };
    let directory = runtime.join(crate::instance::runtime_subdirectory());
    let paths = crate::daemon::RuntimePaths {
        socket: directory.join(crate::terminal::ipc::SOCKET_FILE_NAME),
        lock: directory.join("cagentsd.lock"),
        directory,
    };
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let reaper = crate::daemon::child_reaper::TestService::new(2);
    let shell = CloseSafetyShell::spawn_with_reservation(
        Path::new("/bin/bash"),
        &[],
        Some(&proof),
        Some(reaper.reserve().unwrap()),
        Some(runtime),
    );
    shell.wait_for_text("CLOSE_READY>");
    RegisteredShell {
        shell,
        reaper,
        holders: paths.directory.join("holders"),
        _lease: lease,
        _runtime: None,
    }
}

#[test]
fn checked_close_retries_natural_cleanup_on_the_original_handle() {
    let fixture = registered_shell();
    let shell = &fixture.shell;
    let owner = shell.terminal.holder_identity().unwrap().clone();
    let holder = pin_shutdown_process(owner.holder.pid);
    let socket = crate::terminal::holder::socket(&fixture.holders, owner.terminal);
    let receipt = fixture.holders.join(format!(
        "{}-{}-{}.closed",
        owner.terminal, owner.holder.pid, owner.holder.start
    ));
    let neighbor = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let unrelated = shutdown_background_job(&neighbor);
    fs::write(
        shell.home.path().join("job.py"),
        r#"import os, pathlib, signal, time
signal.signal(signal.SIGHUP, signal.SIG_IGN)
pathlib.Path("child.pid").write_text(str(os.getpid()))
deadline = time.monotonic() + 60
while time.monotonic() < deadline and not pathlib.Path("finish").exists():
    time.sleep(0.02)
"#,
    )
    .unwrap();
    let child = shutdown_job(
        shell,
        b"/usr/bin/python3 job.py </dev/null >/dev/null 2>&1 &\n",
        None,
    );
    shell
        .terminal
        .set_shutdown_budget_for_test(ShutdownBudget::PRODUCT);
    shell
        .terminal
        .input(b"printf 'FINAL_%s\\n' SCREEN; exit 3\n")
        .unwrap();
    let events = shell.terminal.events();
    let mut observed = Vec::new();
    shell.wait_for("natural cleanup to time out and the worker to join", || {
        observed.extend(events.try_iter());
        observed.iter().any(unconfirmed_child_cleanup) && shell.terminal.worker_joined_for_test()
    });
    shell.wait_for_text("FINAL_SCREEN");
    assert!(shell.terminal.viewport_snapshot(None, None, true).is_ok());
    // With allow_active = false, the proved redirected job asks instead of
    // closing, leaving both the job and the original holder intact.
    assert!(matches!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active | TerminalCloseResult::Unconfirmed { .. }
    ));
    assert!(!shell.terminal.is_completed());
    assert!(!child.0.exited().unwrap());
    assert!(!unrelated.0.exited().unwrap());
    assert_eq!(
        crate::terminal::holder::evidence(&socket).unwrap(),
        Some(owner.clone())
    );
    assert!(!receipt.exists());

    fs::write(shell.home.path().join("finish"), "").unwrap();
    assert!(child.0.wait_for_exit(Duration::from_secs(5)).unwrap());
    #[cfg(target_os = "linux")]
    {
        close_processes::fail_next_census_for_test();
        assert!(matches!(
            shell.terminal.close_checked(false),
            TerminalCloseResult::Unknown(_)
        ));
        assert!(!shell.terminal.is_completed());
        assert!(!receipt.exists());
    }

    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Closed
    );
    assert_eq!(
        shell.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
    assert!(shell.terminal.is_completed());
    observed.extend(events.try_iter());
    assert_eq!(
        observed
            .iter()
            .filter(|event| matches!(event, TerminalEvent::Completed { .. }))
            .collect::<Vec<_>>(),
        vec![&TerminalEvent::Completed {
            exit_code: 3,
            signal: None,
            intentional: false
        }]
    );
    // Closed proves the family's cleanup. The released holder then writes its
    // receipt and exits; a busy host can take longer than the release grace,
    // and the daemon then keeps the holder rather than killing it.
    assert!(
        holder
            .0
            .wait_for_exit(crate::test_timing::EVENTUALLY)
            .unwrap()
    );
    assert!(receipt.is_file());
    assert!(!socket.exists());
    assert!(!unrelated.0.exited().unwrap());
    neighbor
        .terminal
        .input(b"printf 'STILL_%s\\n' RUNNING\n")
        .unwrap();
    neighbor.wait_for_text("STILL_RUNNING");
}

/// #7761: a root that exited can leave a job writing to the terminal, which
/// keeps it open. Close asks about that job, as it would were the root still
/// running, leaves it running until allowed, and then stops it.
#[cfg(target_os = "linux")]
#[test]
fn checked_close_asks_about_and_stops_a_job_that_outlives_its_root() {
    let fixture = registered_shell();
    let shell = &fixture.shell;
    let owner = shell.terminal.holder_identity().unwrap().clone();
    fs::write(
        shell.home.path().join("job.py"),
        r#"import os, pathlib, signal, time
signal.signal(signal.SIGHUP, signal.SIG_IGN)
pathlib.Path("child.pid").write_text(str(os.getpid()))
deadline = time.monotonic() + 60
while time.monotonic() < deadline:
    try:
        os.write(1, b"JOB_TICK\n")
    except OSError:
        pass
    time.sleep(0.05)
"#,
    )
    .unwrap();
    let child = shutdown_job(shell, b"/usr/bin/python3 job.py &\n", None);
    let pid = child.0.pid() as libc::pid_t;
    let events = shell.terminal.events();
    shell.terminal.input(b"exit 3\n").unwrap();
    let mut observed = Vec::new();
    shell.wait_for("the root's exit while its job runs", || {
        observed.extend(events.try_iter());
        observed
            .iter()
            .any(|event| matches!(event, TerminalEvent::Exited { exit_code: 3, .. }))
    });
    assert!(!shell.terminal.is_completed());

    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert!(!child.0.exited().unwrap());
    assert!(!job_is_stopped(pid), "the job resumes after the question");
    assert!(!shell.terminal.is_completed());

    assert_eq!(
        shell.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
    assert!(
        child
            .0
            .wait_for_exit(crate::test_timing::EVENTUALLY)
            .unwrap()
    );
    shell.wait_for("the closed terminal to complete", || {
        shell.terminal.is_completed()
    });
    // The holder's tree decided every step; none fell back.
    let (decided, fell_back) =
        close_processes::family_tree_outcomes_for_test(owner.holder.pid, owner.holder.start);
    assert!(decided > 0);
    assert_eq!(fell_back, 0);
}

/// A terminal with a job of its own, and one that shows a holder's name while
/// the registry, once `spoil` is done with it, can't say whether it is one.
#[cfg(target_os = "linux")]
fn assert_close_leaves_and_names_a_suspected_holder(spoil: fn(&Path), mend: fn(&Path)) {
    if super::tests::isolated_retirement_worker_case() {
        return;
    }
    // The registry this process reads when it closes the terminal.
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").unwrap();
    let fixture = registered_shell_in(Path::new(&runtime));
    let shell = &fixture.shell;
    let job = shutdown_background_job(shell);
    fs::remove_file(shell.home.path().join("child.pid")).unwrap();
    std::os::unix::fs::symlink("/bin/sleep", shell.home.path().join("cagents-holder")).unwrap();
    let suspect = shutdown_job(
        shell,
        b"sh -c 'trap \"\" HUP; echo $$ > child.pid; exec ./cagents-holder 60' &\n",
        Some("sleep"),
    );
    let pid = suspect.0.pid() as libc::pid_t;
    shell.wait_for("the job to take a holder's name", || {
        fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name == "cagents-holder\n")
    });

    spoil(&fixture.holders);
    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    let closed = shell.terminal.close_checked(true);
    mend(&fixture.holders);
    let TerminalCloseResult::Unconfirmed { processes, .. } = closed else {
        panic!("the process left was not named: {closed:?}");
    };
    let named: Vec<_> = processes
        .iter()
        .map(|process| (process.process.pid, process.name.as_str(), process.proved))
        .collect();
    assert_eq!(named, [(pid, "cagents-holder", false)]);
    assert!(job.0.wait_for_exit(crate::test_timing::EVENTUALLY).unwrap());
    assert!(!suspect.0.exited().unwrap(), "it may hold another session");
    assert!(!job_is_stopped(pid));
}

#[cfg(target_os = "linux")]
#[test]
fn checked_close_leaves_and_names_what_an_unreadable_record_may_name() {
    assert_close_leaves_and_names_a_suspected_holder(
        |holders| fs::write(holders.join("unreadable.json"), "{").unwrap(),
        |holders| fs::remove_file(holders.join("unreadable.json")).unwrap(),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn checked_close_works_while_the_registry_directory_is_unusable() {
    assert_close_leaves_and_names_a_suspected_holder(
        |holders| fs::set_permissions(holders, fs::Permissions::from_mode(0o755)).unwrap(),
        |holders| fs::set_permissions(holders, fs::Permissions::from_mode(0o700)).unwrap(),
    );
}

/// #7761's question is only for running jobs: a root that exits alone, its
/// last output still on the way, closes without one.
#[cfg(target_os = "linux")]
#[test]
fn checked_close_of_a_root_that_exited_alone_does_not_ask() {
    let fixture = registered_shell();
    let shell = &fixture.shell;
    let events = shell.terminal.events();
    shell
        .terminal
        .input(b"head -c 1000000 /dev/zero | tr '\\0' x; exit 4\n")
        .unwrap();
    let mut observed = Vec::new();
    shell.wait_for("the root's exit", || {
        observed.extend(events.try_iter());
        observed
            .iter()
            .any(|event| matches!(event, TerminalEvent::Exited { exit_code: 4, .. }))
    });

    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Closed
    );
    shell.wait_for("the closed terminal to complete", || {
        shell.terminal.is_completed()
    });
}

fn assert_cleanup_obligation_retained(redirect_job_io: bool) {
    let fixture = registered_shell();
    let shell = &fixture.shell;
    let owner = shell.terminal.holder_identity().unwrap().clone();
    assert!(owner.holder.is_current());
    let registered_holder = pin_shutdown_process(owner.holder.pid);
    let child = if redirect_job_io {
        shutdown_job(
            shell,
            b"sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60' </dev/null >/dev/null 2>&1 &\n",
            Some("sleep"),
        )
    } else {
        shutdown_background_job(shell)
    };
    let budget = ShutdownBudget {
        join: ShutdownBudget::PATIENT.join,
        ..ShutdownBudget::PRODUCT
    };
    shell.terminal.set_shutdown_budget_for_test(budget);
    shell.terminal.input(b"exit 3\n").unwrap();
    shell.wait_for("the worker's actual shell exit report", || {
        shell.terminal.events().try_iter().any(|event| {
            matches!(
                event,
                TerminalEvent::Exited {
                    exit_code: 3,
                    signal: None,
                    ..
                }
            )
        })
    });
    assert!(!child.0.wait_for_exit(Duration::ZERO).unwrap());
    let mut events = Vec::new();
    if redirect_job_io || cfg!(target_os = "macos") {
        // Wait for the natural decision before requesting any shutdown.
        shell.wait_for("the natural PTY EOF cleanup decision", || {
            events.extend(shell.terminal.events().try_iter());
            events.iter().any(|event| {
                matches!(event, TerminalEvent::Completed { .. }) || unconfirmed_child_cleanup(event)
            })
        });
        assert!(
            events.iter().any(unconfirmed_child_cleanup),
            "PTY EOF must leave cleanup unconfirmed while the job lives: {events:?}"
        );
    }
    let unpublished = fixture.reaper.reserve().unwrap();
    let drain = fixture.reaper.begin_exit_drain();
    let started = Instant::now();
    assert!(shell.terminal.shutdown().is_err());
    assert!(started.elapsed() < budget.join);
    assert!(!shell.terminal.is_completed());
    assert!(shell.terminal.worker_joined_for_test());
    events.extend(shell.terminal.events().try_iter());
    assert!(
        events.iter().any(unconfirmed_child_cleanup),
        "shutdown took {:?}; events: {events:?}; one process census now: {}",
        started.elapsed(),
        census_cost()
    );
    // SAFETY: Query the session of the pinned fixture job without signalling it.
    assert_eq!(
        unsafe { libc::getsid(child.0.pid() as libc::pid_t) },
        owner.root.pid,
        "cleanup must leave the same-session job running"
    );
    assert!(!registered_holder.0.wait_for_exit(Duration::ZERO).unwrap());
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TerminalEvent::Completed { .. }))
    );
    assert!(
        !drain.try_seal_absence(),
        "an unrelated unpublished exact-child ticket must still block ordinary shutdown"
    );
    drop(unpublished);
    assert!(
        drain.try_seal_absence(),
        "unconfirmed registered cleanup must release ordinary shutdown's wait: {}",
        drain.pending_description()
    );
    // Finish only this harness's exact job and holder after the shutdown
    // assertions; a live recoverable holder must not escape the test.
    drop(child);
    drop(registered_holder);
}

fn unconfirmed_child_cleanup(event: &TerminalEvent) -> bool {
    matches!(
        event,
        TerminalEvent::Error {
            operation: "wait for child" | "wait for processes left running",
            message,
        } if message == "Terminal process cleanup remains unconfirmed"
    )
}

#[test]
fn ordinary_shutdown_force_kills_its_pinned_root_when_the_census_fails() {
    use std::os::unix::process::ExitStatusExt;
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell
        .terminal
        .input(b"trap '' HUP; trap 'printf exited > unexpected-root-exit' EXIT; printf '%s' \"$$\" > root.pid; printf 'READY_%s\\n' CENSUS; read reply\n")
        .unwrap();
    shell.wait_for_text("READY_CENSUS");
    let pid = fs::read_to_string(shell.home.path().join("root.pid"))
        .unwrap()
        .parse()
        .unwrap();
    let root = pin_shutdown_process(pid);
    shell
        .terminal
        .inner
        .published
        .shutdown_census_failure
        .store(true, Ordering::Release);
    // The root ignores its hangup, so it is killed once the grace runs out.
    shell
        .terminal
        .set_shutdown_budget_for_test(ShutdownBudget::PATIENT_PRODUCT_GRACE);
    let started = Instant::now();
    assert!(shell.terminal.shutdown().is_ok());
    assert!(started.elapsed() < ShutdownBudget::PATIENT.join);
    assert!(root.0.wait_for_exit(Duration::ZERO).unwrap());
    assert!(!shell.home.path().join("unexpected-root-exit").exists());
    assert!(shell.terminal.is_completed());
    let expected_signal = ExitStatus::from(std::process::ExitStatus::from_raw(libc::SIGKILL))
        .signal()
        .unwrap()
        .to_owned();
    let events = shell.terminal.events().try_iter().collect::<Vec<_>>();
    assert!(events.iter().any(|event| matches!(
        event,
        TerminalEvent::Exited { signal: Some(signal), .. } if signal == &expected_signal
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TerminalEvent::Error { .. }))
    );
}

struct ShutdownJob(crate::pinned_process::PinnedProcess);

impl Drop for ShutdownJob {
    fn drop(&mut self) {
        let _ = self.0.signal(libc::SIGKILL);
        let _ = self.0.wait_for_exit(Duration::from_secs(1));
    }
}

fn shutdown_background_job(shell: &CloseSafetyShell) -> ShutdownJob {
    shutdown_job(
        shell,
        b"trap 'exit 3' HUP; sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60' &\n",
        Some("sleep"),
    )
}

/// How one census of this host's processes goes now, and how long it takes.
/// Shutdown confirms cleanup through such censuses within fixed reserves, so
/// a host with many processes, or a loaded one, can run out of them.
fn census_cost() -> String {
    let started = Instant::now();
    let result = close_processes::session_status(0, None, started + Duration::from_secs(30));
    format!("{result:?} in {:?}", started.elapsed())
}

/// What a failed shutdown assertion needs to tell its causes apart: the
/// worker's reported events and the host's census cost.
fn shutdown_evidence(shell: &CloseSafetyShell) -> String {
    format!(
        "events: {:?}; one process census now: {}",
        shell.terminal.events().try_iter().collect::<Vec<_>>(),
        census_cost()
    )
}

fn pin_shutdown_process(pid: libc::pid_t) -> ShutdownJob {
    ShutdownJob(
        crate::pinned_process::PinnedProcess::open_unreaped(pid as u32)
            .expect("pin the fixture's exact terminal process"),
    )
}

/// Runs `command` in the background and pins the job it records in
/// `child.pid`: once that runs `executable`, for a job whose shell records it
/// before becoming the job. One that records itself is already what it will
/// be, and on a Mac python3 is a stand-in for an executable of another name.
fn shutdown_job(shell: &CloseSafetyShell, command: &[u8], executable: Option<&str>) -> ShutdownJob {
    shell.terminal.input(command).unwrap();
    let mut child = None;
    shell.wait_for("background job readiness", || {
        let Some(pid) = fs::read_to_string(shell.home.path().join("child.pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
        else {
            return false;
        };
        child = matching_job(pid, executable);
        child.is_some()
    });
    child.unwrap()
}

fn matching_job(pid: libc::pid_t, executable: Option<&str>) -> Option<ShutdownJob> {
    let pin = crate::pinned_process::PinnedProcess::open(pid as u32).ok()?;
    if let Some(executable) = executable
        && pin.executable().ok()?.file_name() != Some(OsStr::new(executable))
    {
        return None;
    }
    Some(ShutdownJob(pin))
}

#[cfg(target_os = "linux")]
pub(super) fn job_is_stopped(pid: libc::pid_t) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, fields)| fields.starts_with('T'))
    })
}

#[cfg(target_os = "macos")]
pub(super) fn job_is_stopped(pid: libc::pid_t) -> bool {
    crate::process::table::record(pid).is_ok_and(|record| record.bsd.pbsi_status == libc::SSTOP)
}

#[test]
fn a_non_shell_root_command_requires_confirmation() {
    let command = CloseSafetyShell::spawn(Path::new("/bin/sleep"), &["120"]);
    assert_eq!(
        command.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert_eq!(
        command.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
}

#[test]
fn an_interactive_shell_command_requires_confirmation_even_without_child_jobs() {
    let command = CloseSafetyShell::spawn(
        Path::new("/bin/bash"),
        &["-ic", "printf 'READY_%s\\n' COMMAND; read reply"],
    );
    command.wait_for_text("READY_COMMAND");
    assert_eq!(
        command.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert_eq!(
        command.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
}

#[test]
fn a_shell_script_requires_confirmation_even_without_child_jobs() {
    let scripts = tempdir().unwrap();
    let script = scripts.path().join("read.sh");
    fs::write(&script, "printf 'READY_%s\\n' SCRIPT; read reply\n").unwrap();
    let command = CloseSafetyShell::spawn(Path::new("/bin/bash"), &[script.to_str().unwrap()]);
    command.wait_for_text("READY_SCRIPT");
    assert_eq!(
        command.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert_eq!(
        command.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
}

/// A key the shell saw go down, whose view went away before its release.
/// An update counts it as no activity, since moving the terminal releases it,
/// but leaves it held, since the update can still be declined; a close sends
/// no release, so it confirms first.
#[cfg(target_os = "linux")]
#[test]
fn an_owed_release_is_no_activity_to_an_update_but_keeps_a_close_active() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell
        .terminal
        .input(b"printf '\\033[>2uK%sY\\n' ON\r")
        .unwrap();
    shell.wait_for_text("KONY");
    let arrow = |action| KeyInput {
        action,
        key: TerminalKey::ArrowDown,
        modifiers: KeyModifiers::default(),
        text: None,
        unshifted_codepoint: None,
    };
    shell.terminal.key(arrow(KeyAction::Press)).unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let snapshot = loop {
        match shell.terminal.prepare_upgrade() {
            Ok(snapshot) => break snapshot,
            Err(error) => {
                assert!(!error.to_string().contains("pending release"), "{error}");
                assert!(Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    assert!(!snapshot.active, "the hold counted as activity");
    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active
    );

    // Its release is the only difference: the shell then closes unconfirmed.
    shell.terminal.key(arrow(KeyAction::Release)).unwrap();
    shell.assert_idle_shell_close_policy();
}

#[test]
fn a_modifier_whose_release_went_to_another_view_leaves_an_idle_shell_idle() {
    // A shortcut held with a modifier moved focus away, so the release went
    // to another view. The child never saw the press.
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell
        .terminal
        .key(KeyInput {
            action: KeyAction::Press,
            key: TerminalKey::Unidentified,
            modifiers: KeyModifiers::default(),
            text: None,
            unshifted_codepoint: None,
        })
        .unwrap();
    shell.assert_idle_shell_close_policy();
}

/// An update's review predicts, from running processes, what preparing finds
/// once it stops them: a background job, and an orphan its holder adopted,
/// are each other's unrelated jobs.
#[test]
fn an_upgrade_preview_finds_the_family_preparing_stops() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell
        .terminal
        .input(b"sleep 300 & echo \"J${!}J\"; (sleep 301 & echo \"O${!}O\")\r")
        .unwrap();
    let pid = |marker: char| {
        let mut found = None;
        shell.wait_for("the job's pid", || {
            let screen = shell.screen();
            // The echoed command line names no pid; its output does, once
            // its closing marker is drawn too.
            let mut parts = screen.split(marker);
            parts.next_back();
            found = parts.find_map(|pid| pid.parse::<i32>().ok());
            found.is_some()
        });
        found.unwrap()
    };
    let (job, orphan) = (pid('J'), pid('O'));
    // The subshell prints the orphan's pid while it is still its parent. Only
    // its new parent is outside the terminal's session.
    let session = |pid| {
        // SAFETY: getsid only reads a process's session.
        unsafe { libc::getsid(pid) }
    };
    let adopted = crate::pinned_process::PinnedProcess::open(orphan as u32).unwrap();
    shell.wait_for("the orphan's new parent", || {
        let parent = adopted.parent_pid().unwrap();
        session(parent as libc::pid_t) != session(orphan)
    });
    let preview = shell.terminal.preview_upgrade().unwrap();
    assert!(preview.active && preview.refusal.is_none());
    let deadline = Instant::now() + Duration::from_secs(10);
    let snapshot = loop {
        match shell.terminal.prepare_upgrade() {
            Ok(snapshot) => break snapshot,
            Err(error) => {
                assert!(Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    assert!(snapshot.active);
    // The shell is the job's ancestor, so only the orphan, which the shell
    // no longer parents, makes the job's tree not the agent's alone.
    for agent in [job, orphan] {
        assert!(!snapshot.only_agent_tree(agent));
        assert!(!UpgradeView::only_agent_tree(&preview, agent));
    }
    drop(snapshot);
    assert_eq!(
        shell.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
}

/// What closing would stop is named: a script by its file, and what runs in
/// front of the terminal first. The shell itself isn't, and nor is anything
/// said after a program's name.
#[test]
fn what_a_terminal_runs_is_named() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let running = || {
        let answer = shell.terminal.ask_running_programs().unwrap();
        answer(Instant::now() + Duration::from_secs(5)).unwrap()
    };
    shell.wait_for("an idle shell", || running().is_empty());

    fs::write(shell.home.path().join("watch.sh"), "sleep 60\n:\n").unwrap();
    shell
        .terminal
        .input(b"sleep 61 & bash watch.sh s3cret\n")
        .unwrap();
    shell.wait_for("both to be named", || {
        running() == ["bash watch.sh", "sleep"]
    });
    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert_eq!(
        shell.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
}

/// A daemon a shell starts in its own session, as `ssh-agent` or a `tmux`
/// server does, outlives its terminal; preparing an update does not stop it,
/// so the review must not count it as the terminal's work either.
#[cfg(target_os = "linux")]
#[test]
fn an_upgrade_preview_leaves_out_a_daemon_in_its_own_session() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    let pid_file = shell.home.path().join("daemon.pid");
    shell
        .terminal
        .input(
            format!(
                "setsid -f sh -c 'echo $$ > {}; exec sleep 303'; echo \"S${{?}}S\"\r",
                pid_file.display()
            )
            .as_bytes(),
        )
        .unwrap();
    shell.wait_for("the daemon to start", || {
        shell.screen().contains("S0S")
            && fs::read_to_string(&pid_file).is_ok_and(|pid| pid.trim().parse::<i32>().is_ok())
    });
    let daemon: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    struct Stop(i32);
    impl Drop for Stop {
        fn drop(&mut self) {
            // SAFETY: the test started this process and nothing reaps it here.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
    let _stop = Stop(daemon);
    let preview = shell.terminal.preview_upgrade().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let snapshot = loop {
        match shell.terminal.prepare_upgrade() {
            Ok(snapshot) => break snapshot,
            Err(error) => {
                assert!(Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    assert!(!snapshot.active && !preview.active);
    drop(snapshot);
    shell.assert_idle_shell_close_policy();
}

#[test]
fn retained_natural_cleanup_with_redirected_job_asks_then_stops_it() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.terminal.set_shutdown_budget_for_test(ShutdownBudget {
        deadline: Duration::from_millis(150),
        ..ShutdownBudget::PATIENT
    });
    let job = shutdown_job(
        &shell,
        b"trap '' HUP; sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60' </dev/null >/dev/null 2>&1 &\n",
        Some("sleep"),
    );
    shell.terminal.input(b"exit 0\n").unwrap();
    shell.wait_for("natural cleanup retention after PTY EOF", || {
        shell.terminal.awaiting_natural_cleanup()
    });
    assert!(
        !job.0.wait_for_exit(Duration::ZERO).unwrap(),
        "the redirected job must still run once NaturalCleanup is parked"
    );
    let reported = shell
        .terminal
        .events()
        .try_iter()
        .filter_map(|event| match event {
            TerminalEvent::Error { operation, .. } => Some(operation),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reported, ["wait for processes left running"]);
    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert!(
        !job.0.wait_for_exit(Duration::ZERO).unwrap(),
        "asking must leave the redirected job running"
    );
    assert!(
        shell.terminal.awaiting_natural_cleanup(),
        "declining active close must keep NaturalCleanup parked"
    );
    assert_eq!(
        shell.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
    assert!(
        job.0.wait_for_exit(Duration::from_secs(5)).unwrap(),
        "confirmed close must stop the retained redirected job"
    );
    assert!(shell.terminal.is_completed());
}

/// The shell's own job keeps the cleanup pending after the shell's exit. A
/// confirmed close then sets out to stop that job and a process that left the
/// session, so neither may drop out of the cleanup when the close fails.
#[test]
fn a_failed_confirmed_close_keeps_waiting_for_a_process_outside_the_session() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.terminal.set_shutdown_budget_for_test(ShutdownBudget {
        deadline: Duration::from_millis(150),
        ..ShutdownBudget::PATIENT
    });
    let outside = process_outside_the_session(&shell, "</dev/null >/dev/null 2>&1");
    fs::remove_file(shell.home.path().join("child.pid")).unwrap();
    let job = shutdown_job(
        &shell,
        b"trap '' HUP; sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60' </dev/null >/dev/null 2>&1 &\n",
        Some("sleep"),
    );
    shell.terminal.input(b"exit 0\n").unwrap();
    shell.wait_for("natural cleanup retention after PTY EOF", || {
        shell.terminal.awaiting_natural_cleanup()
    });

    close_processes::fail_next_kill_for_test();
    let failed = shell
        .terminal
        .close_retained_cleanup(true, Instant::now() + Duration::from_secs(5));
    assert!(
        matches!(failed, TerminalCloseResult::Unconfirmed { .. }),
        "{failed:?}"
    );
    assert!(!outside.0.wait_for_exit(Duration::ZERO).unwrap());

    // With the session empty, only the failed close still accounts for the
    // process outside it.
    assert!(job.0.signal(libc::SIGKILL).unwrap());
    shell.wait_for("the shell's own job to be reaped", || {
        job.0.reaped().unwrap()
    });
    assert_eq!(
        shell.terminal.close_checked(false),
        TerminalCloseResult::Active
    );
    assert!(!shell.terminal.is_completed());
    assert_eq!(
        shell.terminal.close_checked(true),
        TerminalCloseResult::Closed
    );
    assert!(outside.0.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert!(shell.terminal.is_completed());
}

#[test]
fn a_terminal_completes_once_what_its_program_left_running_ends() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.terminal.set_shutdown_budget_for_test(ShutdownBudget {
        deadline: Duration::from_millis(150),
        ..ShutdownBudget::PATIENT
    });
    let job = shutdown_job(
        &shell,
        b"trap '' HUP; sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60' </dev/null >/dev/null 2>&1 &\n",
        Some("sleep"),
    );
    shell.terminal.input(b"exit 3\n").unwrap();
    shell.wait_for("natural cleanup retention after PTY EOF", || {
        shell.terminal.awaiting_natural_cleanup()
    });
    assert!(!shell.terminal.is_completed());
    job.0.signal(libc::SIGKILL).unwrap();
    shell.wait_for("the terminal to report its own end", || {
        shell
            .terminal
            .events()
            .try_iter()
            .any(|event| matches!(event, TerminalEvent::Completed { exit_code: 3, .. }))
    });
    assert!(shell.terminal.is_completed());
}

#[test]
fn abandoning_retained_natural_cleanup_retires_terminal_and_leaves_job_running() {
    let shell = CloseSafetyShell::shell(Path::new("/bin/bash"));
    shell.terminal.set_shutdown_budget_for_test(ShutdownBudget {
        deadline: Duration::from_millis(150),
        ..ShutdownBudget::PATIENT
    });
    let job = shutdown_job(
        &shell,
        b"trap '' HUP; sh -c 'trap \"\" HUP; echo $$ > child.pid; exec sleep 60' </dev/null >/dev/null 2>&1 &\n",
        Some("sleep"),
    );
    shell.terminal.input(b"exit 0\n").unwrap();
    shell.wait_for("natural cleanup retention after PTY EOF", || {
        shell.terminal.awaiting_natural_cleanup()
    });
    assert_eq!(
        shell
            .terminal
            .abandon_exited_terminal(Instant::now() + Duration::from_secs(5)),
        TerminalCloseResult::Closed
    );
    assert!(shell.terminal.is_completed());
    assert!(
        !job.0.wait_for_exit(Duration::ZERO).unwrap(),
        "abandoning an exited terminal must leave lingering jobs running"
    );
}
