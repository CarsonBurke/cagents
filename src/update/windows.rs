//! Prove native presentation before changing daemon ownership, and retain the
//! window slots separately from daemon recovery.
use super::*;
#[cfg(target_os = "linux")]
use crate::instance::{WindowDisplay, WindowDisplays};
use crate::model::HostSessionProof;
use std::os::unix::fs::PermissionsExt;

pub const PROBE_ARGUMENT: &str = "--internal-first-frame-probe";
pub const PROBE_RECEIPT: &str = "first-frame-v1\n";
const PROBE_LIMIT: u64 = 512 * 1024 * 1024;

pub(super) const PRIVATE_PATHS: &[(&str, &str)] = &[
    ("HOME", "home"),
    ("XDG_RUNTIME_DIR", "runtime"),
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_CACHE_HOME", "cache"),
    ("XDG_CONFIG_DIRS", "system-config"),
    ("XDG_DATA_DIRS", "system-data"),
    ("CLAUDE_CONFIG_DIR", "claude"),
    ("CODEX_HOME", "codex"),
    ("TMPDIR", "tmp"),
    ("PATH", "launchers"),
];

#[derive(Serialize, Deserialize)]
struct SavedWindows {
    version: String,
    slots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_daemon: Option<HostSessionProof>,
    #[serde(default)]
    restore_failed: bool,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    displays: Option<WindowDisplays>,
}

pub(super) fn verify_candidate(
    state: &Path,
    job: &mut UpdateJob,
    has_windows: bool,
    cancellation: &CancellationToken,
    executable: impl FnOnce() -> Result<File, UpdateError>,
    #[cfg(target_os = "linux")] displays: Option<&WindowDisplays>,
) -> Result<bool, UpdateError> {
    // Even a compatible daemon may exit before the saved windows reopen,
    // leaving the new installation responsible for the first startup.
    if !has_windows {
        return Ok(false);
    }
    set_phase(
        state,
        job,
        UpdatePhase::ClosingWindows,
        "Checking that the new version can open a window",
    )?;
    match probe(
        state,
        executable,
        cancellation,
        Duration::from_secs(30),
        #[cfg(target_os = "linux")]
        displays,
    ) {
        Ok(()) => (),
        Err(UpdateError::Cancelled) => return Err(UpdateError::Cancelled),
        Err(error) => {
            return Err(invalid(format!(
                "cagents {} could not present its first window frame: {error}. The current version and its saved workspace are still available.",
                job.version
            )));
        }
    }
    Ok(true)
}

pub(super) fn remember_slots(
    state: &Path,
    job: &UpdateJob,
    slots: Vec<String>,
    retained_daemon: Option<HostSessionProof>,
    #[cfg(target_os = "linux")] mut displays: Option<WindowDisplays>,
) -> Result<(), UpdateError> {
    if slots.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let Some(displays) = &mut displays {
        displays.slots.retain(|slot, _| slots.contains(slot));
    }
    write_state_file(
        state,
        &artifact(&job.id),
        &SavedWindows {
            version: job.version.clone(),
            slots,
            retained_daemon,
            restore_failed: false,
            #[cfg(target_os = "linux")]
            displays,
        },
    )
}

fn probe(
    state: &Path,
    executable: impl FnOnce() -> Result<File, UpdateError>,
    cancellation: &CancellationToken,
    timeout: Duration,
    #[cfg(target_os = "linux")] displays: Option<&WindowDisplays>,
) -> Result<(), UpdateError> {
    // Keep Unix socket paths short, and put the executable in the installation's
    // filesystem so a noexec temporary mount does not disable updates. With no
    // companions or search PATH, the probe has no daemon or provider launcher.
    let temp_base = if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/var/tmp"
    };
    let mut directory = tempfile::Builder::new();
    directory.permissions(fs::Permissions::from_mode(0o700));
    let workspace = directory.prefix("cgp-").tempdir_in(temp_base)?;
    let root = workspace.path().canonicalize()?;
    let image = directory.prefix("window-probe-").tempdir_in(state)?;
    let ui = image.path().canonicalize()?.join("cagents-ui");
    {
        let source = executable()?;
        let before = source.metadata()?;
        let mut copy = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o700)
            .open(&ui)?;
        if io::copy(&mut (&source).take(PROBE_LIMIT + 1), &mut copy)? > PROBE_LIMIT {
            return Err(invalid(
                "The candidate UI exceeds the executable size limit",
            ));
        }
        if !same_companion_executable(&before, &source.metadata()?) {
            return Err(invalid(
                "The candidate UI changed while preparing the startup check",
            ));
        }
    }
    for (_, name) in PRIVATE_PATHS {
        fs::create_dir(root.join(name))?;
    }
    #[cfg(target_os = "linux")]
    if let Some(displays) = displays {
        let distinct: std::collections::BTreeSet<&WindowDisplay> =
            displays.slots.values().collect();
        let start = Instant::now();
        for display in distinct {
            probe_at(
                &ui,
                &root,
                cancellation,
                timeout.saturating_sub(start.elapsed()),
                Some(display),
            )?;
        }
        return Ok(());
    }
    probe_at(
        &ui,
        &root,
        cancellation,
        timeout,
        #[cfg(target_os = "linux")]
        None,
    )
}

