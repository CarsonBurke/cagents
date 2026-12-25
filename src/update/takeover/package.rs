//! Goes on with a version that a package manager put where the one before was.
//!
//! The service and the windows of that one still run, from programs that are
//! gone. Nothing of them can start again, so there is no way back from here.
//!
//! The first program of the new version that a person starts finds them, and
//! has a process of its own replace them: that program may end at any moment,
//! as a command does with its terminal. Should that process end too, the next
//! program goes on from what is written down.

use super::*;
use crate::{companion::Product, instance::WindowDisplays};
use std::collections::BTreeSet;

/// How long this may take, and so how long another program waits for it.
pub const PACKAGE_UPGRADE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// A version that a package manager installed.
struct Package {
    daemon: PathBuf,
    service: Service,
}

/// What the switch to it still has to deal with.
enum Unfinished {
    /// The service of the version before runs.
    LeftBehind(PinnedProcess),
    /// The process that made the switch ended in the middle of it.
    Begun,
}

/// Whether [`finish_package_upgrade`] has something to do. Every start of a
/// window looks at this, so it doesn't wait.
pub fn package_upgrade_waits() -> bool {
    let unfinished = || -> Result<Option<Unfinished>, UpdateError> {
        let Some(package) = Package::of_running()? else {
            return Ok(None);
        };
        let running = crate::daemon::running_process_at(&package.service.paths)
            .map_err(|error| invalid(error.to_string()))?;
        Ok(package.unfinished(running))
    };
    match unfinished() {
        // An open window is one of those that would have to close.
        Ok(Some(Unfinished::LeftBehind(_))) => !crate::instance::window_is_initialized(),
        Ok(Some(Unfinished::Begun)) => true,
        Ok(None) | Err(_) => false,
    }
}

/// Replaces the service that a package manager left behind when it put this
/// version over an earlier one, and has the windows of that version open again
/// with this one. False if there is nothing to do.
pub fn finish_package_upgrade() -> Result<bool, UpdateError> {
    if !package_upgrade_waits() {
        return Ok(false);
    }
    let program = crate::process::current_executable()?;
    let mut command = crate::descriptor_limit::companion(Product::Cli.beside(&program)?);
    command
        .args(["--json", "finish-package-upgrade"])
        .stdin(Stdio::null());
    crate::install_guard::sanitize_child_environment(&mut command);
    // SAFETY: setsid is async-signal-safe, and the other hook marks unrelated
    // descriptors close-on-exec.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    // Files, because that process goes on if this one ends, and in memory,
    // because the disk may be full.
    let runtime = RuntimePaths::discover().map_err(|error| invalid(error.to_string()))?;
    let output = installed::StartupOutput::create(&runtime.directory)?;
    output.attach(&mut command)?;
    let status = command.spawn()?.wait()?;
    let mut log = Vec::new();
    let reason = output.record(&mut log);
    tracing::info!(%status, log = %String::from_utf8_lossy(&log), "went on from the version before");
    if status.success() {
        return Ok(true);
    }
    Err(invalid(reason.unwrap_or_else(|| {
        format!(
            "cagents {} is installed, but couldn't take over from the version before ({status})",
            crate::version()
        )
    })))
}

/// What the process that [`finish_package_upgrade`] starts does.
pub fn run_package_upgrade() -> Result<bool, UpdateError> {
    let Some(package) = Package::of_running()? else {
        return Ok(false);
    };
    let mut guard = UiUpdateGuard::acquire_waiting(PACKAGE_UPGRADE_LIMIT)?;
    let kept = &package.service.kept;
    let begun = kept.began();
    let Some(unfinished) = package.unfinished(package.service.running()?) else {
        return Ok(false);
    };
    let ui = Product::Ui.beside(&package.daemon)?;
    guard.set_fallback_executable(ui.clone());
    if let Err(error) = package.switch(&unfinished, &mut guard) {
        let serving = package.service.running().ok().flatten();
        if serving.is_some_and(|it| replaced_by(&it, &package.daemon)) {
            // It was never stopped, and its windows open again with the guard's
            // end.
            if !begun {
                kept.remove()?;
            }
        } else {
            // The next start tries again and opens them.
            guard.defer_reopening_to_recovery();
        }
        return Err(error);
    }
    let closed = kept.windows();
    // They look for it as they start.
    if let Err(error) = kept.remove() {
        eprintln!("Could not remove what a package upgrade kept: {error}");
    }
    let slots: Vec<_> = closed.slots.into_iter().collect();
    guard.set_window_displays(closed.displays)?;
    match guard.relaunch_missing_windows_with_notes(&slots, &ui) {
        Ok(None) => {}
        Ok(Some(note)) => eprintln!("{note}"),
        Err(error) => eprintln!("Not every window opened again: {error}"),
    }
    Ok(true)
}

impl Package {
    /// `None` for a program that no package manager can have installed, and
    /// one that an agent runs: it may end with the service.
    fn of_running() -> Result<Option<Self>, UpdateError> {
        if crate::instance::IS_DEVELOPMENT
            || crate::agent_execution::Authority::from_environment()
                .token()
                .is_some()
            || runs_from_installation()
        {
            return Ok(None);
        }
        let program = crate::process::current_executable()?;
        // Replaced itself meanwhile.
        if !program.is_file() {
            return Ok(None);
        }
        Ok(Some(Self {
            daemon: Product::Daemon.beside(&program)?,
            service: Service::new(Kept::of("package")?)?,
        }))
    }

    fn unfinished(&self, running: Option<PinnedProcess>) -> Option<Unfinished> {
        running
            .filter(|running| replaced_by(running, &self.daemon) && is_earlier(running))
            .map(Unfinished::LeftBehind)
            .or_else(|| self.service.kept.began().then_some(Unfinished::Begun))
    }

