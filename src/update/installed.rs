//! A locally installed matched set uses the same review and checkpoint flow.
use super::*;
use crate::digest::{DigestWriter, hex};

pub(super) const DAEMON_BINARY: &str = "cagentsd";
pub(super) const UI_BINARY: &str = "cagents-ui";
const DICTATION_BINARY: &str = "cagents-dictate";
// Earlier handoff readers stamp the first three programs in this order.
pub(super) const PROGRAMS: &[&str] = &["cagents", UI_BINARY, DAEMON_BINARY, DICTATION_BINARY];
pub(super) const CORE_PROGRAMS: &[&str] = PROGRAMS.split_at(3).0;
/// All there is on a computer without a screen.
const BASE_PROGRAMS: &[&str] = &["cagents", DAEMON_BINARY];
const DICTATION_NOTICES: &str = "share/doc/cagents/THIRD-PARTY-NOTICES";

/// The folder's name and the version in it.
fn named(root: &Path) -> (&str, &str) {
    let name = root.file_name().and_then(|name| name.to_str());
    let name = name.unwrap_or_default();
    (name, crate::install::version_in(name))
}

/// What the version at `root` cannot be without.
pub(super) fn core_programs(root: &Path) -> &'static [&'static str] {
    // As the background service names a version for a computer without a
    // screen: `0.2.21-0123456789ab-base`.
    let (name, version) = named(root);
    if name != version && name.ends_with("-base") {
        BASE_PROGRAMS
    } else {
        CORE_PROGRAMS
    }
}

fn installed_programs(root: &Path) -> io::Result<&'static [&'static str]> {
    let core = core_programs(root);
    if core == BASE_PROGRAMS {
        return Ok(core);
    }
    // v0.2.0 was the first published release with dictation. Earlier local
    // builds that shipped it paired the helper with these notices (#3759).
    let shipped_in_release = Version::parse(named(root).1)
        .is_ok_and(|version| (version.major, version.minor, version.patch) >= (0, 2, 0));
    if shipped_in_release
        || entry_exists(&root.join(DICTATION_NOTICES))?
        || entry_exists(&root.join("bin").join(DICTATION_BINARY))?
    {
        Ok(PROGRAMS)
    } else {
        Ok(core)
    }
}

/// Verify the extra companion before selecting a candidate. Core installation
/// identity is checked separately so a damaged helper cannot strand its owner.
pub(super) fn validated_programs(root: &Path) -> Result<&'static [&'static str], UpdateError> {
    let programs = installed_programs(root)?;
    if programs.contains(&DICTATION_BINARY) {
        program_metadata(&root.join("bin"), DICTATION_BINARY)?;
    }
    Ok(programs)
}

#[cfg(test)]
pub(super) fn write_dictation_fixture(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let helper = bin.join(DICTATION_BINARY);
    fs::write(&helper, b"dictation fixture").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
}

fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
pub(super) const LOCAL_STAGE_MARKER: &str = ".cagents-local-candidate-v1";
const LOCAL_SOURCE_MARKER: &str = ".cagents-local-source-v1";

#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(target_os = "macos", derive(Serialize, Deserialize))]
pub(super) struct Selection {
    current: PathBuf,
    previous_link: Option<PathBuf>,
}

impl Selection {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn previous_link(&self) -> Option<&Path> {
        self.previous_link.as_deref()
    }
    /// Test only the selected source. The staged candidate may no longer
    /// exist, which must not prevent checking whether the source is intact.
    #[cfg(target_os = "macos")]
    pub(super) fn source_is_unchanged(&self, layout: &InstallLayout) -> Result<bool, UpdateError> {
        Ok(
            self.previous_link.as_ref() == Some(&fs::read_link(layout.prefix.join("current"))?)
                && served_version_root(layout)? == self.current,
        )
    }

    pub(super) fn capture(candidate: &InstallLayout) -> Result<Self, UpdateError> {
        let current = served_version_root(candidate)?;
        if current == candidate.version_root {
            return Ok(Self {
                current,
                previous_link: None,
            });
        }
        let prior = read_private(&candidate.version_root.join(LOCAL_STAGE_MARKER), 256)?;
        let previous_link = fs::read_link(candidate.prefix.join("current"))?;
        if !current
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| prior.strip_suffix(b"\n") == Some(name.as_bytes()))
            || served_version_root(candidate)? != current
        {
            return Err(invalid(
                "The public installation changed since this build was staged",
            ));
        }
        Ok(Self {
            current,
            previous_link: Some(previous_link),
        })
    }

    pub(super) fn prepare(
        &self,
        candidate: &InstallLayout,
    ) -> Result<Option<crate::install_guard::CurrentExchange>, UpdateError> {
        if *self != Self::capture(candidate)? {
            return Err(invalid(
                "The installed application changed; review the new build before updating",
            ));
        }
        self.previous_link
            .as_deref()
            .map(|expected| {
                crate::install_guard::CurrentExchange::prepare(
                    &candidate.prefix,
                    candidate.link()?,
                    expected,
                )
                .map_err(UpdateError::from)
            })
            .transpose()
    }
}

