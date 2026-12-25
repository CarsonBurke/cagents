//! Prove native presentation before changing daemon ownership, and retain the
//! window slots separately from daemon recovery.
use super::*;
#[cfg(target_os = "linux")]
use crate::instance::{UiUpdateGuard, WindowDisplay, WindowDisplays, WindowRestorePolicy};
use crate::model::HostSessionProof;
use std::os::unix::fs::PermissionsExt;

pub const PROBE_ARGUMENT: &str = "--internal-first-frame-probe";
pub const PROBE_RECEIPT: &str = "first-frame-v1\n";
const PROBE_LIMIT: u64 = 512 * 1024 * 1024;
#[cfg(target_os = "linux")]
pub(super) fn recovery_window_fence_timeout() -> Duration {
    crate::install_guard::daemon_start_timeout().unwrap_or(Duration::from_secs(60))
}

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
                "cagents {} could not present its first window frame: {error}. The current version and your saved windows are still there.",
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

pub(super) fn forget_slots(state: &Path, job: &UpdateJob) {
    let _ = fs::remove_file(state.join(artifact(&job.id)));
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

#[allow(dead_code)]
pub(super) fn has_restore_failure(state: &Path, id: &str) -> bool {
    let path = state.join(artifact(id));
    match path.try_exists() {
        Ok(false) => false,
        Ok(true) => load(state, id).map_or(true, |saved| saved.restore_failed),
        Err(_) => true,
    }
}

/// The windows this installation's last update closed and may still open
/// again, now or when somebody retries it.
pub(crate) fn slots_to_reopen() -> Result<Vec<String>, UpdateError> {
    match locate(&crate::process::current_executable()?) {
        Ok(layout) => slots_to_reopen_in(&state_dir(&layout.prefix)?),
        // Such a build has no updates.
        Err(UpdateError::UnsupportedInstallation) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

pub(super) fn slots_to_reopen_in(state: &Path) -> Result<Vec<String>, UpdateError> {
    let Some(job) = read_job(state)?.filter(|job| job.phase != UpdatePhase::Complete) else {
        return Ok(Vec::new());
    };
    if !state.join(artifact(&job.id)).try_exists()? {
        return Ok(Vec::new());
    }
    Ok(load(state, &job.id)?.slots)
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
                let (when, start) =
                    if recovery::Census::load(&recovery::census_path(state, &job.id))
                        .is_ok_and(|census| census.verify_absence().is_ok())
                    {
                        (
                            "Once the installation is unlocked",
                            "cagents daemon start && ",
                        )
                    } else {
                        (
                            "Once the installation is unlocked and the background service is ready",
                            "",
                        )
                    };
                return invalid(format!(
                    "Some saved windows did not reopen: {error}. {when}, run `{start}cagents daemon reopen-update-windows --job {}` from a system terminal to retry those windows with the selected version.",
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
        "Some saved windows did not reopen: {error}. Once the installation is unlocked, run `cagents ui` to reopen them."
    ))
}

/// A launcher can time out before its child records its lease owner. The
/// selected candidate and a requested start are enough to wait for its fence.
#[cfg(target_os = "linux")]
pub(super) fn successor_may_hold_launch_fence(
    prefix: &Path,
    target: &Path,
    start_dispatched: bool,
    owner: Option<&Path>,
) -> bool {
    match owner {
        Some(executable) => executable == target.join("bin/cagentsd"),
        None => start_dispatched && installed::selected_candidate(prefix, target).is_ok(),
    }
}

/// A live target is not necessarily ready to admit windows. Leave its exact
/// inherited lock alone and check what is serving once the launch fence can
/// be taken independently. This also works across target wire versions.
#[cfg(target_os = "linux")]
pub(super) fn reopen_failed_successor(
    state: &Path,
    job: &mut UpdateJob,
    target: &Path,
    census: Option<&recovery::Census>,
    mut guard: UiUpdateGuard,
    error: UpdateError,
    pid: Option<u32>,
) -> Result<Completion, UpdateError> {
    if !guard.has_closed_windows() {
        guard.leave_launch_fence_with_successor();
        return Err(error);
    }
    let ui = target.join("bin/cagents-ui");
    let mut trusted_ui = None;
    let reopened = (|| {
        let (mut guard, slots) = guard.wait_after_successor(recovery_window_fence_timeout())?;
        if slots.is_empty() {
            return Ok(None);
        }
        let prefix = state.parent().ok_or_else(unsupported_install)?;
        installed::selected_candidate(prefix, target)?;
        let build = installed::core_stamp(target)?;
        let census = census.ok_or_else(|| invalid("No original window recovery census exists"))?;
        let verified = census.verify_with_target_transient(target)?;
        let (proof, policy) = restore_policy(&verified)?;
        if matches!(&error, UpdateError::RecoveryUnrecorded { serving, .. } if proof != serving.as_ref())
        {
            return Err(invalid("The successor changed after recovery was verified"));
        }
        let socket = crate::terminal_ipc::daemon_socket_path()?;
        let daemon = target.join("bin/cagentsd");
        source::Peer::confirm_serving(&socket, &daemon, proof)?;
        if let Some(expected) = pid
            && crate::daemon::lease_owner(&socket.with_file_name("cagentsd.lock"), proof)
                .map_err(|error| invalid(error.to_string()))?
                != expected
        {
            return Err(invalid("The update's expected successor changed"));
        }
        installed::selected_candidate(prefix, target)?;
        if installed::core_stamp(target)? != build {
            return Err(invalid("The successor's installed executables changed"));
        }
        guard.set_restore_policy(policy);
        trusted_ui = Some((prefix, build));
        reopen_verified_windows(guard, &slots, &ui).map(|(_guard, notes)| notes)
    })();
    // Keep the original recovery failure in the status. Finishing the job
    // never reports completion just because windows successfully reappeared.
    let message = error.record_message();
    if job.phase != UpdatePhase::Failed {
        job.message.clear();
    }
    if !job.message.contains(&message) {
        if !job.message.is_empty() {
            job.message.push(' ');
        }
        job.message.push_str(&message);
    }
    job.phase = UpdatePhase::Failed;
    match reopened {
        Ok(Some(notes)) => {
            job.message.push_str("\n\n");
            job.message.push_str(&notes);
        }
        Ok(None) => (),
        Err(reopen) => {
            let reopen = reopen_failure(state, job, reopen);
            job.message.push(' ');
            job.message.push_str(&reopen.to_string());
            if let Some((prefix, build)) = trusted_ui
                && installed::selected_candidate(prefix, target).is_ok()
                && installed::core_stamp(target).is_ok_and(|current| current == build)
            {
                show_reopen_failure(state, job, &ui, &reopen);
            } else {
                eprintln!("{reopen}");
            }
        }
    }
    Err(error)
}

#[cfg(target_os = "linux")]
fn restore_policy(
    verified: &recovery::Receipt,
) -> Result<(&HostSessionProof, crate::instance::WindowRestorePolicy), UpdateError> {
    use crate::terminal_ipc::StartupState;
    match &verified.outcome {
        recovery::Outcome::Usable { serving, .. } => Ok((serving, WindowRestorePolicy::Ordinary)),
        recovery::Outcome::Unverified {
            serving: Some(serving),
            readiness: Some(StartupState::Ready | StartupState::Retained { .. }),
            ..
        } => Ok((serving, WindowRestorePolicy::ExistingOnly)),
        _ => Err(verified.failure()),
    }
}

#[cfg(target_os = "linux")]
pub(super) fn reopen_verified_windows(
    guard: UiUpdateGuard,
    slots: &[String],
    ui: &Path,
) -> Result<(UiUpdateGuard, Option<String>), UpdateError> {
    let policy = guard.restore_policy();
    let launched = guard.relaunch_missing_window_outcomes(slots, ui);
    let (guard, verified) = UiUpdateGuard::verify_reopened_window_outcomes(slots, ui, None, policy);
    let notes = crate::instance::verified_window_restore_notes(slots, launched, verified)?;
    Ok((
        guard.ok_or_else(|| invalid("The window launch fence was lost"))?,
        notes,
    ))
}

#[cfg(target_os = "linux")]
pub(super) fn show_reopen_failure(state: &Path, job: &UpdateJob, ui: &Path, error: &UpdateError) {
    eprintln!("{error}");
    let message = error.to_string().replace('\0', "");
    let mut command = Command::new(ui);
    if let Ok(saved) = load(state, &job.id)
        && saved.version == job.version
        && let Some(displays) = saved.displays
        && crate::model::current_boot_id().is_ok_and(|boot| displays.boot == boot)
        && let Some(display) = displays.slots.values().next()
    {
        display.for_relaunch(&mut command);
    }
    command
        .arg(crate::instance::STARTUP_ERROR_MODE)
        .arg(message.chars().take(4096).collect::<String>())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    crate::install_guard::sanitize_child_environment(&mut command);
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    if let Err(error) = command.spawn() {
        eprintln!("Could not show the window reopening error: {error}");
    }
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
    let mut guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
    let selected = served_version_root(&layout)?;
    if saved.version != job.version
        || selected.file_name().and_then(|name| name.to_str()) != Some(saved.version.as_str())
    {
        return Err(invalid("The update's version is no longer selected"));
    }
    if census.verify_absence().is_ok() {
        return Err(invalid(
            "Start the selected background service with `cagents daemon start`, then retry the window command",
        ));
    }
    let daemon = selected.join("bin/cagentsd");
    let timeout = crate::install_guard::daemon_start_timeout()?;
    let retained = saved.retained_daemon.as_ref();
    if census.transaction != id
        || retained.is_some_and(|proof| census.source.as_ref() != Some(proof))
    {
        return Err(invalid(
            "The saved windows and background service inventory belong to different updates",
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
        crate::instance::WindowRestorePolicy::ExistingOnly,
    );
    let notes = crate::instance::verified_window_restore_notes(&saved.slots, launched, verified)?;
    if confirm_owner()? != serving {
        return Err(invalid(
            "The background service changed during window verification",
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
                "The background service changed during window verification",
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

#[cfg(all(test, target_os = "linux"))]
mod recovery_tests {
    use super::*;

    #[test]
    fn a_dispatched_selected_successor_can_hold_the_fence_before_publishing_its_lease() {
        let directory = tempfile::tempdir().unwrap();
        let prefix = directory.path();
        let target = prefix.join("versions/new");
        let previous = prefix.join("versions/old");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&previous).unwrap();
        std::os::unix::fs::symlink(&target, prefix.join("current")).unwrap();

        assert!(successor_may_hold_launch_fence(prefix, &target, true, None));
        assert!(!successor_may_hold_launch_fence(
            prefix, &target, false, None
        ));
        assert!(!successor_may_hold_launch_fence(
            prefix,
            &target,
            true,
            Some(&previous.join("bin/cagentsd"))
        ));
        fs::remove_file(prefix.join("current")).unwrap();
        std::os::unix::fs::symlink(&previous, prefix.join("current")).unwrap();
        assert!(!successor_may_hold_launch_fence(
            prefix, &target, true, None
        ));
        assert!(successor_may_hold_launch_fence(
            prefix,
            &target,
            false,
            Some(&target.join("bin/cagentsd"))
        ));
    }

    #[test]
    fn only_verified_inventory_allows_ordinary_window_restoration() {
        use crate::{instance::WindowRestorePolicy, terminal_ipc::StartupState};
        let serving = HostSessionProof {
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_session_id: crate::model::HostSessionId::new("fixture-service"),
            host_incarnation: crate::model::HostIncarnation::new("fixture-incarnation"),
        };
        let outcome = |readiness| recovery::Outcome::Unverified {
            serving: Some(serving.clone()),
            readiness: Some(readiness),
            surviving_terminals: 0,
            expected_terminals: 0,
            missing: Vec::new(),
            unexpected: Vec::new(),
            changed: Vec::new(),
            detail: "the workspace writer is unavailable".into(),
        };
        let mut receipt: recovery::Receipt = serde_json::from_value(serde_json::json!({
            "version": 1,
            "transaction": uuid::Uuid::new_v4().to_string(),
            "census_digest": "",
            "outcome": outcome(StartupState::Ready),
        }))
        .unwrap();
        assert_eq!(
            restore_policy(&receipt).unwrap(),
            (&serving, WindowRestorePolicy::ExistingOnly)
        );
        receipt.outcome = recovery::Outcome::Usable {
            serving: serving.clone(),
            terminals: 0,
            chats: 0,
            paused_terminals: Vec::new(),
            paused_chats: Vec::new(),
        };
        assert_eq!(
            restore_policy(&receipt).unwrap(),
            (&serving, WindowRestorePolicy::Ordinary)
        );
        receipt.outcome = outcome(StartupState::Retained {
            detail: "original custody unresolved".into(),
        });
        assert_eq!(
            restore_policy(&receipt).unwrap(),
            (&serving, WindowRestorePolicy::ExistingOnly)
        );
        receipt.outcome = outcome(StartupState::Restoring { awaiting: 1 });
        assert!(restore_policy(&receipt).is_err());
    }
}
