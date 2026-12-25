//! Replaces a running 0.2.19 at once, instead of through its own long update.
//!
//! That release can't hand over what it hosts, so its update asks, waits and
//! may refuse. But everything it hosts outlives it: a new service finds the
//! chats and terminals again, as after a crash. So this one starts beside it,
//! the old one is killed, and the new one goes on.
//!
//! 0.2.19 couldn't open its registry again once this version has. A copy made
//! between the two brings it back when this version doesn't start here.
//!
//! Any step can be the last one. A second run for the same job looks at what
//! is there and goes on from it.

use super::installed::{DAEMON_BINARY, UI_BINARY};
use super::*;
use crate::{
    daemon::{RuntimePaths, lease_handoff::LeaseHandoff, standby::Parked},
    install_guard::CurrentExchange,
    instance::UiUpdateGuard,
    pinned_process::PinnedProcess,
};

/// The releases whose service can be killed under what it hosts, each tried
/// with this version.
const REPLACEABLE: &[&str] = &["0.2.19"];
/// How long a killed service may take to be gone.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// How long windows that saved themselves may take to close.
const CLOSE_WAIT: Duration = Duration::from_secs(45);

/// Finishes the update `job_id` in place of the installed version's worker,
/// which waits for the installer that runs this. False leaves the update to
/// that worker.
pub fn take_over(job_id: &str) -> Result<bool, UpdateError> {
    let candidate = locate(&crate::process::current_executable()?)?;
    let state = state_dir(&candidate.prefix)?;
    let Some(mut job) = read_job(&state)?.filter(|job| job.id == job_id) else {
        return Ok(false);
    };
    let Some(worker) = waiting_worker(job_id)? else {
        return Ok(false);
    };
    if !job.phase.is_terminal() {
        let Some(result) = replace(&state, &mut job, &candidate, Fence::Inherited).transpose()
        else {
            return Ok(false);
        };
        let result = finish_worker(&state, &mut job, result, &mut floor::Survivors::default());
        let recorded =
            read_job(&state)?.is_some_and(|saved| saved.id == job.id && saved.phase == job.phase);
        if !recorded {
            return result.map(|()| true);
        }
    }
    // The result is recorded. That worker would go on with its own update.
    worker.signal(libc::SIGKILL)?;
    worker.wait_for_exit(STOP_WAIT)?;
    forget(job_id);
    Ok(true)
}

/// Removes what [`replace`] kept, once the update's result is recorded.
pub(super) fn forget(job: &str) {
    if let Err(error) = Kept::of(job).and_then(|kept| kept.remove()) {
        eprintln!("Could not remove what the update kept: {error}");
    }
}

/// The update worker above this process.
fn waiting_worker(job_id: &str) -> io::Result<Option<PinnedProcess>> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..8 {
        if pid <= 1 {
            break;
        }
        let process = Path::new("/proc").join(pid.to_string());
        let command = fs::read(process.join("cmdline"))?;
        let mut arguments = command.split(|&byte| byte == 0).skip(1);
        if arguments.next() == Some(&b"update-worker"[..])
            && arguments.next() == Some(job_id.as_bytes())
        {
            return PinnedProcess::open(pid).map(Some);
        }
        pid = crate::process::stat::parent_of(&process)?;
    }
    Ok(None)
}

/// Where the launch fence comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fence {
    /// The worker that waits for this process holds it too.
    Inherited,
    Acquired,
}