fn probe_at(
    ui: &Path,
    root: &Path,
    cancellation: &CancellationToken,
    timeout: Duration,
    #[cfg(target_os = "linux")] display: Option<&WindowDisplay>,
) -> Result<(), UpdateError> {
    let mut command = Command::new(ui);
    command.env_clear().current_dir(root).arg(PROBE_ARGUMENT);
    for (key, name) in PRIVATE_PATHS {
        command.env(key, root.join(name));
    }
    // Preserve the desktop and renderer selection without sharing its runtime
    // directory, session bus, activation token or inherited descriptors.
    for key in [
        "DISPLAY",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "WGPU_BACKEND",
        "WGPU_ADAPTER_NAME",
        "WGPU_POWER_PREF",
        "XCURSOR_SIZE",
        "XCURSOR_THEME",
        "XDG_SESSION_TYPE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(target_os = "linux")]
    match display {
        Some(display) => display.for_probe(&mut command),
        None => configure_display(&mut command)?,
    }
    // SAFETY: Only closes descriptors in the forked child.
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    let mut output = bounded_command_with_stderr(
        &mut command,
        "native window startup check",
        crate::control::MAX_UI_LAUNCH_HANDSHAKE_BYTES as u64,
        timeout,
        cancellation,
        Stdio::inherit(),
    )?;
    let mut receipt = String::new();
    output.read_to_string(&mut receipt)?;
    if receipt != PROBE_RECEIPT {
        return Err(invalid(
            "the candidate exited without confirming native presentation",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn configure_display(command: &mut Command) -> io::Result<()> {
    if let Some(display) = std::env::var_os("WAYLAND_DISPLAY").filter(|name| !name.is_empty()) {
        // libwayland accepts absolute socket names as well as names relative
        // to XDG_RUNTIME_DIR. The child has its own runtime directory.
        let display = PathBuf::from(display);
        let socket = if display.is_absolute() {
            display
        } else {
            crate::instance::runtime_directory()?.join(display)
        };
        command.env("WAYLAND_DISPLAY", socket);
    }
    if let Some(authority) = std::env::var_os("XAUTHORITY")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".Xauthority")))
    {
        command.env("XAUTHORITY", std::path::absolute(authority)?);
    }
    Ok(())
}

fn artifact(id: &str) -> String {
    format!("{id}.saved-windows.json")
}

fn load(state: &Path, id: &str) -> Result<SavedWindows, UpdateError> {
    if uuid::Uuid::parse_str(id)
        .ok()
        .is_none_or(|parsed| parsed.to_string() != id)
    {
        return Err(invalid("Invalid update job identifier"));
    }
    let saved: SavedWindows =
        serde_json::from_slice(&read_private(&state.join(artifact(id)), JOB_STATE_LIMIT)?)?;
    let mut names = std::collections::BTreeSet::new();
    for slot in &saved.slots {
        crate::instance::validate_window_slot(slot)?;
        if !names.insert(slot) {
            return Err(invalid(
                "The update window record contains a duplicate slot",
            ));
        }
    }
    if saved.slots.is_empty() {
        return Err(invalid("The update has no saved window slots"));
    }
    #[cfg(target_os = "linux")]
    if saved.displays.as_ref().is_some_and(|displays| {
        displays.slots.len() != saved.slots.len()
            || saved
                .slots
                .iter()
                .any(|slot| !displays.slots.contains_key(slot))
    }) {
        return Err(invalid(
            "The saved desktop sessions belong to different window slots",
        ));
    }
    Ok(saved)
}

/// A worker that inherited a finished job, or reacquired the fence for
/// rollback, no longer has the original processes to query.
#[cfg(target_os = "linux")]
pub(super) fn restore_displays(
    guard: &mut crate::instance::UiUpdateGuard,
    state: &Path,
    job: &UpdateJob,
    slots: &[String],
) -> Result<(), UpdateError> {
    if !state.join(artifact(&job.id)).try_exists()? {
        return Ok(());
    }
    let saved = load(state, &job.id)?;
    if saved.version != job.version || slots.iter().any(|slot| !saved.slots.contains(slot)) {
        return Err(invalid(
            "The saved desktop sessions belong to a different update",
        ));
    }
    guard.set_window_displays(saved.displays)?;
    Ok(())
}

pub(super) fn reopen_failure(
    state: &Path,
    job: &UpdateJob,
    error: impl std::fmt::Display,
) -> UpdateError {
    let selected = state.parent().is_some_and(|prefix| {
        prefix
            .join("current")
            .canonicalize()
            .is_ok_and(|root| root == prefix.join("versions").join(&job.version))
    });
    if selected
        && let Ok(mut saved) = load(state, &job.id)
        && saved.version == job.version
    {
        saved.restore_failed = true;
        match write_state_file(state, &artifact(&job.id), &saved) {
            Ok(()) => {
                let start = if recovery::Census::load(&recovery::census_path(state, &job.id))
                    .is_ok_and(|census| census.verify_absence().is_ok())
                {
                    "cagents daemon start && "
                } else {
                    ""
                };
                return invalid(format!(
                    "Some saved windows did not reopen: {error}. Run `{start}cagents daemon reopen-update-windows --job {}` from a system terminal to retry those windows with the selected version.",
                    job.id
                ));
            }
            Err(record_error) => {
                eprintln!("Could not record the failed window restore: {record_error}")
            }
        }
    }
    unrecorded_reopen_failure(error)
}

pub(super) fn unrecorded_reopen_failure(error: impl std::fmt::Display) -> UpdateError {
    invalid(format!(
        "Some saved windows did not reopen: {error}. Run `cagents ui` to reopen the saved workspace."
    ))
}

pub fn reopen(id: &str) -> Result<Option<String>, UpdateError> {
    let layout = locate(&crate::process::current_executable()?)?;
    let _worker = exclude_update_jobs(&layout.prefix)?;
    let state = state_dir(&layout.prefix)?;
    let mut job = read_job(&state)?
        .filter(|job| job.id == id && job.phase == UpdatePhase::Failed)
        .ok_or_else(|| invalid("That update is not the current failed update"))?;
    let saved = load(&state, id)?;
    if !saved.restore_failed {
        return Err(invalid(
            "This update has no recorded window restore failure",
        ));
    }
    let census = recovery::Census::load(&recovery::census_path(&state, id))?;
    let mut guard = crate::instance::UiUpdateGuard::acquire()?;
    let selected = served_version_root(&layout)?;
    if saved.version != job.version
        || selected.file_name().and_then(|name| name.to_str()) != Some(saved.version.as_str())
    {
        return Err(invalid("The update's version is no longer selected"));
    }
    if census.verify_absence().is_ok() {
        return Err(invalid(
            "Start the selected terminal service with `cagents daemon start`, then retry the window command",
        ));
    }
    let daemon = selected.join("bin/cagentsd");
    let timeout = crate::install_guard::daemon_start_timeout()?;
    let retained = saved.retained_daemon.as_ref();
    if census.transaction != id
        || retained.is_some_and(|proof| census.source.as_ref() != Some(proof))
    {
        return Err(invalid(
            "The saved windows and daemon inventory belong to different updates",
        ));
    }
    let confirm_owner = || installed::confirm_window_retry_daemon_ready(&daemon, retained, timeout);
    let serving = confirm_owner()?;
    guard.set_recovery_restore_only();
    #[cfg(target_os = "linux")]
    guard.set_window_displays(saved.displays)?;
    let ui = selected.join("bin/cagents-ui");
    let launched = guard.relaunch_missing_window_outcomes(&saved.slots, &ui);
    let (_guard, verified) = crate::instance::UiUpdateGuard::verify_reopened_window_outcomes(
        &saved.slots,
        &ui,
        Some(id),
    );
    let notes = crate::instance::verified_window_restore_notes(&saved.slots, launched, verified)?;
    if confirm_owner()? != serving {
        return Err(invalid(
            "The terminal service changed during window verification",
        ));
    }
    let receipt = census.verify_with_target_retiring(&selected, &state, id)?;
    let recovery::Outcome::Usable {
        serving: verified, ..
    } = &receipt.outcome
    else {
        return Err(receipt.failure());
    };
    let outcome = recovery::outcome_path(&state, id);
    let confirmed = confirm_owner().and_then(|current| {
        if *verified == serving && current == serving {
            Ok(())
        } else {
            Err(invalid(
                "The terminal service changed during window verification",
            ))
        }
    });
    if let Err(error) = confirmed {
        census.unobserved(&error)?.save(&outcome)?;
        return Err(error);
    }
    receipt.save(&outcome)?;
    job.phase = UpdatePhase::Complete;
    job.message = match &notes {
        Some(notes) => format!("Update installed; saved windows reopened after retry\n\n{notes}"),
        None => "Update installed; saved windows reopened after retry".into(),
    };
    write_job(&state, &job)?;
    retention::remember_success(&state, id, &job.phase);
    Ok(notes)
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::test_fixture::isolated_case::isolated_fixture_case;

    fn candidate(script: &str) -> File {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(file, "#!/bin/sh\n{script}").unwrap();
        file.rewind().unwrap();
        file
    }

    fn job() -> UpdateJob {
        UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "0.2.5".into(),
            log_path: PathBuf::new(),
            phase: UpdatePhase::AwaitingConfirmation,
            message: String::new(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        }
    }

    #[test]
    fn first_frame_proof_requires_a_successful_exit_and_the_exact_receipt() {
        // probe writes its own executable before running it. An unrelated
        // libtest fork can retain the writable descriptor until that child
        // execs and cause ETXTBSY when probe launches the copy.
        if isolated_fixture_case(concat!(
            module_path!(),
            "::first_frame_proof_requires_a_successful_exit_and_the_exact_receipt"
        )) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        let timeout = Duration::from_secs(3);
        let cancellation = CancellationToken::new();
        for (script, success) in [
            ("exit 1", false),
            ("exit 0", false),
            ("printf 'ready\\n'", false),
            ("printf 'first-frame-v1\\n'; exit 1", false),
            ("printf 'first-frame-v1\\n'", true),
        ] {
            let result = probe(
                state.path(),
                || Ok(candidate(script)),
                &cancellation,
                timeout,
                #[cfg(target_os = "linux")]
                None,
            );
            assert_eq!(result.is_ok(), success, "{script}: {result:?}");
        }
    }

    #[test]
    fn the_probe_has_private_data_and_no_launcher_or_provider_on_its_path() {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::the_probe_has_private_data_and_no_launcher_or_provider_on_its_path"
        )) {
            return;
        }
        let script = r#"
set -eu
test "$1" = --internal-first-frame-probe
test "${0##*/}" = cagents-ui
for dir in "$PWD" "${0%/*}"; do
    case "$(/bin/ls -ld "$dir")" in drwx------*) ;; *) exit 1 ;; esac