pub(super) fn complete_selection(
    switch: Option<crate::install_guard::CurrentExchange>,
    candidate: &InstallLayout,
) -> Result<(), UpdateError> {
    let selected = publish_selection(switch, candidate)?;
    #[cfg(target_os = "linux")]
    if selected {
        refresh_selected_editor_mime_database(candidate);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = selected;
    Ok(())
}

/// Returns whether this publication selected the staged Linux installation.
pub(super) fn publish_selection(
    switch: Option<crate::install_guard::CurrentExchange>,
    candidate: &InstallLayout,
) -> Result<bool, UpdateError> {
    let switched = switch.is_some();
    if let Some(switch) = switch {
        switch.commit()?;
    }
    #[cfg(target_os = "linux")]
    let (switched, selected) = {
        // After an interrupted commit the selector may already be in place.
        // A local marker allows the verified retry to settle its launchers.
        let staged = !switched
            && read_private(&candidate.version_root.join(LOCAL_STAGE_MARKER), 256).is_ok();
        let activated = !switched
            && !staged
            && read_private(&candidate.version_root.join(LOCAL_SOURCE_MARKER), 256).is_ok();
        let selected = switched
            || ((staged || activated)
                && selected_candidate(&candidate.prefix, &candidate.version_root).is_ok());
        if selected && let Err(error) = publish_local_editor_launchers(candidate) {
            // Selection already committed. An optional launcher I/O failure
            // must not report the verified serving daemon as a failed startup.
            tracing::warn!(%error, "Could not publish the selected Ceditor launchers");
        }
        (switched || (selected && staged), selected)
    };
    #[cfg(not(target_os = "linux"))]
    let (switched, selected) = {
        let staged = !switched
            && read_private(&candidate.version_root.join(LOCAL_STAGE_MARKER), 256).is_ok();
        let selected =
            staged && selected_candidate(&candidate.prefix, &candidate.version_root).is_ok();
        (switched || selected, false)
    };
    if switched {
        match fs::rename(
            candidate.version_root.join(LOCAL_STAGE_MARKER),
            candidate.version_root.join(LOCAL_SOURCE_MARKER),
        ) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => eprintln!("Could not retire the local staging marker: {error}"),
        }
    }
    if (switched || selected_candidate(&candidate.prefix, &candidate.version_root).is_ok())
        && let Err(error) = crate::install_guard::retire_staged_owner(&candidate.version_root)
    {
        tracing::warn!(%error, "Could not remove the staged owner marker");
    }
    Ok(selected)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stamp(Vec<BinaryStamp>);

/// Device, inode and size, then when its contents and when anything about it
/// last changed. Another build may read it from a handoff, so it stays whole.
#[derive(Clone, Serialize, Deserialize)]
struct BinaryStamp(u64, u64, u64, i64, i64, i64, i64);

impl PartialEq for BinaryStamp {
    /// Versions share equal files through hard links where the disk can do no
    /// better, so preparing or deleting another one moves the last time.
    fn eq(&self, other: &Self) -> bool {
        (self.0, self.1, self.2, self.3, self.4) == (other.0, other.1, other.2, other.3, other.4)
    }
}

impl Eq for BinaryStamp {}

impl Stamp {
    pub(super) fn open_ui(&self, root: &Path) -> Result<File, UpdateError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(root.join("bin").join(UI_BINARY))?;
        let metadata = file.metadata()?;
        validate_program(UI_BINARY, &metadata)?;
        if self.of(UI_BINARY) != Some(&binary_stamp(&metadata)) {
            return Err(invalid("The staged UI changed since it was verified"));
        }
        Ok(file)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn core(&self) -> Self {
        Self(self.0[..CORE_PROGRAMS.len().min(self.0.len())].to_vec())
    }

    fn of(&self, binary: &str) -> Option<&BinaryStamp> {
        let programs = if self.0.len() == BASE_PROGRAMS.len() {
            BASE_PROGRAMS
        } else {
            PROGRAMS
        };
        let index = programs.iter().position(|&program| program == binary)?;
        self.0.get(index)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn daemon_inode(&self) -> (u64, u64) {
        let &BinaryStamp(device, inode, ..) = self.of(DAEMON_BINARY).unwrap();
        (device, inode)
    }
}

pub(super) fn stamp(root: &Path) -> Result<Stamp, UpdateError> {
    stamp_with_limit(root, ARCHIVE_LIMIT)
}

pub(super) fn stamp_with_limit(root: &Path, max_size: u64) -> Result<Stamp, UpdateError> {
    stamp_programs(root, installed_programs(root)?, max_size)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn core_stamp(root: &Path) -> Result<Stamp, UpdateError> {
    stamp_programs(root, core_programs(root), ARCHIVE_LIMIT)
}

fn stamp_programs(root: &Path, programs: &[&str], max_size: u64) -> Result<Stamp, UpdateError> {
    let bin = root.join("bin");
    let mut entries = Vec::with_capacity(programs.len());
    for &binary in programs {
        let metadata = program_metadata(&bin, binary)?;
        if metadata.len() > max_size {
            return Err(invalid(format!(
                "Installed bin/{binary} exceeds the update size limit"
            )));
        }
        entries.push(binary_stamp(&metadata));
    }
    Ok(Stamp(entries))
}

fn binary_stamp(metadata: &fs::Metadata) -> BinaryStamp {
    BinaryStamp(
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn program_metadata(bin: &Path, binary: &str) -> Result<fs::Metadata, UpdateError> {
    let metadata = fs::symlink_metadata(bin.join(binary))
        .map_err(|error| invalid(format!("Cannot inspect installed bin/{binary}: {error}")))?;
    validate_program(binary, &metadata)?;
    Ok(metadata)
}

fn validate_program(binary: &str, metadata: &fs::Metadata) -> Result<(), UpdateError> {
    if !metadata.is_file()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o022 != 0
    {
        return Err(invalid(format!(
            "Installed bin/{binary} must be an owned regular file without shared write permission"
        )));
    }
    if binary == DICTATION_BINARY && metadata.mode() & 0o100 == 0 {
        return Err(invalid(format!(
            "Installed bin/{binary} must be executable"
        )));
    }
    Ok(())
}

pub(super) fn digest(root: &Path, binaries: &[&str]) -> Result<String, UpdateError> {
    let mut hash = DigestWriter(Sha256::new());
    for &binary in binaries {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(root.join("bin").join(binary))
            .map_err(|error| invalid(format!("Cannot open installed bin/{binary}: {error}")))?;
        let metadata = file.metadata()?;
        validate_program(binary, &metadata)?;
        let size = metadata.len();
        if size > ARCHIVE_LIMIT {
            return Err(invalid("installed binary exceeds update size limit"));
        }
        hash.0.update(binary.as_bytes());
        hash.0.update(size.to_le_bytes());
        if io::copy(&mut file.take(size + 1), &mut hash)? != size {
            return Err(invalid("installed binary changed during verification"));
        }
    }
    Ok(hex(&hash.0.finalize()))
}

pub(super) enum Candidate<'a> {
    Local(&'a Path),
    #[cfg(target_os = "macos")]
    Release(&'a super::release_stage::VerifiedCandidate),
}

impl Candidate<'_> {
    fn root(&self) -> &Path {
        match self {
            Self::Local(root) => root,
            #[cfg(target_os = "macos")]
            Self::Release(release) => &release.root,
        }
    }

    pub(super) fn digest(&self) -> Result<String, UpdateError> {
        match self {
            Self::Local(root) => digest(root, installed_programs(root)?),
            #[cfg(target_os = "macos")]
            Self::Release(release) => release.digest(),
        }
    }
}

pub(super) enum Origin<'a> {
    Window,
    Terminal { window_owner_bin: Option<&'a Path> },
}

pub(super) fn perform(
    installation: &Installation,
    state: &Path,
    job: &mut UpdateJob,
    candidate: Candidate<'_>,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    survivors: &mut floor::Survivors,
    origin: Origin<'_>,
) -> Result<Completion, UpdateError> {
    let (terminal, window_owner_bin) = match origin {
        Origin::Window => (false, None),
        Origin::Terminal { window_owner_bin } => (true, window_owner_bin),
    };
    let root = candidate.root();
    let layout = locate(&crate::process::current_executable()?)?;
    if layout.version_root != root {
        return Err(invalid(
            "the installed candidate changed; inspect the installation again",
        ));
    }
    #[cfg(target_os = "macos")]
    if matches!(candidate, Candidate::Release(_)) {
        candidate.digest()?;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(replaced) =
        takeover::replace(state, job, &layout, takeover::Fence::Acquired).transpose()
    {
        return replaced;
    }
    let (source_protocol, _) = source::inspect_identity(None)?;
    // Retain the exact installation boundary even for an older source.
    let source_owner = installed_daemon_owner(&layout)?;
    let selection = Selection::capture(&layout)?;
    set_phase(
        state,
        job,
        UpdatePhase::Verifying,
        "Verifying the installed application set",
    )?;
    let before = stamp(root)?;
    let identity = candidate.digest()?;
    let cancellation = CancellationToken::for_job(state, &job.id)?;
    let staged = candidate::Staged::from_installed(
        root.join("bin/cagents"),
        job.version.clone(),
        identity,
        &cancellation,
    )?;
    if stamp(root)? != before {
        return Err(invalid(
            "the installed application changed during verification",
        ));
    }
    let mut turns = source::TurnReview::default();
    let mut observe = |policy| {
        if Selection::capture(&layout)? != selection || stamp(root)? != before {
            return Err(invalid(
                "the installed application changed; review the new build before updating",
            ));
        }
        turns.apply(observe_installed_source(&layout, root, &staged, policy)?)
    };
    if staged.identity.protocol == source_protocol {
        staged.verify_compatible_handshake(&cancellation)?;
    }
    // A different installed daemon is replaced even at the same protocol.
    // Inspect with the same intent used by the reviewed impact and preflight.
    let replaces_compatible_daemon = source_owner
        .as_ref()
        .is_some_and(|owner| owner.version_root != root);
    let inspection = reconcile_saved_sources(staged.identity.protocol, replaces_compatible_daemon)?;
    let selected_version = locate(&selection.current.join("bin/cagents"))?.version;
    let context = ReviewContext::capture(&selected_version, window_owner_bin)?;
    // Only a check that passed is kept: without windows there is none yet.
    let mut verified_native_startup = false;
    let (confirmed, inspection, (mut recovery, mut guard)) = confirm_and_inspect_panes(
        state,
        job,
        terminal,
        &mut observe,
        inspection,
        |observe, policy, inspection| {
            Ok(context.apply(observe(policy)?.with_inspection(inspection)))
        },
        |observe, job, confirmed, drain| {
            let mut recovery = recovery::Context::default();
            // Recorded again once the windows stand still; one that can't be
            // recorded ends the update before it asks anything of them.
            recovery.capture(state, job)?;
            let mut guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
            // The launch fence now holds new work, as the drain did until here.
            drop(drain);
            confirmation::check_cancelled(state, job)?;
            if let Some(expected) = window_owner_bin {
                verify_installed_window_owner(&layout, expected, &guard.verified_windows()?)?;
            }
            #[cfg(target_os = "linux")]
            guard.capture_window_displays()?;
            if !verified_native_startup {
                verified_native_startup = windows::verify_candidate(
                    state,
                    job,
                    guard.has_running_windows()?,
                    &cancellation,
                    || before.open_ui(root),
                    #[cfg(target_os = "linux")]
                    guard.window_displays(),
                )?;
            }
            set_phase(
                state,
                job,
                UpdatePhase::ClosingWindows,
                "Saving and closing all application windows",
            )?;
            confirmation::check_before_window_preparation(state, job, || {
                confirmation::check_window_checkpoint(terminal, confirmed)
            })?;
            let prepared_slots = prepare_windows(
                state,
                job,
                |waits| guard.prepare_windows_waiting(WINDOW_WAIT, waits),
                |state, job| recovery.capture(state, job),
            )?;
            if verified_native_startup {
                windows::remember_slots(
                    state,
                    job,
                    prepared_slots,
                    recovery.retained_source(confirmed.replaces_daemon),
                    #[cfg(target_os = "linux")]
                    guard.window_displays().cloned(),
                )?;
            }
            let inspected = crate::install_guard::preflight_source_panes(
                &guard,
                confirmed
                    .daemon
                    .as_ref()
                    .map(|daemon| daemon.capability.proof.clone()),
                confirmed.replaces_daemon,
            )?;
            if candidate.digest().map_err(io::Error::other)? != staged.identity.digest {
                return Err(invalid(
                    "The installed build changed during pane inspection; existing windows were kept open",
                ));
            }
            let latest = context.apply(
                observe(
                    confirmed
                        .daemon
                        .as_ref()
                        .map_or(impact::Policy::WhenIdle, |daemon| daemon.policy),
                )
                .map_err(io::Error::other)?
                .with_inspection(&inspected),
            );
            Ok((latest, inspected, (recovery, guard)))
        },
    )?;
    confirmation::check_cancelled(state, job)?;
    #[cfg(target_os = "linux")]
    let parks_successor = confirmed.replaces_daemon
        || (selection.previous_link.is_some() && confirmed.daemon.is_none());
    #[cfg(target_os = "macos")]
    let parks_successor = confirmed.replaces_daemon && selection.previous_link.is_some();
    #[cfg(target_os = "macos")]
    if parks_successor {
        survivors.require_acknowledged_preparation();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let parks_successor = false;
    let cli = root
        .join("bin")
        .join(crate::companion::Product::Cli.file_name());
    #[cfg(target_os = "linux")]
    let mark_workspace_candidate =
        !parks_successor && confirmed.daemon.is_none() && super::supports_workspace_candidate(&cli);
    let switch = if parks_successor {
        None
    } else {
        selection.prepare(&layout)?
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut standby = parks_successor
        .then(|| {
            crate::daemon::standby::Parked::launch(
                &root.join("bin").join(DAEMON_BINARY),
                before.daemon_inode(),
                &guard,
                selection.previous_link.as_deref(),
            )
        })
        .transpose()
        .map_err(|error| {
            invalid(format!("The replacement background service could not start. Everything you had open still is. {error}"))
        })?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[cfg(target_os = "macos")]
    if standby.is_some() {
        super::ready_plan::require_no_activation()?;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if standby.is_some() && stamp(root)? != before {
        return Err(invalid(
            "The installed application changed before the replacement could start",
        ));
    }
    let mut startup_attempted = false;
    let mut startup_owned = false;
    let mut previous = None;
    let mut original_schema = None;
    #[cfg(target_os = "macos")]
    let mut original_image = None;
    let mut result = (|| {
        if let Some(daemon) = &confirmed.daemon {
            let paths = crate::daemon::RuntimePaths::discover()
                .map_err(|error| invalid(error.to_string()))?;
            let source =
                crate::daemon::lease_handoff::HandoffSource::pin(&paths, &daemon.capability.proof)
                    .map_err(|error| invalid(error.to_string()))?;
            let executable = source.executable()?;
            let owner = locate(&executable)?;
            if owner.prefix != installation.prefix
                || source.exited()?
                || recovery.census.as_ref().and_then(|c| c.source.as_ref())
                    != Some(&daemon.capability.proof)
            {
                return Err(invalid(
                    "The census belongs to a different source; shutdown was not requested",
                ));
            }
            #[cfg(target_os = "macos")]
            if parks_successor {
                original_image = Some(super::ready_plan::SourceImage::capture(
                    &source, &owner, &selection,
                )?);
            }
            previous = (owner.version_root != root).then_some(owner.version_root);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(standby) = standby.as_mut() {
            standby.check_running()?;
            if Selection::capture(&layout)? != selection {
                return Err(invalid("The public installation changed before handoff"));
            }
        }
        recovery.shutdown_requested = confirmed.replaces_daemon;
        floor::quiesce(
            state,
            job,
            &confirmed,
            terminal,
            |policy| Ok(context.apply(observe(policy)?.with_inspection(&inspection))),
            handoff,
            survivors,
            &mut guard,
        )?;
        if previous.is_some()
            && (!cfg!(target_os = "macos") || !parks_successor)
            && let Some(lease) = handoff.as_ref()
        {
            original_schema = Some(stopped_store_schema(root, &guard, lease)?);
        }
        let daemon = root.join("bin/cagentsd");
        #[cfg(target_os = "macos")]
        if standby.is_some() {
            survivors.authorize_standby_successor(&daemon, handoff.as_ref())?;
        } else {
            survivors.authorize_successor(&daemon, None, handoff.as_ref())?;
        }
        #[cfg(not(target_os = "macos"))]
        survivors.authorize_successor(&daemon, None, handoff.as_ref())?;
        confirmation::prepared(state, job)?;
        guard.close_remaining_prepared_windows(Duration::from_secs(45))?;
        set_phase(
            state,
            job,
            UpdatePhase::Installing,
            "Starting the installed application",
        )?;
        let timeout = crate::install_guard::daemon_start_timeout()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(standby) = standby.as_mut() {
            if confirmed.daemon.is_some() && handoff.is_none() {
                return Err(invalid(
                    "The replacement did not receive the background service lease",
                ));
            }
            let receipt = survivors.recovery_receipt();
            #[cfg(target_os = "macos")]
            let ready_plan = receipt
                .filter(|receipt| receipt.is_ready())
                .map(|receipt| {
                    super::ready_plan::record(
                        state,
                        job,
                        receipt,
                        root,
                        &selection,
                        &before,
                        &staged.identity.digest,
                        original_image.take().ok_or_else(|| {
                            invalid("The update lost its original build identity")
                        })?,
                    )
                })
                .transpose()?;
            // The Ready reservation gives the source a return path even if
            // the target changed after the source stopped.
            if stamp(root)? != before {
                return Err(invalid("The installed application changed before startup"));
            }
            startup_attempted = true;
            startup_owned = true;
            #[cfg(target_os = "linux")]
            if handoff.is_some() {
                linux_handoff::arm(
                    state,
                    job,
                    &daemon,
                    &recovery,
                    &guard,
                    Some(&before),
                    survivors,
                )?;
            }
            let activate = |standby: &mut crate::daemon::standby::Parked, job: &mut UpdateJob| {
                standby.activate(&daemon, handoff.as_ref(), receipt, timeout, || {
                    let _ = report_overdue_startup(state, job);
                })
            };
            let started = activate(standby, job);
            #[cfg(target_os = "macos")]
            let started = match started {
                Err(error)
                    if standby.exited_during_start(&error)
                        && ready_plan.as_ref().is_some_and(|plan| {
                            plan.unchanged().is_ok_and(|unchanged| unchanged)
                        })
                        && Selection::capture(&layout)
                            .is_ok_and(|current| current == selection)
                        && stamp(root).is_ok_and(|current| current == before)
                        && receipt.is_some_and(|receipt| {
                            receipt.can_retry_continuously(standby.pid()) == Ok(true)
                        }) =>
                {
                    tracing::warn!(%error, "retrying the exact installed successor before restoration began");
                    standby
                        .retry_exited(
                            &daemon,
                            before.daemon_inode(),
                            &guard,
                            selection.previous_link.as_deref(),
                        )
                        .and_then(|()| activate(standby, job))
                }
                outcome => outcome,
            };
            started.map_err(|error| {
                invalid(format!(
                    "The replacement background service did not confirm startup: {error}"
                ))
            })?;
            return confirm_daemon_ready(&daemon, Some(standby.pid()), timeout);
        }
        if stamp(root)? != before {
            return Err(invalid("The installed application changed before startup"));
        }
        let mut command = Command::new(&cli);
        command.args(["--json", "daemon", "start"]);
        crate::install_guard::sanitize_child_environment(&mut command);
        #[cfg(target_os = "linux")]
        if mark_workspace_candidate {
            command.env(crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV, &daemon);
        }
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        let output = StartupOutput::create(state)?;
        output.attach(&mut command)?;
        guard.inherit_for_install(&mut command)?;
        if let Some(handoff) = handoff.as_ref() {
            handoff.inherit(&mut command)?;
        }
        survivors.inherit_recovery(&mut command)?;
        startup_attempted = true;
        let started = wait_for_daemon_start(&mut command, timeout, state, job);
        startup_owned = started.as_ref().err().is_none_or(|failure| failure.spawned);
        // The worker's stderr is this job's log.
        let reason = output.record(&mut io::stderr().lock());
        // A post-spawn failure is never converted to success by readiness.
        // Its exact original command has settled, but its result remains error.
        if let Err(failure) = started {
            let successor_runs = crate::daemon::running_executable()
                .is_ok_and(|executable| executable == Some(root.join("bin/cagentsd")));
            return Err(startup_failure(
                &failure.error,
                reason.as_deref(),
                successor_runs,
            ));
        }
        // Wait through bounded restoration until the exact successor is
        // Ready, then prove this job's recovery inventory against it.
        confirm_daemon_ready(&root.join("bin/cagentsd"), None, timeout)
    })();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if result.is_err()
        && let Some(candidate) = standby.as_mut()
        && candidate.may_own_runtime()
    {
        let daemon = root.join("bin").join(DAEMON_BINARY);
        let timeout = crate::install_guard::daemon_start_timeout()?;
        // A missing acknowledgement can race a serving replacement. Only
        // its authenticated readiness or exact process exit resolves custody.
        if confirm_daemon_ready(&daemon, Some(candidate.pid()), timeout).is_ok() {
            result = Ok(());
        } else {
            #[cfg(target_os = "linux")]
            candidate.settle_failed_activation();
            if candidate.may_own_runtime()
                && let Err(error) = result
            {
                #[cfg(target_os = "macos")]
                {
                    guard.defer_reopening_to_recovery();
                    guard.set_recovery_restore_only();
                    if selection.previous_link.is_some() {
                        guard.leave_launch_fence_with_successor();
                    }
                    return Err(error);
                }
                #[cfg(target_os = "linux")]
                {
                    let pid = candidate.pid();
                    drop(standby);
                    survivors.finish_failed_window_handoff(handoff);
                    return windows::reopen_failed_successor(
                        state,
                        job,
                        root,
                        recovery.census.as_ref(),
                        guard,
                        error,
                        Some(pid),
                    );
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if result.is_err()
        && let Some(runtime) = handoff.as_ref()
        && let Some(standby) = standby.as_ref()
        && let Err(error) = ready_plan::select_completed_restore(
            &layout,
            state,
            job,
            &guard,
            runtime,
            standby.publication(),
            Some(standby.pid()),
        )
    {
        eprintln!("Could not finish the verified selection: {error}");
    }
    // No parked process should retain a launch-fence copy while closing an
    // unsuccessful transaction and reopening the old application.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    drop(standby);
    if result.is_ok() && parks_successor && selection.previous_link.is_some() {
        result = selected_candidate(&layout.prefix, root);
    } else if result.is_ok() {
        result = complete_selection(switch, &layout);
    }
    announce_primary_failure(&result);
    #[cfg(target_os = "macos")]
    if parks_successor && let Err(failure) = result {
        let previous = previous.as_ref().unwrap_or(&selection.current);
        if selected_candidate(&layout.prefix, previous).is_ok()
            && crate::daemon::running_executable()
                .is_ok_and(|exe| exe == Some(previous.join("bin/cagentsd")))
        {
            guard.set_fallback_executable(previous.join("bin/cagents-ui"));
        } else {
            guard.defer_reopening_to_recovery();
        }
        return Err(failure);
    }
    let mut restored_previous = false;
    if result.is_err()
        && recovery.shutdown_requested
        && let Some(previous) = previous.as_ref()
    {
        match rollback_stopped_candidate(
            &layout,
            &selection,
            previous,
            original_schema,
            startup_owned,
            &guard,
            handoff,
        ) {
            Ok(restored) => restored_previous = restored,
            Err(error) => {
                eprintln!("Installed candidate rollback failed: {error}");
                result = Err(invalid(format!(
                    "{} Recovery could not restore the previous installation: {error}",
                    result.unwrap_err()
                )));
            }
        }
    }
    // A failed command can have left a serving successor. Keep that writer's
    // matched UI; a proven-dead candidate instead restores the old matched set.
    let successor_owns_runtime = startup_attempted
        && !startup_owned
        && result.is_err()
        && crate::daemon::running_executable()
            .is_ok_and(|executable| executable == Some(root.join("bin/cagentsd")));
    let reopen = if restored_previous {
        previous.as_ref().unwrap().clone()
    } else if result.is_ok() || successor_owns_runtime || startup_owned {
        root.to_owned()
    } else {
        previous.unwrap_or_else(|| root.to_owned())
    };
    // Any reopen, including the guard's own after a failed recovery, uses
    // the UI matched to the daemon chosen above, never this worker's own.
    guard.set_fallback_executable(reopen.join("bin/cagents-ui"));
    let recovery_result = finish_handoff(
        installation,
        state,
        job,
        &mut result,
        handoff,
        &recovery,
        survivors,
        &guard,
    );
    #[cfg(target_os = "linux")]
    let recovery_result = match recovery_result {
        Err(error)
            if windows::successor_may_hold_launch_fence(
                &layout.prefix,
                root,
                startup_owned && (recovery.shutdown_requested || confirmed.daemon.is_none()),
                crate::daemon::running_executable()
                    .ok()
                    .flatten()
                    .as_deref(),
            ) =>
        {
            survivors.finish_failed_window_handoff(handoff);
            return windows::reopen_failed_successor(
                state,
                job,
                root,
                recovery.census.as_ref(),
                guard,
                error,
                None,
            );
        }
        result => result,
    };
    let recording_error = recording_error_before_reopen(recovery_result)?;
    let reopened = guard
        .relaunch_closed_windows(&reopen.join("bin/cagents-ui"))
        .map_err(UpdateError::from);
    let handoff_kind = recording_error.map_or_else(
        || {
            verify_reopened_service(
                &recovery,
                state,
                root,
                job,
                result.is_ok().then_some(survivors),
                reopened.is_ok(),
            )
        },
        Err,
    );
    finish_reopening_windows(state, job, result, handoff_kind, reopened)
}

/// Store maintenance receives the reservation intentionally; status probes
/// never do. This keeps conversion and the following startup in one handoff.
fn candidate_maintenance(
    root: &Path,
    arguments: &[&str],
    guard: &crate::instance::UiUpdateGuard,
    handoff: &crate::daemon::lease_handoff::LeaseHandoff,
) -> Result<File, UpdateError> {
    let mut command = Command::new(root.join("bin/cagents"));
    command.args(arguments);
    crate::install_guard::sanitize_child_environment(&mut command);
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    guard.inherit_for_install(&mut command)?;
    handoff.inherit(&mut command)?;
    bounded_command(
        &mut command,
        "Preparing background service recovery",
        SMALL_ASSET_LIMIT,
        Duration::from_secs(30),
        &CancellationToken::new(),
    )
}

fn stopped_store_schema(
    root: &Path,
    guard: &crate::instance::UiUpdateGuard,
    handoff: &crate::daemon::lease_handoff::LeaseHandoff,
) -> Result<u32, UpdateError> {
    let mut output = candidate_maintenance(root, &["daemon", "store-schema"], guard, handoff)?;
    let mut schema = String::new();
    output.read_to_string(&mut schema)?;
    let schema = schema.trim();
    // Match installer rollback when the source had no shared-model store.
    if schema.is_empty() {
        Ok(22)
    } else {
        schema
            .parse()
            .map_err(|_| invalid("The stopped terminal store schema is unreadable"))
    }
}

fn rollback_stopped_candidate(
    candidate: &InstallLayout,
    selection: &Selection,
    previous: &Path,
    schema: Option<u32>,
    startup_spawned: bool,
    guard: &crate::instance::UiUpdateGuard,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
) -> Result<bool, UpdateError> {
    let paths =
        crate::daemon::RuntimePaths::discover().map_err(|error| invalid(error.to_string()))?;
    if crate::daemon::daemon_process_alive_at(&paths).map_err(|error| invalid(error.to_string()))? {
        return Ok(false);
    }
    let current = candidate.prefix.join("current");
    let selected = current.canonicalize()?;
    let link = fs::read_link(current)?;
    let expected = if let Some(previous) = &selection.previous_link {
        (selected == selection.current && link == *previous)
            || (selected == candidate.version_root && link == candidate.link()?)
    } else {
        selected == selection.current
    };
    if !expected {
        return Err(invalid("The selected installation changed during recovery"));
    }
    selected_candidate(&candidate.prefix, &selected)?;
    if handoff.is_none() {
        *handoff = crate::daemon::lease_handoff::LeaseHandoff::try_acquire(&paths)
            .map_err(|error| invalid(error.to_string()))?;
    }
    let Some(lease) = handoff.as_ref() else {
        return Ok(false);
    };
    if crate::daemon::daemon_process_alive_at(&paths).map_err(|error| invalid(error.to_string()))? {
        return Ok(false);
    }
    if recovery::checkpoint_status()?
        .is_some_and(|s| s.phase != crate::upgrade::handoff::Phase::Ready)
    {
        return Err(invalid(
            "The checkpoint requires capable-target recovery; the candidate and current pointer were retained. No previous executable was restarted.",
        ));
    }
    if startup_spawned {
        let schema = schema.ok_or_else(|| invalid("The previous store schema was not captured"))?;
        candidate_maintenance(
            &candidate.version_root,
            &["daemon", "downgrade-store", &schema.to_string()],
            guard,
            lease,
        )?;
    }
    if selected != previous {
        restore_current(&candidate.prefix, &selected, previous)?;
    }
    Ok(true)
}

pub(super) fn selected_candidate(prefix: &Path, candidate: &Path) -> Result<(), UpdateError> {
    let current = prefix.join("current");
    if current.canonicalize()? != candidate
        || !fs::symlink_metadata(&current)?.file_type().is_symlink()
    {
        return Err(invalid("The selected installation changed during recovery"));
    }
    Ok(())
}

pub(super) fn restore_current(
    prefix: &Path,
    candidate: &Path,
    previous: &Path,
) -> Result<(), UpdateError> {
    selected_candidate(prefix, candidate)?;
    let _lock = crate::install_guard::leave_current(prefix, previous)?;
    let current = prefix.join("current");
    // Both roots came from the authenticated installation layout. Keep a new
    // relative link beside current, then replace it atomically under the fence.
    let previous = previous
        .strip_prefix(prefix)
        .map_err(|_| invalid("The previous version belongs to another installation"))?;
    let temporary = prefix.join(format!(".rollback-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(previous, &temporary)?;
    let replaced = fs::rename(&temporary, &current);
    if replaced.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    replaced?;
    if let Some(dirs) = directories::BaseDirs::new() {
        let remove_editor = candidate.join("bin/ceditor").is_file()
            && !prefix.join(previous).join("bin/ceditor").is_file();
        if remove_editor {
            restore_editor_launchers(prefix, dirs.home_dir(), dirs.data_dir());
        }
        #[cfg(target_os = "linux")]
        if !remove_editor && owns_editor_desktop(prefix, dirs.data_dir()) {
            refresh_editor_mime_database(dirs.data_dir());
        }
    }
    Ok(())
}

const EDITOR_DESKTOP: &str = "applications/io.github.cagents.ceditor.desktop";
const EDITOR_ASSETS: &[&str] = &[
    EDITOR_DESKTOP,
    "icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg",
];
/// Where the installer's link for `member` leads: to the version's own, or to
/// the one the background service keeps beside the versions.
fn editor_targets(prefix: &Path, member: &str) -> [PathBuf; 2] {
    let file = Path::new(member).file_name().unwrap_or_default();
    [
        prefix.join("current/share").join(member),
        prefix.join("entries").join(file),
    ]
}

const STANDALONE_EDITOR_LINK: &str = "../lib/ceditor/current/bin/ceditor";
const EDITOR_LAUNCHER_MARKER: &str = "# cagents managed ceditor launcher v1";

fn owned_link_to(link: &Path, target: &Path) -> bool {
    fs::symlink_metadata(link)
        .is_ok_and(|meta| meta.is_symlink() && meta.uid() == unsafe { libc::geteuid() })
        && fs::read_link(link).ok().as_deref() == Some(target)
}

fn replace_owned_editor_link(link: &Path, previous: &Path, target: &Path) -> io::Result<()> {
    let temporary = link.with_file_name(format!(".ceditor-link-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &temporary)?;
    let replaced = if owned_link_to(link, previous) {
        fs::rename(&temporary, link)
    } else {
        Ok(())
    };
    let _ = fs::remove_file(&temporary);
    replaced
}

#[cfg(target_os = "linux")]
pub(super) fn publish_local_editor_launchers(candidate: &InstallLayout) -> Result<(), UpdateError> {
    let binary = candidate.version_root.join("bin/ceditor");
    if !entry_exists(&binary)? {
        return Ok(());
    }
    if program_metadata(&candidate.version_root.join("bin"), "ceditor")?.mode() & 0o100 == 0 {
        return Err(invalid("Installed bin/ceditor must be executable"));
    }
    for member in EDITOR_ASSETS {
        let path = candidate.version_root.join("share").join(member);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file()
            || metadata.uid() != crate::daemon::current_uid()
            || metadata.mode() & 0o022 != 0
        {
            return Err(invalid(format!(
                "Unsafe staged Ceditor asset {}",
                path.display()
            )));
        }
    }
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| invalid("Cannot locate the Ceditor launcher directories"))?;
    let launcher = candidate.prefix.join(".ceditor-launcher");
    prepare_editor_router(&launcher)?;
    let home = dirs.home_dir();
    let public = home.join(".local/bin/ceditor");
    let standalone = Path::new(STANDALONE_EDITOR_LINK);
    if owned_link_to(&public, standalone)
        && !home
            .join(".local/lib/ceditor/current/.prefer-source")
            .is_file()
    {
        replace_owned_editor_link(&public, standalone, &launcher)?;
    } else {
        publish_editor_link(&public, &launcher)?;
    }
    for member in EDITOR_ASSETS {
        let path = dirs.data_dir().join(member);
        let target = candidate.prefix.join("current/share").join(member);
        if *member == EDITOR_DESKTOP && owned_link_to(&path, &target) {
            replace_owned_editor_link(&path, &target, &target)?;
        } else {
            publish_editor_link(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn refresh_selected_editor_mime_database(candidate: &InstallLayout) {
    let Some(dirs) = directories::BaseDirs::new() else {
        return;
    };
    let data = dirs.data_dir();
    let still_selected = || {
        selected_candidate(&candidate.prefix, &candidate.version_root).is_ok()
            && candidate.version_root.join("bin/ceditor").is_file()
            && owns_editor_desktop(&candidate.prefix, data)
    };
    if !still_selected() {
        return;
    }
    refresh_editor_mime_database(data);
    if !still_selected() {
        // A superseding selection may have refreshed its cache before this
        // scan wrote out the previous entries. Refresh the actual entries once.
        refresh_editor_mime_database(data);
    }
}

#[cfg(target_os = "linux")]
fn owns_editor_desktop(prefix: &Path, data: &Path) -> bool {
    let desktop = data.join(EDITOR_DESKTOP);
    let targets = editor_targets(prefix, EDITOR_DESKTOP);
    // An earlier installer can have used an alias for this prefix.
    targets.iter().any(|target| owned_link_to(&desktop, target))
        || (fs::symlink_metadata(&desktop)
            .is_ok_and(|meta| meta.is_symlink() && meta.uid() == crate::daemon::current_uid())
            && desktop.canonicalize().is_ok_and(|resolved| {
                targets
                    .iter()
                    .any(|target| target.canonicalize().is_ok_and(|path| path == resolved))
            }))
}

fn refresh_editor_mime_database(
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] data: &Path,
) {
    #[cfg(target_os = "linux")]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Some(executable) = std::env::split_paths(&path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join("update-desktop-database"))
            .find(|candidate| {
                fs::metadata(candidate)
                    .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
            })
        else {
            return;
        };
        let mut command = Command::new(executable);
        crate::install_guard::sanitize_child_environment(&mut command);
        command.arg(data.join("applications"));
        if let Err(error) = bounded_command(
            &mut command,
            "refreshing Ceditor file associations",
            64 * 1024,
            Duration::from_secs(5),
            &CancellationToken::new(),
        ) {
            tracing::warn!(%error, "Could not refresh Ceditor file associations");
        }
    }
}

#[cfg(target_os = "linux")]
fn publish_editor_link(link: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(link.parent().unwrap())?;
    match std::os::unix::fs::symlink(target, link) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn prepare_editor_router(launcher: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fn revision(content: &str) -> Option<u32> {
        let mut lines = content.lines();
        (lines.nth(1)? == EDITOR_LAUNCHER_MARKER).then(|| {
            lines
                .next()
                .and_then(|line| line.strip_prefix("# cagents ceditor launcher revision "))
                .and_then(|version| version.parse().ok())
                .unwrap_or(1)
        })
    }

    // The standalone installer and the local updater use the same router.
    // The surrounding installer is embedded as data and is never executed here.
    let script = include_str!("../../install.sh")
        .split_once("<<'CAGENTS_CEDITOR_LAUNCHER'\n")
        .and_then(|(_, rest)| rest.split_once("\nCAGENTS_CEDITOR_LAUNCHER\n"))
        .map(|(script, _)| script)
        .ok_or_else(|| io::Error::other("the Ceditor launcher template is missing"))?;
    let version = revision(script)
        .ok_or_else(|| io::Error::other("the Ceditor launcher template has no revision"))?;
    let existing = match fs::symlink_metadata(launcher) {
        Ok(metadata) => {
            let current = editor_marker(launcher)
                .and_then(|content| revision(&content))
                .filter(|_| metadata.mode() & 0o100 != 0)
                .ok_or_else(|| {
                    io::Error::other("an unrelated file occupies the Ceditor launcher")
                })?;
            if current >= version {
                return Ok(());
            }
            Some(binary_stamp(&metadata))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut pending = tempfile::NamedTempFile::new_in(launcher.parent().unwrap())?;
    pending.write_all(script.as_bytes())?;
    pending.write_all(b"\n")?;
    pending
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    pending.as_file().sync_all()?;
    if let Some(existing) = existing {
        if binary_stamp(&fs::symlink_metadata(launcher)?) != existing {
            return Err(io::Error::other(
                "the Ceditor launcher changed during publication",
            ));
        }
        pending.persist(launcher).map_err(|error| error.error)?;
    } else {
        pending
            .persist_noclobber(launcher)
            .map_err(|error| error.error)?;
    }
    Ok(())
}

/// Returning to a release without Ceditor retires its managed links and
/// restores a valid standalone command.
fn restore_editor_launchers(prefix: &Path, home: &Path, data: &Path) {
    fn remove_link(link: &Path, target: &Path) -> bool {
        if !owned_link_to(link, target) {
            return false;
        }
        match fs::remove_file(link) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "Could not remove the obsolete Ceditor link at {}: {error}",
                    link.display()
                );
                false
            }
        }
    }

    fn restore_source_link(link: &Path, launcher: &Path, source: &Path) -> io::Result<()> {
        let relative = Path::new(STANDALONE_EDITOR_LINK);
        let parent = link
            .parent()
            .ok_or_else(|| io::Error::other("the editor command has no parent directory"))?;
        if parent.join(relative).canonicalize()? != source.canonicalize()? {
            return Err(io::Error::other(
                "the source link points to a different installation",
            ));
        }
        replace_owned_editor_link(link, launcher, relative)
    }

    for member in EDITOR_ASSETS {
        let path = data.join(member);
        let removed = editor_targets(prefix, member)
            .iter()
            .any(|target| remove_link(&path, target));
        if removed && *member == EDITOR_DESKTOP {
            refresh_editor_mime_database(data);
        }
    }

    let launcher = prefix.join(".ceditor-launcher");
    let public = home.join(".local/bin/ceditor");
    let source = home.join(".local/lib/ceditor/current/bin/ceditor");
    if !editor_marker(&launcher)
        .is_some_and(|content| content.lines().nth(1) == Some(EDITOR_LAUNCHER_MARKER))
    {
        return;
    }
    if owned_link_to(&public, &launcher)
        && fs::metadata(&source).is_ok_and(|meta| {
            meta.is_file()
                && meta.mode() & 0o111 != 0
                && meta.mode() & 0o022 == 0
                && crate::install_guard::trusted_executable_owner(meta.uid())
        })
        && editor_marker(&source.with_file_name(".ceditor-companions"))
            .is_some_and(|content| content == "ceditor companions v1\n")
    {
        if let Err(error) = restore_source_link(&public, &launcher, &source) {
            eprintln!(
                "Could not restore the original Ceditor link at {}: {error}",
                public.display()
            );
            return;
        }
    } else {
        remove_link(&public, &launcher);
    }
    if fs::read_link(&public).ok().as_deref() != Some(launcher.as_path())
        && let Err(error) = fs::remove_file(&launcher)
    {
        eprintln!(
            "Could not remove the obsolete Ceditor launcher at {}: {error}",
            launcher.display()
        );
    }
}

fn editor_marker(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || !crate::install_guard::trusted_executable_owner(metadata.uid())
        || metadata.mode() & 0o022 != 0
    {
        return None;
    }
    let mut content = String::new();
    file.take(256).read_to_string(&mut content).ok()?;
    Some(content)
}

/// Older workers may restore the old version after this installer returns.
/// Have a detached command wait once for that worker's lease to be released.
/// The waiting process carries no launch fence, installer assets or daemon lease.
pub fn settle_editor_install(
    previous: &Path,
    completed_job: Option<&str>,
) -> Result<(), UpdateError> {
    let executable = crate::process::current_executable()?;
    let candidate = locate(&executable)?;
    let previous = locate(&previous.join("bin/cagents"))?;
    if previous.prefix != candidate.prefix
        || previous.version_root == candidate.version_root
        || previous.version_root.join("bin/ceditor").is_file()
        || !candidate.version_root.join("bin/ceditor").is_file()
    {
        return Err(invalid(
            "The editor installation changed while settling the update",
        ));
    }
    let state = state_dir(&candidate.prefix)?;
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("lock"))?;
    validate_lock(&lock)?;
    if let Some(job) = completed_job {
        let _worker = crate::instance::owned_file_lock(lock, libc::LOCK_SH | libc::LOCK_NB)?;
        return settle_editor_rollback(&state, &candidate, &previous, job);
    }

    crate::instance::validate_install_guard()?;
    selected_candidate(&candidate.prefix, &candidate.version_root)?;
    let job = editor_update_job(&state)?;
    if job.phase != UpdatePhase::Installing
        || job.version != candidate.version
        || uuid::Uuid::parse_str(&job.id)
            .ok()
            .is_none_or(|id| id.to_string() != job.id)
        || std::env::var_os(recovery::CENSUS_ENV).as_deref()
            != Some(recovery::census_path(&state, &job.id).as_os_str())
    {
        return Err(invalid(
            "The editor installation does not match the running update job",
        ));
    }
    let log = OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join(format!("{}.log", job.id)))?;
    let metadata = log.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(invalid("unsafe updater log"));
    }
    let mut child = after_update_lock(&lock)
        .arg(executable)
        .arg("settle-editor-install")
        .arg(previous.version_root)
        .args(["--job", &job.id])
        .stderr(Stdio::from(log))
        .spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn after_update_lock(lock: &File) -> Command {
    let fd = lock.as_raw_fd();
    let mut command = Command::new("flock");
    command
        .args(["--shared", "--no-fork"])
        .arg(format!("/proc/self/fd/{fd}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::install_guard::sanitize_child_environment(&mut command);
    // SAFETY: both operations are scalar syscalls in the child before exec,
    // and only the exact updater lock file is unsealed below.
    unsafe {
        command.pre_exec(|| {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    candidate::inherit(&mut command, fd);
    command
}

fn editor_update_job(state: &Path) -> Result<UpdateJob, UpdateError> {
    Ok(serde_json::from_slice(&read_private(
        &state.join("status.json"),
        JOB_STATE_LIMIT,
    )?)?)
}

fn settle_editor_rollback(
    state: &Path,
    candidate: &InstallLayout,
    previous: &InstallLayout,
    job_id: &str,
) -> Result<(), UpdateError> {
    let job = editor_update_job(state)?;
    if job.id != job_id
        || job.version != candidate.version
        || !matches!(job.phase, UpdatePhase::Installing | UpdatePhase::Failed)
    {
        return Ok(());
    }
    // A window or daemon starting after rollback can briefly hold this fence.
    // Wait for it, then recheck current while excluding installation changes.
    let (launch_fence, _) = crate::instance::update_recovery_fences()?;
    let _guard = crate::instance::owned_lock(&launch_fence, libc::LOCK_EX)?;
    if selected_candidate(&candidate.prefix, &previous.version_root).is_ok()
        && let Some(dirs) = directories::BaseDirs::new()
    {
        restore_editor_launchers(&candidate.prefix, dirs.home_dir(), dirs.data_dir());
    }
    Ok(())
}

/// Listening is not proof that startup restored the reviewed panes. Recovery
/// deliberately serves inspection while ordinary conversation requests fail.
pub(super) fn confirm_daemon_ready(
    expected: &Path,
    pid: Option<u32>,
    timeout: Duration,
) -> Result<(), UpdateError> {
    confirm_daemon_ready_matching(expected, pid, None, timeout).map(|_| ())
}

pub(super) fn confirm_window_retry_daemon_ready(
    candidate: &Path,
    retained: Option<&crate::model::HostSessionProof>,
    timeout: Duration,
) -> Result<crate::model::HostSessionProof, UpdateError> {
    confirm_daemon_ready_matching(candidate, None, retained, timeout)
}

fn confirm_daemon_ready_matching(
    expected: &Path,
    pid: Option<u32>,
    retained: Option<&crate::model::HostSessionProof>,
    timeout: Duration,
) -> Result<crate::model::HostSessionProof, UpdateError> {
    let socket = crate::daemon::RuntimePaths::discover()
        .map_err(|error| invalid(error.to_string()))?
        .socket;
    confirm_daemon_ready_at(&socket, expected, pid, retained, Instant::now() + timeout)
}

fn confirm_daemon_ready_at(
    socket: &Path,
    expected: &Path,
    pid: Option<u32>,
    retained: Option<&crate::model::HostSessionProof>,
    deadline: Instant,
) -> Result<crate::model::HostSessionProof, UpdateError> {
    let (proof, state) = confirm_daemon_startup_at(socket, expected, pid, retained, deadline)?;
    if let crate::terminal_ipc::StartupState::Retained { detail } = state {
        return Err(retained_startup_error(&detail));
    }
    Ok(proof)
}

pub(super) fn retained_startup_error(detail: &str) -> UpdateError {
    invalid(format!(
        "The update could not restore all panes: {detail}. {STARTUP_GUIDANCE}"
    ))
}

const STARTUP_GUIDANCE: &str =
    "Existing work and recovery records were kept. Check cagents daemon status before retrying";

fn confirm_daemon_startup_at(
    socket: &Path,
    expected: &Path,
    pid: Option<u32>,
    retained: Option<&crate::model::HostSessionProof>,
    deadline: Instant,
) -> Result<
    (
        crate::model::HostSessionProof,
        crate::terminal_ipc::StartupState,
    ),
    UpdateError,
> {
    use crate::{control::ControlClient, terminal_ipc::StartupState};
    let guidance = STARTUP_GUIDANCE;
    let communication = |error: &dyn std::fmt::Display| {
        invalid(format!(
            "Could not confirm restored panes: {error}. {guidance}"
        ))
    };
    // Every request shares the one deadline, so it can expire inside any of
    // them. That is still a timeout, not a communication failure.
    let timed_out = |restoring: bool| {
        invalid(if restoring {
            format!(
                "Timed out confirming restored panes: the background service is still restoring saved panes. {guidance}"
            )
        } else {
            format!("Timed out confirming restored panes. {guidance}")
        })
    };
    let failed = |error: &crate::control::ControlError, restoring: bool| {
        if crate::control::is_timeout_error(error) {
            timed_out(restoring)
        } else {
            communication(error)
        }
    };
    let stream = crate::control::connect_control_socket(
        socket,
        deadline.saturating_duration_since(Instant::now()),
    )
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut {
            timed_out(false)
        } else {
            communication(&error)
        }
    })?;
    let peer = source::Peer::observe(&stream, socket).map_err(|error| communication(&error))?;
    let mut client = ControlClient::from_stream_with_deadline(stream, deadline)
        .map_err(|error| failed(&error, false))?;
    let ownership = |proof: &crate::model::HostSessionProof| {
        let unavailable = || invalid("the confirmed background service changed or is unavailable");
        peer.verify(proof).map_err(|_| unavailable())?;
        if pid.is_some_and(|pid| pid != peer.pid())
            || (retained != Some(proof)
                && peer.executable().map_err(|_| unavailable())? != expected)
        {
            return Err(invalid("the confirmed background service changed"));
        }
        Ok(())
    };
    let mut restoring = false;
    loop {
        if Instant::now() >= deadline {
            return Err(timed_out(restoring));
        }
        ownership(client.proof()).map_err(|error: UpdateError| communication(&error))?;
        let state = client
            .startup_state_with_deadline(deadline)
            .map_err(|error| failed(&error, restoring))?;
        ownership(client.proof()).map_err(|error: UpdateError| communication(&error))?;
        match state {
            StartupState::Ready | StartupState::Retained { .. } => {
                return Ok((client.proof().clone(), state));
            }
            StartupState::Restoring { .. } => {
                restoring = true;
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(100)));
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn confirm_successor_startup(
    expected: &Path,
    pid: u32,
    timeout: Duration,
) -> Result<
    (
        crate::model::HostSessionProof,
        crate::terminal_ipc::StartupState,
    ),
    UpdateError,
> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    confirm_daemon_startup_at(&socket, expected, Some(pid), None, Instant::now() + timeout)
}

/// A compatible protocol is not proof that the daemon already runs the
/// selected executable. Replacing an older installed build still needs its
/// exact impact, consent and ordinary checkpoint; never use the candidate's
/// compatible-handshake fallback to turn a failed inspection into UI-only.
fn observe_installed_source(
    layout: &InstallLayout,
    root: &Path,
    staged: &candidate::Staged,
    policy: impact::Policy,
) -> Result<impact::Preview, UpdateError> {
    let source = source::inspect_installed_identity()?;
    let owner = installed_daemon_owner(layout)?;
    let executable = owner
        .as_ref()
        .map(|owner| owner.version_root.join("bin/cagentsd"));
    source.verify_owner(executable.as_deref())?;
    let older_compatible = source.proof.is_some()
        && source.protocol == staged.identity.protocol
        && owner
            .as_ref()
            .is_some_and(|owner| owner.version_root != root);
    if !older_compatible {
        return staged.preview(policy);
    }
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let mut client =
        source::Client::connect(&socket).map_err(|error| invalid(error.to_string()))?;
    if Some(client.proof()) != source.proof.as_ref() || client.protocol() != source.protocol {
        return Err(invalid(
            "The installed source changed before update inspection",
        ));
    }
    let daemon = client.upgrade_impact(policy)?;
    let running_commands = client.running_commands(&daemon);
    if Some(&daemon.capability.proof) != source.proof.as_ref() {
        return Err(invalid(
            "Update impact belongs to a different installed source",
        ));
    }
    // Inspection may take longer than entry routing's short observation TTL.
    // Reauthenticate a fresh observation instead of extending that old grant.
    let after = source::inspect_installed_identity()?;
    let after_owner = installed_daemon_owner(layout)?;
    let after_executable = after_owner
        .as_ref()
        .map(|owner| owner.version_root.join("bin/cagentsd"));
    after.verify_owner(after_executable.as_deref())?;
    source.verify_same_owner(&after)?;
    if after.protocol != source.protocol
        || after.proof != source.proof
        || after_executable != executable
    {
        return Err(invalid(
            "The installed source changed while inspecting update impact",
        ));
    }
    Ok(impact::Preview {
        from_version: String::new(),
        windows: 0,
        stopped: Vec::new(),
        stopped_windows: Vec::new(),
        labels: super::source_inspection::ReviewInventory {
            running_commands,
            ..Default::default()
        },
        editors: crate::install_guard::editor_companions(),
        candidate: staged.identity.clone(),
        replaces_daemon: true,
        daemon: Some(daemon),
    })
}

// Keep the production observer private while its owning parent tests exercise
// actual installed executable routing and transport failure behavior.
#[cfg(test)]
pub(super) fn observe_installed_source_for_test(
    layout: &InstallLayout,
    root: &Path,
    staged: &candidate::Staged,
    policy: impact::Policy,
) -> Result<impact::Preview, UpdateError> {
    observe_installed_source(layout, root, staged, policy)
}

const WAITING_FOR_STARTUP: &str = "Restoring chats and terminals is taking longer. Saved windows will reopen after terminal startup settles.";

fn wait_for_daemon_start(
    command: &mut Command,
    timeout: Duration,
    state: &Path,
    job: &mut UpdateJob,
) -> Result<(), crate::install_guard::DaemonStartError> {
    crate::install_guard::wait_daemon_start_with_progress(command, timeout, || {
        report_overdue_startup(state, job)
    })
}

pub(super) fn report_overdue_startup(state: &Path, job: &mut UpdateJob) -> io::Result<()> {
    let persisted = set_phase(state, job, UpdatePhase::Installing, WAITING_FOR_STARTUP)
        .map_err(|error| io::Error::other(error.to_string()));
    // The captured stderr remains useful even if the status file cannot update.
    let logged = writeln!(io::stderr().lock(), "{WAITING_FOR_STARTUP}");
    persisted.and(logged)
}

/// Bound on each captured stream: a `daemon start` envelope is well under a
/// kilobyte, and a listing of unattached conversations stays far below this.
const STARTUP_OUTPUT_LIMIT: u64 = 16 * 1024;
/// Bound on the reason quoted in the job's one-line status message.
const STARTUP_REASON_LIMIT: usize = 400;

/// The startup command's JSON envelope and diagnostics. Unlinked files rather
/// than pipes: a descendant that inherited a pipe could hold it open after the
/// command exits, and this coordinator must return through its fences once the
/// command itself has been waited.
pub(super) struct StartupOutput {
    stdout: File,
    stderr: File,
}

impl StartupOutput {
    pub(super) fn create(state: &Path) -> io::Result<Self> {
        Ok(Self {
            stdout: tempfile::tempfile_in(state)?,
            stderr: tempfile::tempfile_in(state)?,
        })
    }

    pub(super) fn attach(&self, command: &mut Command) -> io::Result<()> {
        command
            .stdout(self.stdout.try_clone()?)
            .stderr(self.stderr.try_clone()?);
        Ok(())
    }

    /// Copies both streams, bounded, into `log` and returns the command's own
    /// account of a failure: its JSON error message, else its last stderr line.
    pub(super) fn record(self, log: &mut impl Write) -> Option<String> {
        let stdout = bounded_text(self.stdout);
        let stderr = bounded_text(self.stderr);
        for (name, text) in [("stdout", &stdout), ("stderr", &stderr)] {
            if !text.trim().is_empty() {
                // The log is diagnostic; failing to write it must not mask the result.
                let _ = writeln!(log, "Startup command {name}:\n{}", text.trim_end());
            }
        }
        failure_reason(&stderr)
    }
}

fn bounded_text(mut file: File) -> String {
    let mut bytes = Vec::new();
    let read = file.seek(SeekFrom::Start(0)).and_then(|_| {
        (&mut file)
            .take(STARTUP_OUTPUT_LIMIT + 1)
            .read_to_end(&mut bytes)
    });
    if let Err(error) = read {
        return format!("[could not read captured output: {error}]");
    }
    let truncated = bytes.len() as u64 > STARTUP_OUTPUT_LIMIT;
    bytes.truncate(STARTUP_OUTPUT_LIMIT as usize);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str(&format!("\n[truncated after {STARTUP_OUTPUT_LIMIT} bytes]"));
    }
    text
}

fn failure_reason(stderr: &str) -> Option<String> {
    let envelope = stderr.lines().rev().find_map(|line| {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        (value["ok"] == false)
            .then(|| value["error"]["message"].as_str().map(str::to_owned))
            .flatten()
    });
    let reason = envelope.or_else(|| {
        stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("[truncated after"))
            .map(|line| line.strip_prefix("cagents: ").unwrap_or(line).to_owned())
    })?;
    let mut reason: String = reason
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if let Some((index, _)) = reason.char_indices().nth(STARTUP_REASON_LIMIT) {
        reason.truncate(index);
        reason.push('…');
    }
    Some(reason)
}

/// Readiness never turns a failed startup command into success, but when the
/// installed daemon owns the runtime anyway the user must not be told that the
/// update did not take effect.
pub(super) fn startup_failure(
    error: &io::Error,
    reason: Option<&str>,
    successor_runs: bool,
) -> UpdateError {
    fn sentence(text: &str) -> String {
        let text = text.trim_end();
        if text.ends_with(['.', '!', '?', '…']) {
            text.to_owned()
        } else {
            format!("{text}.")
        }
    }
    let mut parts = Vec::new();
    if successor_runs {
        parts.push(
            "The installed version's background service is running, but its startup command did not confirm it."
                .to_owned(),
        );
    }
    parts.push(sentence(&error.to_string()));
    if let Some(reason) = reason {
        parts.push(sentence(&format!("It reported: {reason}")));
    }
    if !parts
        .iter()
        .any(|part| part.contains("cagents daemon status"))
    {
        parts.push("Check cagents daemon status before retrying the update.".to_owned());
    }
    invalid(parts.join(" "))
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn a_substituted_ui_is_refused_before_the_native_probe() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for &binary in CORE_PROGRAMS {
            fs::write(bin.join(binary), b"verified").unwrap();
        }
        let verified = stamp(root.path()).unwrap();
        assert!(verified.open_ui(root.path()).is_ok());
        fs::rename(bin.join(UI_BINARY), bin.join("original")).unwrap();
        fs::write(bin.join(UI_BINARY), b"replacement").unwrap();
        assert!(verified.open_ui(root.path()).is_err());
    }

    #[test]
    fn a_build_without_a_window_is_stamped_by_its_own_programs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("0.2.21-0123456789ab-base");
        fs::create_dir_all(root.join("bin")).unwrap();
        for &binary in BASE_PROGRAMS {
            fs::write(root.join("bin").join(binary), binary).unwrap();
        }
        let verified = stamp(&root).unwrap();
        assert!(verified == core_stamp(&root).unwrap());
        let service = fs::metadata(root.join("bin").join(DAEMON_BINARY)).unwrap();
        assert_eq!(verified.daemon_inode(), (service.dev(), service.ino()));
        assert!(verified.open_ui(&root).is_err());
        fs::write(root.join("bin").join(UI_BINARY), "from elsewhere").unwrap();
        assert!(verified.open_ui(&root).is_err());
        // The same name without a hash is a version somebody made up.
        assert_eq!(core_programs(Path::new("0.2.21-base")), CORE_PROGRAMS);
    }

    #[test]
    fn local_staged_selection_is_bound_to_the_public_source_until_it_commits() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path().canonicalize().unwrap();
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        for version in ["source", "candidate", "other"] {
            let bin = prefix.join("versions").join(version).join("bin");
            fs::create_dir_all(&bin).unwrap();
            for &binary in CORE_PROGRAMS {
                fs::write(bin.join(binary), "").unwrap();
            }
        }
        let current = prefix.join("current");
        symlink("versions/source", &current).unwrap();
        let candidate = locate(&prefix.join("versions/candidate/bin/cagents")).unwrap();
        assert!(Selection::capture(&candidate).is_err());

        let marker = candidate.version_root.join(LOCAL_STAGE_MARKER);
        private_create(&marker)
            .unwrap()
            .write_all(b"source\n")
            .unwrap();
        let selection = Selection::capture(&candidate).unwrap();
        drop(selection.prepare(&candidate).unwrap());
        assert_eq!(
            fs::read_link(&current).unwrap(),
            Path::new("versions/source")
        );
        assert!(marker.is_file());

        let switch = selection.prepare(&candidate).unwrap();
        fs::remove_file(&current).unwrap();
        symlink("versions/other", &current).unwrap();
        assert!(complete_selection(switch, &candidate).is_err());
        assert!(Selection::capture(&candidate).is_err());
        assert_eq!(
            fs::read_link(&current).unwrap(),
            Path::new("versions/other")
        );
        assert!(marker.is_file());

        fs::remove_file(&current).unwrap();
        symlink("versions/source", &current).unwrap();
        complete_selection(selection.prepare(&candidate).unwrap(), &candidate).unwrap();
        assert_eq!(
            fs::read_link(&current).unwrap(),
            Path::new("versions/candidate")
        );
        assert!(!marker.exists());
        assert!(
            Selection::capture(&candidate)
                .unwrap()
                .previous_link
                .is_none()
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn verified_local_selection_publishes_and_rolls_back_ceditor() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const FIXTURE: &str = "CAGENTS_LOCAL_EDITOR_SELECTION_FIXTURE";
        let Some(scenario) = std::env::var_os(FIXTURE) else {
            for scenario in [
                "absent",
                "standalone",
                "preferred",
                "interrupted",
                "retained",
                "foreign",
            ] {
                let root = tempfile::tempdir().unwrap();
                let tools = root.path().join("tools");
                fs::create_dir(&tools).unwrap();
                // Keep the executable's writer out of this test process so
                // another test's fork cannot inherit a writable descriptor.
                let output = Command::new("/bin/sh")
                    .args([
                        "-c",
                        r#"umask 077; printf '%s' "$2" > "$1" && /bin/chmod 700 "$1""#,
                        "write-refresh-fixture",
                    ])
                    .arg(tools.join("update-desktop-database"))
                    .arg(
                        r#"#!/bin/sh
[ "$#" -eq 1 ] && [ "$1" = "$XDG_DATA_HOME/applications" ] || exit 64
desktop=$1/io.github.cagents.ceditor.desktop
cache=$(
    printf '%s\n' '[MIME Cache]'
    if [ -f "$desktop" ]; then
        while IFS= read -r line; do
            case "$line" in
                MimeType=*)
                    type=${line#MimeType=}
                    printf '%s=io.github.cagents.ceditor.desktop;\n' "${type%;}"
                    ;;
            esac
        done < "$desktop"
    fi
)
# Simulate a replacement winning after this refresh read its input.
if [ -f "$XDG_DATA_HOME/supersede-during-refresh" ]; then
    install=$XDG_DATA_HOME/../install
    rm "$XDG_DATA_HOME/supersede-during-refresh" &&
        ln -s versions/source "$install/.fixture-current" &&
        mv -Tf "$install/.fixture-current" "$install/current" &&
        "$0" "$1" || exit 65
fi
printf '%s\n' "$cache" > "$1/mimeinfo.cache"
"#,
                    )
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let path = std::env::var_os("PATH").unwrap_or_default();
                let selector = thread::current().name().unwrap().to_owned();
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &selector, "--nocapture"])
                    .env(FIXTURE, scenario)
                    .env("HOME", root.path().join("home"))
                    .env("XDG_DATA_HOME", root.path().join("data"))
                    .env(
                        "PATH",
                        std::env::join_paths(
                            std::iter::once(tools).chain(std::env::split_paths(&path)),
                        )
                        .unwrap(),
                    )
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{scenario}: {output:?}");
            }
            return;
        };
        let dirs = directories::BaseDirs::new().unwrap();
        let home = dirs.home_dir();
        let data = dirs.data_dir();
        let prefix = home.parent().unwrap().join("install");
        let previous = prefix.join("versions/source");
        let target = prefix.join("versions/candidate");
        for version in [&previous, &target] {
            let bin = version.join("bin");
            fs::create_dir_all(&bin).unwrap();
            for binary in CORE_PROGRAMS {
                fs::write(bin.join(binary), "").unwrap();
            }
        }
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        symlink("versions/source", prefix.join("current")).unwrap();
        let candidate = InstallLayout {
            prefix: prefix.clone(),
            version_root: target.clone(),
            version: "candidate".into(),
        };
        let editor = target.join("bin/ceditor");
        fs::write(&editor, "#!/bin/sh\nprintf '%s\\n' bundled \"$1\"\n").unwrap();
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
        for member in EDITOR_ASSETS {
            let asset = target.join("share").join(member);
            fs::create_dir_all(asset.parent().unwrap()).unwrap();
            if *member == EDITOR_DESKTOP {
                fs::write(asset, "[Desktop Entry]\nMimeType=text/plain;\n").unwrap();
            } else {
                fs::write(asset, "bundled icon").unwrap();
            }
        }
        private_create(&target.join(LOCAL_STAGE_MARKER))
            .unwrap()
            .write_all(b"source\n")
            .unwrap();
        let public = home.join(".local/bin/ceditor");
        let standalone = scenario == "standalone" || scenario == "preferred";
        let retained = scenario == "retained";
        let desktop = data.join(EDITOR_DESKTOP);
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        let cache = desktop.with_file_name("mimeinfo.cache");
        let cache_for = |mime| format!("[MIME Cache]\n{mime}=io.github.cagents.ceditor.desktop;\n");
        let mut independent_assets = Vec::new();
        if retained {
            fs::copy(&editor, previous.join("bin/ceditor")).unwrap();
            let member = previous.join("share").join(EDITOR_DESKTOP);
            fs::create_dir_all(member.parent().unwrap()).unwrap();
            fs::write(member, "[Desktop Entry]\nMimeType=text/markdown;\n").unwrap();
            symlink(prefix.join("current/share").join(EDITOR_DESKTOP), &desktop).unwrap();
        }
        if scenario == "foreign" {
            let member = home
                .parent()
                .unwrap()
                .join("other-install/current/share")
                .join(EDITOR_DESKTOP);
            fs::create_dir_all(member.parent().unwrap()).unwrap();
            fs::write(&member, "[Desktop Entry]\nMimeType=text/markdown;\n").unwrap();
            symlink(member, &desktop).unwrap();
            independent_assets.push(desktop.clone());
        }
        let baseline = if retained {
            cache_for("text/markdown")
        } else if standalone || scenario == "foreign" {
            "[MIME Cache]\ntext/markdown=independent.desktop;\n".into()
        } else {
            "[MIME Cache]\n".into()
        };
        fs::write(&cache, &baseline).unwrap();
        if standalone {
            let source = home.join(".local/lib/ceditor/current/bin/ceditor");
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, "#!/bin/sh\nprintf '%s\\n' standalone \"$1\"\n").unwrap();
            fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(
                source.with_file_name(".ceditor-companions"),
                "ceditor companions v1\n",
            )
            .unwrap();
            if scenario == "preferred" {
                fs::write(
                    source
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join(".prefer-source"),
                    "",
                )
                .unwrap();
            }
            fs::create_dir_all(public.parent().unwrap()).unwrap();
            symlink(STANDALONE_EDITOR_LINK, &public).unwrap();
            fs::write(&desktop, "standalone desktop").unwrap();
            independent_assets.push(desktop.clone());
        }
        let launch = |edition| {
            let output = Command::new(&public).arg("one file.rs").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{edition}\none file.rs\n")
            );
        };
        let switch = Selection::capture(&candidate)
            .unwrap()
            .prepare(&candidate)
            .unwrap();
        if standalone {
            launch("standalone");
        } else {
            assert!(!entry_exists(&public).unwrap());
        }
        assert!(!prefix.join(".ceditor-launcher").exists());
        assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
        if scenario == "interrupted" {
            switch.unwrap().commit().unwrap();
            complete_selection(None, &candidate).unwrap();
        } else if retained {
            assert!(publish_selection(switch, &candidate).unwrap());
            assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
            refresh_selected_editor_mime_database(&candidate);
        } else {
            complete_selection(switch, &candidate).unwrap();
        }
        launch(if scenario == "preferred" {
            "standalone"
        } else {
            "bundled"
        });
        assert!(target.join(LOCAL_SOURCE_MARKER).is_file());
        let selected_cache = if independent_assets.contains(&desktop) {
            baseline.clone()
        } else {
            cache_for("text/plain")
        };
        assert_eq!(fs::read_to_string(&cache).unwrap(), selected_cache);
        for member in EDITOR_ASSETS {
            let asset = data.join(member);
            if independent_assets.contains(&asset) {
                let content = if standalone {
                    "standalone desktop"
                } else {
                    "[Desktop Entry]\nMimeType=text/markdown;\n"
                };
                assert_eq!(fs::read_to_string(asset).unwrap(), content);
            } else {
                assert_eq!(
                    fs::read_link(asset).unwrap(),
                    prefix.join("current/share").join(member)
                );
            }
        }
        restore_current(&prefix, &target, &previous).unwrap();
        assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
        if retained {
            launch("bundled");
            assert_eq!(
                fs::read_link(&desktop).unwrap(),
                prefix.join("current/share").join(EDITOR_DESKTOP)
            );
            fs::write(&cache, "new selection's cache").unwrap();
            refresh_selected_editor_mime_database(&candidate);
            assert_eq!(fs::read_to_string(&cache).unwrap(), "new selection's cache");

            let switch = crate::install_guard::CurrentExchange::prepare(
                &prefix,
                Path::new("versions/candidate"),
                Path::new("versions/source"),
            )
            .unwrap();
            assert!(publish_selection(Some(switch), &candidate).unwrap());
            fs::write(data.join("supersede-during-refresh"), "").unwrap();
            refresh_selected_editor_mime_database(&candidate);
            assert_eq!(
                fs::read_link(prefix.join("current")).unwrap(),
                Path::new("versions/source")
            );
            assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
            return;
        }
        if standalone {
            assert_eq!(
                fs::read_link(&public).unwrap(),
                Path::new(STANDALONE_EDITOR_LINK)
            );
            launch("standalone");
        } else {
            assert!(!entry_exists(&public).unwrap());
        }
        for member in EDITOR_ASSETS {
            let asset = data.join(member);
            assert_eq!(
                entry_exists(&asset).unwrap(),
                independent_assets.contains(&asset)
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn older_worker_launcher_cleanup_follows_its_locked_job() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const FIXTURE: &str = "CAGENTS_EDITOR_ROLLBACK_FIXTURE";
        const JOB: &str = "fb882c28-3ef7-41d3-b00a-11f74c35fbf6";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let prefix = PathBuf::from(root);
            let state = state_dir(&prefix).unwrap();
            assert!(matches!(acquire_lock(&state), Err(UpdateError::Busy)));
            let layout = |version: &str| InstallLayout {
                prefix: prefix.clone(),
                version_root: prefix.join("versions").join(version),
                version: version.into(),
            };
            let candidate = layout("new");
            let previous = layout("old");
            settle_editor_rollback(&state, &candidate, &previous, JOB).unwrap();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path();
        let home = prefix.join("home");
        let data = prefix.join("data");
        let runtime = prefix.join("runtime");
        fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        let public = home.join(".local/bin/ceditor");
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        let launcher = prefix.join(".ceditor-launcher");
        let managed_launcher = "#!/bin/sh\n# cagents managed ceditor launcher v1\n# cagents ceditor launcher revision 2\n";
        fs::write(&launcher, managed_launcher).unwrap();
        symlink(&launcher, &public).unwrap();
        for version in ["old", "new"] {
            fs::create_dir_all(prefix.join("versions").join(version)).unwrap();
        }
        let state = state_dir(prefix).unwrap();
        let updater = acquire_lock(&state).unwrap();
        let mut job = UpdateJob {
            id: JOB.into(),
            version: "new".into(),
            phase: UpdatePhase::Installing,
            message: String::new(),
            log_path: state.join("update.log"),
            recorded_by: None,
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
        };
        write_job(&state, &job).unwrap();
        symlink("versions/new", prefix.join("current")).unwrap();
        let lock = File::open(state.join("lock")).unwrap();
        let selector = thread::current().name().unwrap().to_owned();
        let run = || {
            after_update_lock(&lock)
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture"])
                .env(FIXTURE, prefix)
                .env("HOME", &home)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_RUNTIME_DIR", &runtime)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let child = run();
        assert!(public.is_symlink());
        job.phase = UpdatePhase::Complete;
        write_job(&state, &job).unwrap();
        drop(updater);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(public.is_symlink());

        let updater = acquire_lock(&state).unwrap();
        let child = run();
        symlink("versions/old", prefix.join(".rollback")).unwrap();
        fs::rename(prefix.join(".rollback"), prefix.join("current")).unwrap();
        job.phase = UpdatePhase::Failed;
        write_job(&state, &job).unwrap();
        drop(updater);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!public.is_symlink());
        assert!(!launcher.exists());

        let source = home.join(".local/lib/ceditor/current/bin/ceditor");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "source editor").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            source.with_file_name(".ceditor-companions"),
            "ceditor companions v1\n",
        )
        .unwrap();
        fs::write(&launcher, managed_launcher).unwrap();
        symlink(&launcher, &public).unwrap();
        restore_editor_launchers(prefix, &home, &data);
        assert_eq!(
            fs::read_link(public).unwrap(),
            Path::new("../lib/ceditor/current/bin/ceditor")
        );
        assert!(!launcher.exists());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn stopped_installed_candidate_rolls_back_only_without_a_live_writer() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const ROOT: &str = "CAGENTS_INSTALLED_ROLLBACK_FIXTURE_ROOT";
        let Some(root) = std::env::var_os(ROOT) else {
            let root = tempfile::tempdir().unwrap();
            for member in ["runtime", "home"] {
                fs::create_dir(root.path().join(member)).unwrap();
                fs::set_permissions(root.path().join(member), fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
            let selector = thread::current().name().unwrap().to_owned();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env(ROOT, root.path())
                .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("HOME", root.path().join("home"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        };
        let root = PathBuf::from(root);
        let old = root.join("versions/old");
        let candidate = root.join("versions/candidate");
        let layout = InstallLayout {
            prefix: root.clone(),
            version_root: candidate.clone(),
            version: "candidate".into(),
        };
        let published = Selection {
            current: candidate.clone(),
            previous_link: None,
        };
        for version in [&old, &candidate] {
            fs::create_dir_all(version.join("bin")).unwrap();
        }
        fs::write(root.join(".cagents-install-root"), "cagents install root").unwrap();
        symlink("versions/candidate", root.join("current")).unwrap();
        fs::write(candidate.join("bin/ceditor"), "bundled editor").unwrap();
        let launcher = root.join(".ceditor-launcher");
        fs::write(
            &launcher,
            "#!/bin/sh\n# cagents managed ceditor launcher v1\n# cagents ceditor launcher revision 2\n",
        )
        .unwrap();
        let public = root.join("home/.local/bin/ceditor");
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        symlink(&launcher, &public).unwrap();
        let desktop = root.join("data/applications/io.github.cagents.ceditor.desktop");
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        symlink(
            root.join("current/share/applications/io.github.cagents.ceditor.desktop"),
            &desktop,
        )
        .unwrap();
        let icon = root.join("data/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg");
        fs::create_dir_all(icon.parent().unwrap()).unwrap();
        fs::write(&icon, "independent editor icon").unwrap();
        let cli = candidate.join("bin/cagents");
        fs::write(
            &cli,
            r#"#!/usr/bin/python3
import fcntl, os, pathlib, sys
assert os.environ['CAGENTS_DAEMON_LEASE_FD'] == '199'
assert 'FLOCK' in pathlib.Path('/proc/self/fdinfo/199').read_text()
fcntl.flock(199, fcntl.LOCK_EX | fcntl.LOCK_NB)
root=pathlib.Path(__file__).resolve().parents[3]
if sys.argv[1:] == ['daemon', 'store-schema']:
 print(23)
elif sys.argv[1:] == ['daemon', 'downgrade-store', '23']:
 if (root/'fail-conversion').exists(): sys.exit(1)
 (root/'converted').write_text('23')
else: raise AssertionError(sys.argv)
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        fs::create_dir_all(&paths.directory).unwrap();
        fs::set_permissions(&paths.directory, fs::Permissions::from_mode(0o700)).unwrap();
        let mut stopped = Command::new("true").spawn().unwrap();
        let stopped_pid = stopped.id();
        stopped.wait().unwrap();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("installed-rollback"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("installed-rollback"),
        };
        let metadata =
            |pid| serde_json::to_vec(&serde_json::json!({"pid":pid,"proof":proof})).unwrap();
        let mut lock = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        lock.write_all(&metadata(stopped_pid)).unwrap();
        let mut lease = crate::daemon::lease_handoff::LeaseHandoff::try_acquire(&paths).unwrap();
        let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
        let schema = stopped_store_schema(&candidate, &guard, lease.as_ref().unwrap()).unwrap();
        assert_eq!(schema, 23);
        // Conversion failure must leave the only readable installation selected.
        fs::write(root.join("fail-conversion"), "fail").unwrap();
        assert!(
            rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .is_err()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), candidate);
        assert_eq!(public.read_link().unwrap(), launcher);
        assert!(desktop.is_symlink());
        // A command that never spawned cannot have converted the store; old
        // recovery must not depend on invoking that unavailable candidate.
        assert!(
            rollback_stopped_candidate(&layout, &published, &old, None, false, &guard, &mut lease,)
                .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
        assert!(!public.is_symlink());
        assert!(!desktop.is_symlink());
        assert!(!launcher.exists());
        assert_eq!(fs::read_to_string(icon).unwrap(), "independent editor icon");
        assert!(!root.join("converted").exists());
        fs::remove_file(root.join("current")).unwrap();
        symlink("versions/candidate", root.join("current")).unwrap();
        fs::remove_file(root.join("fail-conversion")).unwrap();
        // A live metadata owner keeps its matched installation and store.
        lock.seek(SeekFrom::Start(0)).unwrap();
        lock.set_len(0).unwrap();
        lock.write_all(&metadata(std::process::id())).unwrap();
        assert!(
            !rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .unwrap()
        );
        assert!(!root.join("converted").exists());
        // Once the new daemon is dead, retain the reservation through conversion
        // and atomically restore the authenticated old source's matched set.
        lock.seek(SeekFrom::Start(0)).unwrap();
        lock.set_len(0).unwrap();
        lock.write_all(&metadata(stopped_pid)).unwrap();
        assert!(
            rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
        assert_eq!(fs::read_to_string(root.join("converted")).unwrap(), "23");
        fs::remove_file(root.join("converted")).unwrap();
        // An independently changed current is rejected before store conversion.
        assert!(
            rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .is_err()
        );
        assert!(!root.join("converted").exists());
        let private = Selection {
            current: old.clone(),
            previous_link: Some(PathBuf::from("versions/old")),
        };
        assert!(
            rollback_stopped_candidate(
                &layout,
                &private,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
        assert_eq!(fs::read_to_string(root.join("converted")).unwrap(), "23");

        // Standby can publish the staged candidate before failing to bind
        // its serving socket. Restore only that exact selected candidate.
        fs::remove_file(root.join("current")).unwrap();
        symlink("versions/candidate", root.join("current")).unwrap();
        assert!(
            rollback_stopped_candidate(
                &layout,
                &private,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease,
            )
            .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
    }

    #[derive(Clone, Copy)]
    enum StartupPeer {
        Matched,
        OtherExecutable,
        OtherProof,
        ChangedLease,
        /// Reads each startup request and never answers it.
        Unanswered,
    }

    fn startup_fixture(
        states: Vec<crate::terminal_ipc::StartupState>,
        peer: StartupPeer,
        timeout: Duration,
    ) -> (Result<(), UpdateError>, usize) {
        startup_fixture_with_retained(states, peer, timeout, |_| None)
    }

    fn startup_fixture_with_retained(
        states: Vec<crate::terminal_ipc::StartupState>,
        peer: StartupPeer,
        timeout: Duration,
        retained: impl FnOnce(&crate::model::HostSessionProof) -> Option<crate::model::HostSessionProof>,
    ) -> (Result<(), UpdateError>, usize) {
        use crate::{
            model::{HostIncarnation, HostSessionId, HostSessionProof},
            terminal_ipc::{
                ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, ServerResponse,
                StartupState, read_frame, write_frame,
            },
        };
        use std::{collections::VecDeque, os::unix::net::UnixStream};
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("cagentsd.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let mut proof = HostSessionProof {
            host_session_id: HostSessionId::new("startup-probe"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new("startup-probe"),
        };
        let retained = retained(&proof);
        let mut lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.path().join("cagentsd.lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX) }, 0);
        serde_json::to_writer(
            &mut lease,
            &serde_json::json!({"pid":std::process::id(),"proof":proof}),
        )
        .unwrap();
        if matches!(peer, StartupPeer::OtherProof) {
            proof.host_incarnation = HostIncarnation::new("another-startup");
        }
        let expected_proof = proof.clone();
        let lease_path = root.path().join("cagentsd.lock");
        let server = thread::spawn(move || {
            let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let reply = |stream: &mut UnixStream, id, response| match write_frame(
                stream,
                &ServerEnvelope {
                    version: crate::terminal_ipc::PROTOCOL_VERSION,
                    request_id: Some(id),
                    proof: proof.clone(),
                    message: ServerMessage::Response { response },
                },
            ) {
                Ok(()) => true,
                Err(crate::terminal_ipc::FrameError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    false
                }
                Err(error) => panic!("writing startup fixture reply: {error}"),
            };
            // A client whose deadline passed before it connected sends nothing.
            let Ok(Some(connect)) = read_frame::<ClientEnvelope>(&mut stream) else {
                return 0;
            };
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            if !reply(
                &mut stream,
                connect.request_id,
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            ) {
                return 0;
            }
            let mut states = VecDeque::from(states);
            let mut requests = 0;
            loop {
                let request = match read_frame::<ClientEnvelope>(&mut stream) {
                    Ok(Some(request)) => request,
                    Ok(None) => break,
                    // The timeout intentionally closes the client, possibly
                    // with an unread status reply. Unix sockets may report a
                    // reset instead of EOF in that case.
                    Err(crate::terminal_ipc::FrameError::Io(error))
                        if error.kind() == std::io::ErrorKind::ConnectionReset =>
                    {
                        break;
                    }
                    Err(error) => panic!("reading startup fixture request: {error}"),
                };
                assert_eq!(request.request, ClientRequest::StartupState);
                if matches!(peer, StartupPeer::Unanswered) {
                    requests += 1;
                    continue;
                }
                let state = states
                    .pop_front()
                    .unwrap_or(StartupState::Restoring { awaiting: 1 });
                let finished = !matches!(state, StartupState::Restoring { .. });
                if matches!(peer, StartupPeer::ChangedLease) {
                    let mut changed = proof.clone();
                    changed.host_incarnation = HostIncarnation::new("replacement-owner");
                    fs::write(
                        &lease_path,
                        serde_json::to_vec(&serde_json::json!({
                            "pid": std::process::id(), "proof": changed
                        }))
                        .unwrap(),
                    )
                    .unwrap();
                }
                requests += 1;
                if !reply(
                    &mut stream,
                    request.request_id,
                    ServerResponse::StartupState(state),
                ) || finished
                {
                    break;
                }
            }
            requests
        });
        let executable = if matches!(peer, StartupPeer::OtherExecutable) {
            PathBuf::from("/another-installation/bin/cagentsd")
        } else {
            std::env::current_exe().unwrap()
        };
        let result = confirm_daemon_ready_at(
            &socket,
            &executable,
            None,
            retained.as_ref(),
            Instant::now() + timeout,
        )
        .map(|verified| assert_eq!(verified, expected_proof));
        // A client whose deadline passed before it connected left the
        // fixture waiting to accept; this connection ends that wait.
        drop(UnixStream::connect(&socket));
        (result, server.join().unwrap())
    }

    #[test]
    fn matched_service_must_finish_restoring_before_update_success() {
        use crate::terminal_ipc::StartupState;
        let (result, requests) = startup_fixture(
            vec![StartupState::Restoring { awaiting: 1 }, StartupState::Ready],
            StartupPeer::Matched,
            Duration::from_secs(3),
        );
        result.unwrap();
        assert_eq!(requests, 2);
    }

    #[test]
    fn listening_service_with_retained_ownership_is_an_update_failure() {
        use crate::terminal_ipc::StartupState;
        let (result, requests) = startup_fixture(
            vec![StartupState::Retained {
                detail: "The console could not reconnect".into(),
            }],
            StartupPeer::Matched,
            Duration::from_secs(3),
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("could not restore all panes"), "{error}");
        assert!(error.contains("The console could not reconnect"), "{error}");
        assert!(
            error.contains("Existing work and recovery records were kept"),
            "{error}"
        );
        assert_eq!(requests, 1);
    }

    #[test]
    fn another_executable_or_daemon_proof_cannot_satisfy_restoration() {
        for peer in [
            StartupPeer::OtherExecutable,
            StartupPeer::OtherProof,
            StartupPeer::ChangedLease,
        ] {
            let (result, requests) = startup_fixture(
                vec![crate::terminal_ipc::StartupState::Ready],
                peer,
                Duration::from_secs(3),
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("background service changed")
            );
            assert_eq!(
                requests,
                usize::from(matches!(peer, StartupPeer::ChangedLease))
            );
        }
    }

    #[test]
    fn window_retry_accepts_only_the_recorded_retained_daemon() {
        use crate::terminal_ipc::StartupState;

        let (result, requests) = startup_fixture_with_retained(
            vec![StartupState::Ready],
            StartupPeer::OtherExecutable,
            Duration::from_secs(3),
            |proof| Some(proof.clone()),
        );
        result.unwrap();
        assert_eq!(requests, 1);

        let (result, requests) = startup_fixture_with_retained(
            vec![StartupState::Ready],
            StartupPeer::OtherExecutable,
            Duration::from_secs(3),
            |proof| {
                let mut other = proof.clone();
                other.host_incarnation = "changed".into();
                Some(other)
            },
        );
        assert!(result.is_err());
        assert_eq!(requests, 0);
    }

    #[test]
    fn a_service_that_remains_restoring_has_a_bounded_failure() {
        // Long enough that a loaded host still answers a request before it;
        // the failure is the same wherever the deadline lands.
        let (result, requests) =
            startup_fixture(vec![], StartupPeer::Matched, Duration::from_secs(2));
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(
                "Timed out confirming restored panes: the background service is still restoring saved panes"
            ),
            "{error}"
        );
        assert!(requests > 0);
    }

    #[test]
    fn a_deadline_that_expires_during_a_request_is_a_timeout() {
        let (result, requests) =
            startup_fixture(vec![], StartupPeer::Unanswered, Duration::from_millis(200));
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Timed out confirming restored panes. "),
            "{error}"
        );
        assert!(requests <= 1);
    }

    fn run_captured(
        script: &str,
    ) -> (
        Result<(), crate::install_guard::DaemonStartError>,
        String,
        Option<String>,
    ) {
        let state = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        let output = StartupOutput::create(state.path()).unwrap();
        output.attach(&mut command).unwrap();
        let started =
            crate::install_guard::wait_daemon_start(&mut command, Duration::from_secs(10));
        let mut log = Vec::new();
        let reason = output.record(&mut log);
        // Captures are unlinked: nothing is left in the job's state directory.
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
        (started, String::from_utf8(log).unwrap(), reason)
    }

    #[test]
    fn failed_startup_logs_its_envelope_and_names_the_reason() {
        let (started, log, reason) = run_captured(
            r#"echo 'partial stdout'
echo 'cagents: 1 retained native conversation could not be reattached' >&2
echo '{"ok":false,"error":{"kind":"daemon_start","message":"could not verify the running cagents daemon: daemon response deadline expired","details":null}}' >&2
exit 1"#,
        );
        let failure = started.unwrap_err();
        assert!(failure.spawned);
        assert!(
            log.contains("Startup command stdout:\npartial stdout"),
            "{log}"
        );
        assert!(
            log.contains("Startup command stderr:\ncagents: 1 retained"),
            "{log}"
        );
        assert!(log.contains(r#""kind":"daemon_start""#), "{log}");
        let reason = reason.unwrap();
        assert_eq!(
            reason,
            "could not verify the running cagents daemon: daemon response deadline expired"
        );
        assert_eq!(
            startup_failure(&failure.error, Some(&reason), false).to_string(),
            "The matched background service startup command failed (exit status: 1). It reported: could not \
             verify the running cagents daemon: daemon response deadline expired. Check cagents \
             daemon status before retrying the update."
        );
        assert_eq!(
            startup_failure(&failure.error, Some(&reason), true).to_string(),
            "The installed version's background service is running, but its startup command did \
             not confirm it. The matched background service startup command failed (exit status: 1). It \
             reported: could not verify the running cagents daemon: daemon response deadline \
             expired. Check cagents daemon status before retrying the update."
        );
    }

    #[test]
    fn startup_success_keeps_its_envelope_in_the_log() {
        let (started, log, reason) =
            run_captured(r#"echo '{"ok":true,"command":"daemon.start","data":{"running":true}}'"#);
        started.unwrap();
        assert!(
            log.contains(
                r#"Startup command stdout:
{"ok":true,"command":"daemon.start""#
            ),
            "{log}"
        );
        assert!(!log.contains("stderr"), "{log}");
        assert_eq!(reason, None);
    }

    #[test]
    fn startup_capture_is_bounded_and_falls_back_to_the_last_stderr_line() {
        let (started, log, reason) = run_captured(
            "head -c 100000 /dev/zero | tr '\\0' x; printf 'first\\ncagents: last \\033[31mline\\n' >&2; exit 2",
        );
        assert!(started.is_err());
        assert!(log.contains(&format!("[truncated after {STARTUP_OUTPUT_LIMIT} bytes]")));
        assert!(
            log.len() < 2 * STARTUP_OUTPUT_LIMIT as usize,
            "{}",
            log.len()
        );
        assert_eq!(reason.as_deref(), Some("last  [31mline"));
        let long = "y".repeat(2 * STARTUP_REASON_LIMIT);
        let bounded = failure_reason(&long).unwrap();
        assert_eq!(bounded.chars().count(), STARTUP_REASON_LIMIT + 1);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn budget_failure_keeps_its_own_guidance() {
        let error = io::Error::new(
            io::ErrorKind::TimedOut,
            "The matched background service exceeded its startup budget; its original command was retained until its actual wait completed. Check cagents daemon status before retrying",
        );
        assert_eq!(
            startup_failure(&error, None, true).to_string(),
            "The installed version's background service is running, but its startup command did \
             not confirm it. The matched background service exceeded its startup budget; its \
             original command was retained until its actual wait completed. Check cagents \
             daemon status before retrying."
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn overdue_startup_reports_once_without_releasing_original_child_or_fences() {
        use std::os::unix::fs::PermissionsExt;
        const ROOT: &str = "CAGENTS_STARTUP_PROGRESS_FIXTURE_ROOT";
        const MODE: &str = "CAGENTS_STARTUP_PROGRESS_FIXTURE_MODE";
        fn dummy(root: &Path, label: &str) -> Command {
            let mut command = Command::new("/usr/bin/python3");
            command.args(["-u", "-c", "import os,pathlib,sys,time\nroot=pathlib.Path(sys.argv[1]); label=sys.argv[2]\nready=root/(label+'-ready.tmp'); ready.write_text(str(os.getpid())); ready.replace(root/(label+'-ready'))\ndeadline=time.monotonic()+10\nwhile not (root/(label+'-release')).exists():\n if time.monotonic()>=deadline: sys.exit(7)\n time.sleep(.005)\n(root/(label+'-finished')).write_text('natural exit')"]);
            command.arg(root).arg(label).current_dir(root);
            command
        }
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let mode = std::env::var(MODE).unwrap();
            let state = root.join("state");
            let _job_lock = acquire_lock(&state).unwrap();
            let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
            let runtime = crate::instance::runtime_directory().unwrap();
            let fences: Vec<_> = fs::read_dir(&runtime)
                .unwrap()
                .map(|row| row.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .ends_with(".update")
                })
                .collect();
            assert_eq!(fences.len(), 1);
            fs::write(root.join("fence-path"), fences[0].to_str().unwrap()).unwrap();
            let mut job = UpdateJob {
                id: uuid::Uuid::new_v4().to_string(),
                version: "0.1.3+local.fixture".into(),
                phase: UpdatePhase::Installing,
                message: "Starting the installed application".into(),
                log_path: root.join("update.log"),
                confirmation: None,
                refusal: None,
                in_flight: Vec::new(),
                recorded_by: None,
            };
            write_job(&state, &job).unwrap();
            if mode == "write-error" {
                fs::remove_file(state.join("status.json")).unwrap();
                fs::create_dir(state.join("status.json")).unwrap();
            }
            let mut command = dummy(&root, "startup");
            guard.inherit_for_install(&mut command).unwrap();
            let result = if mode == "panic" {
                struct PanicOnDrop;
                impl Drop for PanicOnDrop {
                    fn drop(&mut self) {
                        panic!("panic payload must not be dropped");
                    }
                }
                crate::install_guard::wait_daemon_start_with_progress(
                    &mut command,
                    Duration::from_millis(10),
                    || {
                        fs::write(root.join("reporter-entered"), b"once").unwrap();
                        std::panic::panic_any(PanicOnDrop);
                    },
                )
            } else {
                wait_for_daemon_start(&mut command, Duration::from_millis(10), &state, &mut job)
            };
            let error = result.unwrap_err();
            assert!(error.spawned);
            assert_eq!(error.error.kind(), io::ErrorKind::TimedOut);
            let pid: i32 = fs::read_to_string(root.join("startup-ready"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "returned before original reap"
            );
            if mode == "write-error" {
                assert!(
                    error
                        .error
                        .to_string()
                        .contains("Could not record the waiting status")
                );
            }
            if mode == "panic" {
                assert!(
                    error
                        .error
                        .to_string()
                        .contains("startup progress reporter panicked")
                );
            }
            fs::write(root.join("after-wait"), error.error.to_string()).unwrap();
            drop(guard);
            return;
        }
        struct Original {
            child: std::process::Child,
            release: PathBuf,
        }
        impl Drop for Original {
            fn drop(&mut self) {
                let _ = fs::write(&self.release, b"release");
                let _ = self.child.wait();
            }
        }
        let selector = thread::current().name().unwrap().to_owned();
        for mode in ["durable", "write-error", "panic"] {
            let root = tempfile::tempdir().unwrap();
            for name in ["state", "runtime"] {
                let path = root.path().join(name);
                fs::create_dir(&path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let mut neighbor = Original {
                child: dummy(root.path(), "neighbor").spawn().unwrap(),
                release: root.path().join("neighbor-release"),
            };
            let stdout = root.path().join("caller.stdout");
            let stderr = root.path().join("caller.stderr");
            let mut caller = Original {
                child: Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                    .env(ROOT, root.path())
                    .env(MODE, mode)
                    .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                    .stdin(Stdio::null())
                    .stdout(File::create(&stdout).unwrap())
                    .stderr(File::create(&stderr).unwrap())
                    .spawn()
                    .unwrap(),
                release: root.path().join("startup-release"),
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let report_ready = match mode {
                    "durable" => fs::read(root.path().join("state/status.json"))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<UpdateJob>(&bytes).ok())
                        .is_some_and(|job| {
                            job.phase == UpdatePhase::Installing
                                && job.message == WAITING_FOR_STARTUP
                        }),
                    "write-error" => fs::read_to_string(&stderr)
                        .unwrap()
                        .contains(WAITING_FOR_STARTUP),
                    "panic" => root.path().join("reporter-entered").exists(),
                    _ => unreachable!(),
                };
                if report_ready
                    && root.path().join("startup-ready").exists()
                    && root.path().join("neighbor-ready").exists()
                {
                    break;
                }
                assert!(
                    caller.child.try_wait().unwrap().is_none(),
                    "reporter abandoned original custody in {mode}"
                );
                assert!(
                    Instant::now() < deadline,
                    "no before-release progress in {mode}"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let pid: i32 = fs::read_to_string(root.path().join("startup-ready"))
                .unwrap()
                .parse()
                .unwrap();
            let process = crate::daemon::holder_registry::Process::read(pid).unwrap();
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
            assert!(fd >= 0);
            let pin = unsafe { File::from_raw_fd(fd) };
            let mut ready = libc::pollfd {
                fd: pin.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 0) }, 0);
            assert!(process.is_current() && caller.child.try_wait().unwrap().is_none());
            assert!(neighbor.child.try_wait().unwrap().is_none());
            assert!(!root.path().join("after-wait").exists());
            let fence = PathBuf::from(fs::read_to_string(root.path().join("fence-path")).unwrap());
            let inherited = fs::metadata(format!("/proc/{pid}/fd/197")).unwrap();
            let original = fs::metadata(&fence).unwrap();
            assert_eq!(
                (inherited.dev(), inherited.ino()),
                (original.dev(), original.ino())
            );
            for path in [&fence, &root.path().join("state/lock")] {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap();
                assert_eq!(
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                    -1,
                    "fence released before original wait in {mode}"
                );
                assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
            }
            fs::write(&caller.release, b"natural exit").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(status) = caller.child.try_wait().unwrap() {
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "original caller did not settle in {mode}"
                );
                thread::sleep(Duration::from_millis(5));
            };
            let bytes = fs::read(&stdout).unwrap();
            let errors = fs::read(&stderr).unwrap();
            assert!(bytes.len() + errors.len() < 256 * 1024);
            assert!(
                status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&bytes),
                String::from_utf8_lossy(&errors)
            );
            assert!(String::from_utf8_lossy(&bytes).contains("1 passed; 0 failed"));
            if mode != "panic" {
                assert_eq!(
                    String::from_utf8_lossy(&errors)
                        .matches(WAITING_FOR_STARTUP)
                        .count(),
                    1
                );
            }
            assert!(root.path().join("after-wait").exists());
            assert_eq!(
                fs::read_to_string(root.path().join("startup-finished")).unwrap(),
                "natural exit"
            );
            assert!(!process.is_current());
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 0) }, 1);
            assert!(
                neighbor.child.try_wait().unwrap().is_none(),
                "unrelated original was reaped or stopped"
            );
            for path in [&fence, &root.path().join("state/lock")] {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap();
                assert_eq!(
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                    0
                );
            }
            fs::write(&neighbor.release, b"natural exit").unwrap();
            assert!(neighbor.child.wait().unwrap().success());
            assert_eq!(
                fs::read_to_string(root.path().join("neighbor-finished")).unwrap(),
                "natural exit"
            );
        }
    }

    #[test]
    fn local_identity_includes_the_dictation_helper_when_shipped() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        for version in [
            "0.1.3+local.before",
            "0.1.3+local.with-helper",
            "0.2.0",
            "0.2.0+local.build",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join(version);
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            for &binary in CORE_PROGRAMS {
                fs::write(bin.join(binary), b"first build").unwrap();
            }

            if version == "0.1.3+local.with-helper" {
                let notices = root.join(DICTATION_NOTICES);
                fs::create_dir_all(notices.parent().unwrap()).unwrap();
                fs::write(notices, b"dictation notices").unwrap();
            }
            let candidate = Candidate::Local(&root);
            if version == "0.1.3+local.before" {
                assert!(stamp(&root).is_ok());
                assert!(candidate.digest().is_ok());
            } else {
                assert!(stamp(&root).is_err());
                assert!(candidate.digest().is_err());
            }

            write_dictation_fixture(&bin);
            let helper = bin.join(DICTATION_BINARY);
            let before = stamp(&root).unwrap();
            let identity = candidate.digest().unwrap();
            let daemon = fs::metadata(bin.join(DAEMON_BINARY)).unwrap();
            assert_eq!(before.daemon_inode(), (daemon.dev(), daemon.ino()));

            let replacement = bin.join("replacement");
            fs::write(&replacement, b"another dictation").unwrap();
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(replacement, &helper).unwrap();
            assert!(stamp(&root).unwrap() != before);
            assert_ne!(candidate.digest().unwrap(), identity);

            fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(stamp(&root).is_err());
            assert!(candidate.digest().is_err());
            fs::remove_file(&helper).unwrap();
            symlink("cagents", &helper).unwrap();
            assert!(stamp(&root).is_err());
            assert!(candidate.digest().is_err());
        }
    }

    #[test]
    fn a_version_that_shares_a_program_does_not_change_a_confirmed_one() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("0.2.21");
        fs::create_dir_all(root.join("bin")).unwrap();
        for &binary in CORE_PROGRAMS {
            fs::write(root.join("bin").join(binary), binary).unwrap();
        }
        // As a handoff from an earlier build has it.
        let written = serde_json::to_string(&core_stamp(&root).unwrap()).unwrap();
        let programs: Vec<Vec<serde_json::Number>> = serde_json::from_str(&written).unwrap();
        assert_eq!(programs.len(), CORE_PROGRAMS.len());
        assert!(programs.iter().all(|program| program.len() == 7));
        let confirmed: Stamp = serde_json::from_str(&written).unwrap();

        let shared = directory.path().join("cagentsd");
        fs::hard_link(root.join("bin/cagentsd"), &shared).unwrap();
        assert!(core_stamp(&root).unwrap() == confirmed);
        fs::remove_file(&shared).unwrap();
        assert!(core_stamp(&root).unwrap() == confirmed);
        fs::write(root.join("bin/cagentsd"), "another build").unwrap();
        assert!(core_stamp(&root).unwrap() != confirmed);
    }

    #[test]
    fn replacing_one_binary_invalidates_the_confirmed_matched_set() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("0.1.3+local.same-name");
        fs::create_dir_all(root.join("bin")).unwrap();
        for &binary in CORE_PROGRAMS {
            fs::write(root.join("bin").join(binary), b"first build").unwrap();
        }
        let original_stamp = stamp(&root).unwrap();
        let original_identity = Candidate::Local(&root).digest().unwrap();
        let replacement = root.join("bin/replacement");
        fs::write(&replacement, b"other build").unwrap();
        fs::rename(replacement, root.join("bin/cagentsd")).unwrap();
        assert!(stamp(&root).unwrap() != original_stamp);
        assert_ne!(Candidate::Local(&root).digest().unwrap(), original_identity);
        // A different target behind an unchanged version name cannot borrow
        // the previous confirmation through a symlink either.
        fs::remove_file(root.join("bin/cagentsd")).unwrap();
        std::os::unix::fs::symlink("cagents", root.join("bin/cagentsd")).unwrap();
        assert!(stamp(&root).is_err());
    }

    #[test]
    fn publish_selection_retires_staged_owner_marker() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let prefix = directory.path().canonicalize().unwrap();
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let target = prefix.join("versions/0.2.20");
        fs::create_dir_all(target.join("bin")).unwrap();
        for &binary in CORE_PROGRAMS {
            let program = target.join("bin").join(binary);
            fs::write(&program, binary).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink("versions/0.2.20", prefix.join("current")).unwrap();
        let marker = target.join(".deferred-owner.json");
        fs::write(
            &marker,
            r#"{"version":1,"owner_version":"0.2.19","daemon_compatible":false,"candidate_protocol":332}"#,
        )
        .unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();

        let candidate = locate(&target.join("bin/cagents")).unwrap();
        assert!(crate::install_guard::waits_for_older_windows(&target));
        publish_selection(None, &candidate).unwrap();
        assert!(!marker.exists());
        assert!(!crate::install_guard::waits_for_older_windows(&target));
    }
}