    /// Has this version's service serve.
    fn switch(
        &self,
        unfinished: &Unfinished,
        guard: &mut UiUpdateGuard,
    ) -> Result<(), UpdateError> {
        let service = &self.service;
        if matches!(unfinished, Unfinished::Begun) && service.running()?.is_some() {
            return Ok(());
        }
        let program = fs::metadata(&self.daemon)?;
        let mut parked = Parked::launch(&self.daemon, (program.dev(), program.ino()), guard, None)?;
        if let Unfinished::LeftBehind(running) = unfinished {
            create_directory(&service.kept.directory)?;
            // Its stores have changed since an earlier try.
            service.kept.forget_stores()?;
            service.kept.reserve().map_err(in_plain_words)?;
            self.close_windows(guard)?;
            parked.check_running()?;
            service.end(running, false)?;
        }
        let lease = service.lease()?;
        service.kept.copy_stores().map_err(in_plain_words)?;
        service.activate(&mut parked, &lease).map_err(|error| {
            invalid(format!(
                "cagents {} is installed, but didn't start. {error} Open cagents to try again. What was saved before is also in {}.",
                crate::version(),
                service.kept.stores().display()
            ))
        })
    }

    fn close_windows(&self, guard: &mut UiUpdateGuard) -> Result<(), UpdateError> {
        guard.capture_window_displays()?;
        let slots = guard
            .prepare_windows_waiting(WINDOW_WAIT, |_| Ok::<_, UpdateError>(()))
            .map_err(|error| {
                let refused = error.window_refusal().map(|reason| {
                    invalid(format!(
                        "cagents {} is installed, but a window of the version before can't close yet. {reason}",
                        crate::version()
                    ))
                });
                refused.unwrap_or(error)
            })?;
        let displays = guard.window_displays().cloned();
        self.service.kept.note_windows(slots, displays)?;
        guard.close_remaining_prepared_windows(CLOSE_WAIT)?;
        Ok(())
    }
}

/// The windows to open again.
#[derive(Default, Serialize, Deserialize)]
struct ClosedWindows {
    slots: BTreeSet<String>,
    displays: Option<WindowDisplays>,
}

impl Kept {
    /// Whether a package upgrade began that nothing has finished.
    fn began(&self) -> bool {
        self.directory.exists()
    }

    fn windows(&self) -> ClosedWindows {
        optional(fs::read(self.directory.join("windows.json")))
            .and_then(|note| match note {
                Some(note) => Ok(serde_json::from_slice(&note)?),
                None => Ok(ClosedWindows::default()),
            })
            .unwrap_or_else(|error| {
                eprintln!("Could not read which windows were open: {error}");
                ClosedWindows::default()
            })
    }

    /// Adds to those of an earlier try, which may have closed some.
    fn note_windows(
        &self,
        slots: Vec<String>,
        displays: Option<WindowDisplays>,
    ) -> Result<(), UpdateError> {
        let mut closed = self.windows();
        closed.slots.extend(slots);
        closed.displays = match (closed.displays, displays) {
            (Some(earlier), Some(mut now)) if earlier.boot == now.boot => {
                for (slot, display) in earlier.slots {
                    now.slots.entry(slot).or_insert(display);
                }
                Some(now)
            }
            (earlier, now) => now.or(earlier),
        };
        self.note("windows", &closed)
    }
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

/// Whether this version can go on from what `running` says it is. Its program
/// can still be started, although no file has its name.
fn is_earlier(running: &PinnedProcess) -> bool {
    let program = Path::new("/proc")
        .join(running.pid().to_string())
        .join("exe");
    let mut command = Command::new(program);
    command.arg("--version").stdin(Stdio::null());
    crate::install_guard::sanitize_child_environment(&mut command);
    command.output().is_ok_and(|output| {
        goes_on_from(&String::from_utf8_lossy(&output.stdout), crate::version())
    })
}

/// Whether `new` can go on from the program that `said` its version, which
/// stands last.
fn goes_on_from(said: &str, new: &str) -> bool {
    said.split_whitespace().last().is_some_and(|old| {
        // The same version installed once more has nothing to go on with.
        old != new
            && installed_version(old)
                .ok()
                .zip(installed_version(new).ok())
                .is_some_and(|(old, new)| replaces(&new, &old, &old))
    })
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn a_version_goes_on_from_an_earlier_one_that_outlives_its_service() {
        assert!(goes_on_from("cagentsd 0.2.19\n", "0.2.20"));
        assert!(goes_on_from("cagentsd 0.2.20+g0123abc\n", "0.2.20"));
        assert!(!goes_on_from("cagentsd 0.2.20\n", "0.2.20"));
        assert!(!goes_on_from("cagentsd 0.2.21\n", "0.2.20"));
        assert!(!goes_on_from("cagentsd 0.2.18\n", "0.2.20"));
        assert!(!goes_on_from("cagentsd\n", "0.2.20"));
        assert!(!goes_on_from("", "0.2.20"));
    }

    #[test]
    fn every_window_that_was_closed_opens_again_after_a_second_try() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_path_buf(), "package");
        assert!(!kept.began());
        assert!(kept.windows().slots.is_empty());

        create_directory(&kept.directory).unwrap();
        kept.note_windows(vec!["primary".into(), "one".into()], None)
            .unwrap();
        // The process ended here, and "one" hadn't closed yet.
        kept.note_windows(vec!["one".into(), "two".into()], None)
            .unwrap();
        assert!(kept.began());
        assert_eq!(
            kept.windows().slots,
            ["one", "primary", "two"].map(String::from).into()
        );

        kept.remove().unwrap();
        assert!(!kept.began());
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