done
for dir in "$HOME" "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" "$PATH"; do
    test -d "$dir"
    test "${dir%/*}" = "$PWD"
done
test ! -e "${0%/*}/cagentsd"
! command -v claude
! command -v codex
printf 'first-frame-v1\n'
"#;
        let state = tempfile::tempdir().unwrap();
        probe(
            state.path(),
            || Ok(candidate(script)),
            &CancellationToken::new(),
            Duration::from_secs(3),
            #[cfg(target_os = "linux")]
            None,
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_candidate_probes_the_captured_desktops_and_keeps_its_private_runtime() {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::the_candidate_probes_the_captured_desktops_and_keeps_its_private_runtime"
        )) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let captured = |data: &[u8]| {
            fs::write(directory.path().join("environ"), data).unwrap();
            WindowDisplay::read(directory.path()).unwrap()
        };
        let displays = WindowDisplays {
            boot: crate::model::current_boot_id().unwrap(),
            slots: [
                (
                    "x11".into(),
                    captured(b"DISPLAY=:99\0XDG_SESSION_TYPE=x11\0XAUTHORITY=/fixture/xauthority\0"),
                ),
                (
                    "wayland".into(),
                    captured(b"XDG_RUNTIME_DIR=/fixture/runtime\0WAYLAND_DISPLAY=fixture-window\0DBUS_SESSION_BUS_ADDRESS=unix:path=/fixture/bus\0"),
                ),
            ]
            .into_iter()
            .collect(),
        };
        let proof = r#"