/// Replaces the running service by `candidate`'s. `None` means that nothing
/// changed and the ordinary update goes on.
pub(super) fn replace(
    state: &Path,
    job: &mut UpdateJob,
    candidate: &InstallLayout,
    fence: Fence,
) -> Result<Option<Completion>, UpdateError> {
    let kept = Kept::of(&job.id)?;
    let began = kept.previous()?;
    let resumed = began.is_some();
    let Some(previous) = began.or_else(|| previous_root(candidate)) else {
        return Ok(None);
    };
    let guard = match fence {
        Fence::Inherited => UiUpdateGuard::from_inherited(UPDATE_GUARD_WAIT),
        Fence::Acquired => UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT),
    };
    let mut guard = match guard {
        Err(error) if !resumed => {
            declined(&error);
            return Ok(None);
        }
        guard => guard?,
    };
    guard.set_fallback_executable(previous.join("bin").join(UI_BINARY));
    let mut takeover = Takeover {
        state,
        job,
        candidate,
        previous,
        kept,
        paths: RuntimePaths::discover().map_err(|error| invalid(error.to_string()))?,
    };
    let result = if let Some(reason) = takeover.kept.reason() {
        Err(invalid(reason))
    } else if takeover.serves_candidate() {
        takeover.confirm(None)
    } else {
        match takeover.prepare(&guard) {
            Err(error) if !resumed => {
                declined(&error);
                forget(&takeover.job.id);
                if fence == Fence::Inherited {
                    guard.leave_launch_fence_with_successor();
                }
                return Ok(None);
            }
            prepared => prepared.and_then(|prepared| {
                takeover.close_windows(&mut guard, &prepared.stamp)?;
                takeover.switch(prepared)
            }),
        }
    };
    match result {
        Ok(()) => Ok(Some(takeover.finish(guard))),
        Err(error) => Err(takeover.go_back(guard, error)),
    }
}

fn declined(error: &dyn std::fmt::Display) {
    eprintln!("The running version can't be replaced at once, so its own update goes on: {error}");
}

/// The version to go back to, if the running service can be replaced at once.
fn previous_root(candidate: &InstallLayout) -> Option<PathBuf> {
    let owner = installed_daemon_owner(candidate).ok()??;
    if !REPLACEABLE.contains(&owner.version.as_str()) {
        return None;
    }
    let served = served_version_root(candidate).ok()?;
    Some(if served == candidate.version_root {
        owner.version_root
    } else {
        served
    })
}

fn stop(process: &PinnedProcess) -> Result<(), UpdateError> {
    process.signal(libc::SIGKILL)?;
    if process.wait_for_exit(STOP_WAIT)? {
        Ok(())
    } else {
        Err(invalid("The background service didn't end"))
    }
}

/// The new version, started but not yet serving.
struct Prepared {
    stamp: installed::Stamp,
    standby: Parked,
    selection: Option<CurrentExchange>,
}

struct Takeover<'a> {
    state: &'a Path,
    job: &'a mut UpdateJob,
    candidate: &'a InstallLayout,
    previous: PathBuf,
    kept: Kept,
    paths: RuntimePaths,
}

