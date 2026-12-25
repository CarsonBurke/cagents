//! Goes on with a version that a package manager put where the one before was.
//!
//! The service and the windows of that one still run, from programs that are
//! gone. Nothing of them can start again, so there is no way back from here.

use super::*;
use crate::companion::Product;

/// How long another program may take to do the same.
const OTHER_WAIT: Duration = Duration::from_secs(60);

/// Replaces the service that a package manager left behind when it put this
/// version over an earlier one, and has the windows of that version open again
/// with this one. False if there is no such service.
pub fn finish_package_upgrade() -> Result<bool, UpdateError> {
    // An agent's program can end with the service, and a window closes itself
    // here. The next program a person starts does it.
    if crate::instance::IS_DEVELOPMENT
        || crate::agent_execution::Authority::from_environment()
            .token()
            .is_some()
        || crate::instance::window_is_initialized()
        || runs_from_installation()
    {
        return Ok(false);
    }
    let program = crate::process::current_executable()?;
    // Replaced itself meanwhile.
    if !program.is_file() {
        return Ok(false);
    }
    let daemon = Product::Daemon.beside(&program)?;
    let service = Service::new(Kept::of("package")?)?;
    // This looks at every start of a window, so it mustn't wait.
    let running = crate::daemon::running_process_at(&service.paths);
    if !running.is_ok_and(|running| running.is_some_and(|it| replaced_by(&it, &daemon))) {
        return Ok(false);
    }
    let guard = UiUpdateGuard::acquire_waiting(OTHER_WAIT)?;
    let Some(running) = service
        .running()?
        .filter(|running| replaced_by(running, &daemon))
    else {
        return Ok(true);
    };
    let new = installed_version(crate::version())?;
    let old = match version_of(&running) {
        Some(old) if replaces(&new, &old, &old) => old,
        _ => return Ok(false),
    };
    create_directory(&service.kept.directory)?;
    let result = replace_left_behind(&service, &running, &daemon, guard, |reason| {
        invalid(format!(
            "cagents {new} is installed, but a window of {old} can't close yet. {reason}"
        ))
    });
    if let Err(error) = service.kept.remove() {
        tracing::warn!(%error, "could not remove what a package upgrade kept");
    }
    result.map(|()| true)
}

fn replace_left_behind(
    service: &Service,
    running: &PinnedProcess,
    daemon: &Path,
    mut guard: UiUpdateGuard,
    window_refused: impl FnOnce(&str) -> UpdateError,
) -> Result<(), UpdateError> {
    let ui = Product::Ui.beside(daemon)?;
    // Until the end, dropping the guard opens the windows again.
    guard.set_fallback_executable(ui.clone());
    let program = fs::metadata(daemon)?;
    let mut parked = Parked::launch(daemon, (program.dev(), program.ino()), &guard, None)?;
    guard.capture_window_displays()?;
    let windows = guard
        .prepare_windows_waiting(WINDOW_WAIT, |_| Ok::<_, UpdateError>(()))
        .map_err(|error| error.window_refusal().map(window_refused).unwrap_or(error))?;
    guard.close_remaining_prepared_windows(CLOSE_WAIT)?;
    parked.check_running()?;
    service.end(running)?;
    let started = service
        .lease()
        .and_then(|lease| service.activate(&mut parked, &lease));
    if let Err(error) = started {
        // Whoever asked for the service starts it, and says why if it can't.
        tracing::warn!(%error, "the new version's service didn't take over");
    }
    match guard.relaunch_missing_windows_with_notes(&windows, &ui) {
        Ok(None) => {}
        Ok(Some(note)) => tracing::warn!(note, "a package upgrade reopened the windows"),
        Err(error) => tracing::warn!(%error, "not every window opened again"),
    }
    Ok(())
}

/// Whether `daemon` was put where the running service's program was.
fn replaced_by(running: &PinnedProcess, daemon: &Path) -> bool {
    let mut gone = daemon.as_os_str().to_owned();
    gone.push(" (deleted)");
    daemon.is_file()
        && running
            .executable()
            .is_ok_and(|program| program.as_os_str() == gone)
}

/// What `running` says it is. Its program can still be started, although no
/// file has its name.
fn version_of(running: &PinnedProcess) -> Option<Version> {
    let program = Path::new("/proc")
        .join(running.pid().to_string())
        .join("exe");
    let mut command = Command::new(program);
    command.arg("--version").stdin(Stdio::null());
    crate::install_guard::sanitize_child_environment(&mut command);
    version_in(&String::from_utf8(command.output().ok()?.stdout).ok()?)
}

fn version_in(said: &str) -> Option<Version> {
    installed_version(said.split_whitespace().last()?).ok()
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    #[test]
    fn a_program_says_its_version_last() {
        let older = Version::new(0, 2, 19);
        assert_eq!(version_in("cagentsd 0.2.19\n"), Some(older.clone()));
        assert_eq!(version_in("cagentsd 0.2.19+g0123abc\n"), Some(older));
        assert_eq!(version_in("cagentsd\n"), None);
        assert_eq!(version_in(""), None);
    }

    #[test]
    fn a_service_is_left_behind_once_its_program_was_replaced_where_it_was() {
        let programs = tempfile::tempdir().unwrap();
        let programs = programs.path().canonicalize().unwrap();
        let daemon = programs.join("cagentsd");
        fs::copy("/usr/bin/sleep", &daemon).unwrap();
        // One program can be many, and goes by the name it was started with.
        let mut child = Command::new(&daemon)
            .arg0("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let running = PinnedProcess::open(child.id()).unwrap();
        let elsewhere = programs.join("other");
        fs::create_dir(&elsewhere).unwrap();
        fs::copy("/usr/bin/true", elsewhere.join("cagentsd")).unwrap();

        assert!(!replaced_by(&running, &daemon));
        assert!(!replaced_by(&running, &elsewhere.join("cagentsd")));

        let next = programs.join("cagentsd.dpkg-new");
        fs::copy("/usr/bin/true", &next).unwrap();
        fs::rename(&next, &daemon).unwrap();
        assert!(replaced_by(&running, &daemon));
        assert!(!replaced_by(&running, &elsewhere.join("cagentsd")));

        // Removed, there is nothing to go on with.
        fs::remove_file(&daemon).unwrap();
        assert!(!replaced_by(&running, &daemon));

        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!replaced_by(&running, &daemon));
    }
}