set -eu
test "${XDG_RUNTIME_DIR%/*}" = "$PWD"
test -z "${DBUS_SESSION_BUS_ADDRESS+x}"
case "${DISPLAY-}:${WAYLAND_DISPLAY-}" in
    :99:) test "$XAUTHORITY" = /fixture/xauthority && test "$XDG_SESSION_TYPE" = x11 ;;
    :/fixture/runtime/fixture-window) test -z "${XAUTHORITY+x}" ;;
    *) exit 1 ;;
esac
printf 'first-frame-v1\n'
"#;
        let run = |script: &str| {
            probe(
                state.path(),
                || Ok(candidate(script)),
                &CancellationToken::new(),
                Duration::from_secs(5),
                Some(&displays),
            )
        };
        run(proof).unwrap();
        assert!(run("test \"${DISPLAY-}\" = :99 || exit 1\nprintf 'first-frame-v1\\n'").is_err());

        let job = job();
        let slots = vec!["x11".into()];
        remember_slots(state.path(), &job, slots.clone(), None, Some(displays)).unwrap();
        let saved = load(state.path(), &job.id).unwrap();
        assert_eq!(saved.slots, slots);
        let mapped = saved.displays.unwrap();
        assert_eq!(mapped.slots.len(), 1);
        let mut restored = Command::new("fixture-ui");
        mapped.slots["x11"].for_probe(&mut restored);
        assert!(
            restored.get_envs().any(|(key, value)| {
                key == "DISPLAY" && value.is_some_and(|value| value == ":99")
            })
        );
    }

    #[test]
    fn timeout_is_a_failed_startup_check_even_if_the_child_printed_a_receipt() {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::timeout_is_a_failed_startup_check_even_if_the_child_printed_a_receipt"
        )) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        let result = probe(
            state.path(),
            || Ok(candidate("printf 'first-frame-v1\\n'; exec /bin/sleep 5")),
            &CancellationToken::new(),
            Duration::from_millis(100),
            #[cfg(target_os = "linux")]
            None,
        );
        assert!(
            matches!(
                result,
                Err(UpdateError::Timeout("native window startup check"))
            ),
            "{result:?}"
        );
    }

    #[test]
    fn headless_updates_skip_the_check_and_failures_keep_windows_uncommitted() {
        if isolated_fixture_case(concat!(
            module_path!(),
            "::headless_updates_skip_the_check_and_failures_keep_windows_uncommitted"
        )) {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        let mut job = job();
        let cancellation = CancellationToken::new();
        let slots = vec!["main".into(), "second".into()];
        assert!(
            !verify_candidate(
                state.path(),
                &mut job,
                false,
                &cancellation,
                || panic!("a headless update must not launch the candidate UI"),
                #[cfg(target_os = "linux")]
                None,
            )
            .unwrap()
        );
        assert_eq!(job.phase, UpdatePhase::AwaitingConfirmation);
        let failure = verify_candidate(
            state.path(),
            &mut job,
            true,
            &cancellation,
            || Ok(candidate("exit 1")),
            #[cfg(target_os = "linux")]
            None,
        )
        .unwrap_err();
        assert!(
            failure
                .to_string()
                .contains("could not present its first window frame")
        );
        assert!(!state.path().join(artifact(&job.id)).exists());

        verify_candidate(
            state.path(),
            &mut job,
            true,
            &cancellation,
            || Ok(candidate("printf 'first-frame-v1\\n'")),
            #[cfg(target_os = "linux")]
            None,
        )
        .unwrap();
        remember_slots(
            state.path(),
            &job,
            slots.clone(),
            None,
            #[cfg(target_os = "linux")]
            None,
        )
        .unwrap();
        let saved = load(state.path(), &job.id).unwrap();
        assert_eq!(saved.version, job.version);
        assert!(!saved.restore_failed);
        assert_eq!(saved.slots, slots);
    }

    #[test]
    fn workspace_failure_names_the_job_only_for_the_selected_version() {
        let directory = tempfile::tempdir().unwrap();
        let prefix = directory.path().canonicalize().unwrap();
        let state = prefix.join(".update");
        fs::create_dir(&state).unwrap();
        let job = job();
        remember_slots(
            &state,
            &job,
            vec!["main".into()],
            None,
            #[cfg(target_os = "linux")]
            None,
        )
        .unwrap();
        let error = || reopen_failure(&state, &job, "workspace initialization failed").to_string();
        let target = Path::new("versions").join(&job.version);
        fs::create_dir_all(prefix.join(&target)).unwrap();
        assert!(!error().contains("reopen-update-windows"));
        std::os::unix::fs::symlink(&target, prefix.join("current")).unwrap();
        assert!(error().contains(&format!("daemon reopen-update-windows --job {}", job.id)));
        assert!(load(&state, &job.id).unwrap().restore_failed);

        let mut job = job;
        assert!(
            finish_reopening_windows(
                &state,
                &mut job,
                Ok(()),
                Err(invalid("daemon inspection was busy")),
                Err(invalid("workspace initialization failed")),
            )
            .is_err()
        );
        assert_eq!(job.phase, UpdatePhase::Failed);
        assert!(job.message.contains("workspace initialization failed"));
        assert!(job.message.contains("daemon inspection was busy"));
        assert!(job.message.contains("daemon reopen-update-windows"));
    }
}