impl Takeover<'_> {
    fn daemon(&self) -> PathBuf {
        self.candidate.version_root.join("bin").join(DAEMON_BINARY)
    }

    fn running(&self) -> Result<Option<PinnedProcess>, UpdateError> {
        crate::daemon::running_process_at(&self.paths).map_err(|error| invalid(error.to_string()))
    }

    fn is_candidate(&self, process: &PinnedProcess) -> bool {
        process
            .executable()
            .is_ok_and(|executable| executable == self.daemon())
    }

    fn serves_candidate(&self) -> bool {
        matches!(self.running(), Ok(Some(process)) if self.is_candidate(&process))
    }

    /// Everything that can fail while the running service still serves.
    fn prepare(&self, guard: &UiUpdateGuard) -> Result<Prepared, UpdateError> {
        let root = &self.candidate.version_root;
        let prefix = &self.candidate.prefix;
        let stamp = installed::stamp(root)?;
        let standby = Parked::launch(&self.daemon(), stamp.daemon_inode(), guard, None)?;
        let selection = if served_version_root(self.candidate)? == *root {
            None
        } else {
            let link = Path::new("versions").join(&self.candidate.version);
            let current = fs::read_link(prefix.join("current"))?;
            Some(CurrentExchange::prepare(prefix, &link, &current)?)
        };
        self.kept.begin(&self.previous)?;
        Ok(Prepared {
            stamp,
            standby,
            selection,
        })
    }

    /// Has every window save itself and close. One that can't, as while
    /// something in it isn't saved, ends the update with its reason.
    fn close_windows(
        &mut self,
        guard: &mut UiUpdateGuard,
        stamp: &installed::Stamp,
    ) -> Result<(), UpdateError> {
        // An earlier run may have closed some already.
        let closed = windows::slots_to_reopen_in(self.state)?;
        if closed.is_empty() {
            guard.capture_window_displays()?;
            let cancellation = CancellationToken::for_job(self.state, &self.job.id)?;
            windows::verify_candidate(
                self.state,
                self.job,
                guard.has_running_windows()?,
                &cancellation,
                || stamp.open_ui(&self.candidate.version_root),
                guard.window_displays(),
            )?;
        } else {
            windows::restore_displays(guard, self.state, self.job, &closed)?;
        }
        if !guard.has_running_windows()? {
            return Ok(());
        }
        set_phase(
            self.state,
            self.job,
            UpdatePhase::ClosingWindows,
            "Saving your windows",
        )?;
        let prepared = prepare_windows(
            self.state,
            self.job,
            |waits| guard.prepare_windows_waiting(WINDOW_WAIT, waits),
            |_, _| Ok(()),
        )?;
        if closed.is_empty() {
            let displays = guard.window_displays().cloned();
            windows::remember_slots(self.state, self.job, prepared, None, displays)?;
        }
        confirmation::check_cancelled(self.state, self.job)?;
        guard.close_remaining_prepared_windows(CLOSE_WAIT)?;
        Ok(())
    }

    /// The moment nobody serves.
    fn switch(&mut self, mut prepared: Prepared) -> Result<(), UpdateError> {
        let message = format!("Starting cagents {}", self.job.version);
        set_phase(self.state, self.job, UpdatePhase::Installing, &message)?;
        prepared.standby.check_running()?;
        let standby = PinnedProcess::open(prepared.standby.pid())?;
        let timeout = crate::install_guard::daemon_start_timeout()?;
        if let Some(running) = self.running()? {
            stop(&running)?;
        }
        let lease = self.lease()?;
        self.kept.copy_stores()?;
        if let Some(selection) = prepared.selection.take() {
            selection.commit()?;
        }
        let mut overdue = false;
        let started = prepared
            .standby
            .activate(&self.daemon(), Some(&lease), None, timeout, || {
                // The previous version can serve again once this one is gone.
                overdue = true;
                let _ = standby.signal(libc::SIGKILL);
            })
            .map_err(|error| match error.kind() {
                _ if overdue => invalid("Its background service didn't answer in time."),
                io::ErrorKind::UnexpectedEof => {
                    invalid("Its background service ended while it was starting.")
                }
                _ => error.into(),
            })
            .and_then(|()| self.confirm(Some(&standby)));
        if started.is_err() {
            stop(&standby)?;
        }
        started
    }

    /// Waits until the new service has found again what the old one hosted.
    /// It serves by now, so what it couldn't find is no reason to go back.
    fn confirm(&self, standby: Option<&PinnedProcess>) -> Result<(), UpdateError> {
        let timeout = crate::install_guard::daemon_start_timeout()?;
        let pid = standby.map(PinnedProcess::pid);
        match installed::confirm_daemon_ready(&self.daemon(), pid, timeout) {
            Err(error) if self.serves_candidate() => {
                eprintln!("{error}");
                Ok(())
            }
            result => result,
        }
    }

    /// The runtime of a service that ended. Nobody can start another one
    /// while this process holds the launch fence.
    fn lease(&self) -> Result<LeaseHandoff, UpdateError> {
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            let lease = LeaseHandoff::try_acquire(&self.paths)
                .map_err(|error| invalid(error.to_string()))?;
            if let Some(lease) = lease {
                return Ok(lease);
            }
            if Instant::now() >= deadline {
                return Err(invalid("Another background service is running"));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn finish(self, guard: UiUpdateGuard) -> Completion {
        let published =
            installed::publish_selection(None, self.candidate).and_then(|staged| match staged {
                true => Ok(()),
                false => installed::publish_local_editor_launchers(self.candidate),
            });
        if let Err(error) = published {
            eprintln!("Could not publish the editor's launchers: {error}");
        }
        installed::refresh_selected_editor_mime_database(self.candidate);
        let pane_notes = self.reopen(guard, &self.candidate.version_root);
        windows::forget_slots(self.state, self.job);
        Completion {
            handoff: Handoff::Served,
            pane_notes,
        }
    }

    /// Opens the windows this update closed with the program in `root`.
    /// Returns what there is to say about them.
    fn reopen(&self, mut guard: UiUpdateGuard, root: &Path) -> Option<String> {
        let ui = root.join("bin").join(UI_BINARY);
        guard.set_fallback_executable(ui.clone());
        let reopened = windows::slots_to_reopen_in(self.state).and_then(|slots| {
            windows::restore_displays(&mut guard, self.state, self.job, &slots)?;
            Ok(guard.relaunch_missing_windows_with_notes(&slots, &ui)?)
        });
        reopened.unwrap_or_else(|error| {
            Some(format!(
                "Not every window opened again. Open cagents to get them back. {error}"
            ))
        })
    }

    /// Leaves the previous version serving and its windows open, and returns
    /// what to say about it.
    fn go_back(mut self, guard: UiUpdateGuard, error: UpdateError) -> UpdateError {
        let running = self.running().ok().flatten();
        if self.kept.reason().is_none()
            && running.is_some_and(|process| !self.is_candidate(&process))
        {
            // It was never stopped.
            if guard.prepared_window_slots().is_empty() {
                self.reopen(guard, &self.previous);
            } else {
                drop(guard);
            }
            windows::forget_slots(self.state, self.job);
            return error;
        }
        let reason = error.record_message();
        eprintln!("{reason}");
        let new = self.job.version.clone();
        let old = self.previous.file_name().unwrap_or_default().display();
        let _ = set_phase(
            self.state,
            self.job,
            UpdatePhase::Installing,
            &format!("Starting cagents {old} again"),
        );
        let back = self.start_previous(&guard, &reason);
        if let Some(note) = self.reopen(guard, &self.previous) {
            eprintln!("{note}");
        }
        windows::forget_slots(self.state, self.job);
        match back {
            Ok(()) => invalid(format!(
                "cagents {new} didn't start here, so {old} is back. {reason}"
            )),
            Err(error) => {
                eprintln!("{error}");
                let kept = match self.kept.set_aside() {
                    Ok(Some(stores)) => {
                        format!(" Your saved work is in {}.", stores.display())
                    }
                    Ok(None) => String::new(),
                    Err(error) => {
                        eprintln!("{error}");
                        String::new()
                    }
                };
                invalid(format!(
                    "cagents {new} didn't start here, and {old} didn't start again either. {error}{kept}"
                ))
            }
        }
    }

    fn start_previous(&self, guard: &UiUpdateGuard, reason: &str) -> Result<(), UpdateError> {
        if let Some(running) = self.running()? {
            if !self.is_candidate(&running) {
                return Ok(());
            }
            stop(&running)?;
        }
        {
            let _lease = self.lease()?;
            self.kept.note_reason(reason);
            self.kept.put_back_stores()?;
            if served_version_root(self.candidate)? == self.candidate.version_root {
                installed::restore_current(
                    &self.candidate.prefix,
                    &self.candidate.version_root,
                    &self.previous,
                )?;
            }
        }
        let mut command = Command::new(self.previous.join("bin/cagents"));
        command.args(["--json", "daemon", "start"]);
        crate::install_guard::sanitize_child_environment(&mut command);
        // SAFETY: the hook marks unrelated descriptors close-on-exec.
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        // A full disk may be why the update failed. It must not keep the
        // previous version from starting.
        let output = installed::StartupOutput::create(self.state).ok();
        match &output {
            Some(output) => output.attach(&mut command)?,
            None => {
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        guard.inherit_for_install(&mut command)?;
        let timeout = crate::install_guard::daemon_start_timeout()?;
        let started = crate::install_guard::wait_daemon_start(&mut command, timeout);
        let reason = output.and_then(|output| output.record(&mut io::stderr().lock()));
        started
            .map_err(|failure| installed::startup_failure(&failure.error, reason.as_deref(), false))
    }
}

/// The registry's files. The other stores are the same for both versions.
const STORES: &[&str] = &["workspace-model.sqlite3", "workspace-model.sqlite3-wal"];
const STORE_INDEX: &str = "workspace-model.sqlite3-shm";
const KEPT_PREFIX: &str = ".takeover-";

/// What brings the previous version back, beside the stores it belongs to, so
/// that putting them back takes no space. It is there from the last moment
/// nothing had changed until the update's result is recorded.
struct Kept {
    data: PathBuf,
    directory: PathBuf,
}

impl Kept {
    fn of(job: &str) -> io::Result<Self> {
        let data = crate::instance::project_dirs()
            .ok_or_else(|| io::Error::other("The data directory is unavailable"))?
            .data_dir()
            .to_path_buf();
        Ok(Self::beside(data, job))
    }

    fn beside(data: PathBuf, job: &str) -> Self {
        let directory = data.join(format!("{KEPT_PREFIX}{job}"));
        Self { data, directory }
    }

    /// The installation to go back to, if a run began.
    fn previous(&self) -> io::Result<Option<PathBuf>> {
        optional(fs::read_link(self.directory.join("previous")))
    }

    fn begin(&self, previous: &Path) -> io::Result<()> {
        // Nothing uses what an update that never ended kept.
        for entry in fs::read_dir(&self.data)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(KEPT_PREFIX.as_bytes())
                && entry.path() != self.directory
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        create_directory(&self.directory)?;
        existing(std::os::unix::fs::symlink(
            previous,
            self.directory.join("previous"),
        ))
    }

    /// Copies the stores nobody has open. Copies an earlier run finished stay:
    /// the new version may have changed the stores since.
    fn copy_stores(&self) -> io::Result<()> {
        let stores = self.directory.join("stores");
        if stores.try_exists()? {
            return Ok(());
        }
        let partial = self.directory.join("partial");
        optional(fs::remove_dir_all(&partial))?;
        create_directory(&partial)?;
        for name in STORES {
            optional(fs::copy(self.data.join(name), partial.join(name)))?;
        }
        fs::rename(partial, stores)
    }

    /// Goes on where an earlier run ended: a file no longer kept is back.
    fn put_back_stores(&self) -> io::Result<()> {
        let stores = self.directory.join("stores");
        let [registry, log] = STORES else {
            unreachable!()
        };
        let kept = stores.join(registry);
        if kept.try_exists()? {
            for name in STORES {
                if let Some(file) = optional(File::open(stores.join(name)))? {
                    file.sync_all()?;
                }
            }
            // What the new version logged must not be read into the old file.
            optional(fs::remove_file(self.data.join(log)))?;
            optional(fs::remove_file(self.data.join(STORE_INDEX)))?;
            fs::rename(kept, self.data.join(registry))?;
        }
        optional(fs::rename(stores.join(log), self.data.join(log)))?;
        Ok(())
    }

    /// From here on the previous version comes back, whoever goes on.
    fn note_reason(&self, reason: &str) {
        if let Err(error) = fs::write(self.directory.join("reason"), reason) {
            eprintln!("Could not note why the update went back: {error}");
        }
    }

    fn reason(&self) -> Option<String> {
        fs::read_to_string(self.directory.join("reason")).ok()
    }

    /// Keeps the copied stores for the person. Returns where they are.
    fn set_aside(&self) -> io::Result<Option<PathBuf>> {
        let stores = self.directory.join("stores");
        if !stores.join(STORES[0]).try_exists()? {
            return Ok(None);
        }
        let aside = self
            .data
            .join(format!("before-update-{}", uuid::Uuid::new_v4()));
        fs::rename(stores, &aside)?;
        Ok(Some(aside))
    }

    fn remove(&self) -> io::Result<()> {
        optional(fs::remove_dir_all(&self.directory)).map(drop)
    }
}

fn create_directory(path: &Path) -> io::Result<()> {
    existing(fs::DirBuilder::new().mode(0o700).create(path))
}

fn existing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    const JOB: &str = "7d0a4f0e-2f5b-4f3e-9d55-0d8f8b8f2a11";

    fn read(directory: &Path) -> Vec<Option<String>> {
        [STORES[0], STORES[1], STORE_INDEX]
            .iter()
            .map(|name| fs::read_to_string(directory.join(name)).ok())
            .collect()
    }

    fn write(directory: &Path, contents: [&str; 3]) {
        for (name, content) in [STORES[0], STORES[1], STORE_INDEX].iter().zip(contents) {
            fs::write(directory.join(name), content).unwrap();
        }
    }

    fn some(contents: [&str; 2]) -> Vec<Option<String>> {
        let [registry, log] = contents.map(|content| Some(content.to_owned()));
        vec![registry, log, None]
    }

    #[test]
    fn the_previous_version_gets_its_registry_back() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", "old index"]);
        assert_eq!(kept.previous().unwrap(), None);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();

        write(data.path(), ["new", "new log", "new index"]);
        // A second run must not take what the new version wrote for the old.
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();
        kept.put_back_stores().unwrap();

        assert_eq!(read(data.path()), some(["old", "old log"]));
        assert_eq!(
            kept.previous().unwrap().as_deref(),
            Some(Path::new("/prefix/versions/0.2.19"))
        );
        // The old version may have written since a run that ended here.
        write(data.path(), ["old", "old log and more", ""]);
        kept.put_back_stores().unwrap();
        assert_eq!(read(data.path())[1].as_deref(), Some("old log and more"));
        kept.remove().unwrap();
        kept.remove().unwrap();
        assert_eq!(fs::read_dir(data.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_return_goes_on_between_the_registry_and_its_log() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", ""]);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();
        let stores = kept.directory.join("stores");
        fs::rename(stores.join(STORES[0]), data.path().join(STORES[0])).unwrap();
        fs::remove_file(data.path().join(STORES[1])).unwrap();
        fs::remove_file(data.path().join(STORE_INDEX)).unwrap();

        kept.put_back_stores().unwrap();

        assert_eq!(read(data.path()), some(["old", "old log"]));
    }

    #[test]
    fn a_copy_that_was_cut_short_is_made_again() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", ""]);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        create_directory(&kept.directory.join("partial")).unwrap();
        fs::write(kept.directory.join("partial").join(STORES[0]), "o").unwrap();

        // Nothing was changed yet, so there is nothing to put back.
        kept.put_back_stores().unwrap();
        assert_eq!(read(data.path())[0].as_deref(), Some("old"));

        kept.copy_stores().unwrap();
        assert_eq!(
            read(&kept.directory.join("stores")),
            some(["old", "old log"])
        );
    }

    #[test]
    fn an_update_removes_what_an_earlier_one_kept() {
        let data = tempfile::tempdir().unwrap();
        write(data.path(), ["old", "old log", ""]);
        let earlier = Kept::beside(data.path().to_owned(), "earlier");
        earlier.begin(Path::new("/prefix/versions/0.2.18")).unwrap();
        earlier.copy_stores().unwrap();

        let kept = Kept::beside(data.path().to_owned(), JOB);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();

        assert!(!earlier.directory.exists());
        assert_eq!(read(data.path())[0].as_deref(), Some("old"));
        assert_eq!(kept.reason(), None);
        kept.note_reason("The disk is full");
        assert_eq!(kept.reason().as_deref(), Some("The disk is full"));
    }
}
