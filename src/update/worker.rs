//! Execute one job under its inherited updater lease.

use super::*;

/// Hidden CLI entrypoint. Only a worker spawned by `apply` has the inherited
/// lease. Re-fetches the selected release from the fixed repository before use.
pub fn run_worker(job_id: &str) -> Result<(), UpdateError> {
    if uuid::Uuid::parse_str(job_id)
        .ok()
        .is_none_or(|id| id.to_string() != job_id)
    {
        return Err(invalid("invalid update job identifier"));
    }
    let installation = running_installation()?;
    let state = installation.state_dir()?;
    let _lock = inherited_lock(&state)?;
    let mut job: UpdateJob =
        serde_json::from_slice(&read_private(&state.join("status.json"), JOB_STATE_LIMIT)?)?;
    #[cfg(target_os = "macos")]
    if job.id == job_id && matches!(job.phase, UpdatePhase::Installing | UpdatePhase::Failed) {
        let recovered = ready_plan::recover_worker(&installation, &state, &mut job, &_lock);
        if let Ok(Some(restart)) = recovered {
            drop(_lock);
            return restart.launch(&state);
        }
        if let Err(error) = &recovered {
            job.phase = UpdatePhase::Failed;
            job.message = error.record_message();
            job.refusal = error.refusal();
            if let Err(write_error) = write_job(&state, &job) {
                eprintln!("Could not record the interrupted update's result: {write_error}");
            } else {
                restart_selected_after_worker(&installation, &state, &job, _lock);
            }
        }
        return recovered.map(drop);
    }
    let resume_stage = cfg!(target_os = "macos") && job.phase == UpdatePhase::Verifying;
    if job.id != job_id || (job.phase != UpdatePhase::Starting && !resume_stage) {
        return Err(invalid("update job is no longer pending"));
    }
    // Reserve startup until readiness or a recorded failure. Success closes
    // our copy before reopening windows; recovery closes it before restarting
    // the selected version. Neither close may unlock a serving successor.
    let mut handoff = None;
    let mut survivors = floor::Survivors::default();
    let result = perform_update(
        &installation,
        &state,
        &mut job,
        &mut handoff,
        &mut survivors,
    );
    let outcome = finish_worker(&state, &mut job, result, &mut survivors);
    #[cfg(target_os = "macos")]
    if outcome.is_err() {
        drop(survivors);
        drop(handoff);
        restart_selected_after_worker(&installation, &state, &job, _lock);
    }
    outcome
}

#[cfg(target_os = "macos")]
fn restart_selected_after_worker(
    installation: &Installation,
    state: &Path,
    job: &UpdateJob,
    worker: File,
) {
    match ready_plan::try_held_source_return(state, job, &worker) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => eprintln!("Could not return the saved work to the selected source: {error}"),
    }
    match cutover::restart_after_worker(installation, state, job) {
        Ok(Some(restart)) => {
            drop(worker);
            if let Err(error) = restart.launch(state) {
                eprintln!("{error}");
            }
        }
        Ok(None) => {}
        Err(error) => eprintln!("Could not verify the selected daemon restart: {error}"),
    }
}

pub(super) fn finish_worker(
    state: &Path,
    job: &mut UpdateJob,
    result: Result<Completion, UpdateError>,
    survivors: &mut floor::Survivors,
) -> Result<(), UpdateError> {
    let settled_failure = job.phase == UpdatePhase::Failed && result.is_err();
    job.phase = if matches!(result, Err(UpdateError::Cancelled)) {
        UpdatePhase::Cancelled
    } else if result.is_ok() {
        UpdatePhase::Complete
    } else {
        UpdatePhase::Failed
    };
    job.confirmation = None;
    job.refusal = result.as_ref().err().and_then(UpdateError::refusal);
    job.message = completion_message(&result, job, settled_failure);
    if !job.message.contains("Ended or stopped:") {
        job.message.push_str(&survivors.recovery_report());
    }
    if !job.message.contains("Current turns interrupted:") {
        job.message.push_str(&survivors.prepared_report());
    }
    job.message.push_str(&survivors.paused_report());
    let (remaining, unchecked) = survivors.report();
    if !remaining.is_empty() {
        job.message.push_str("\nStill running, not attached:\n");
        job.message.push_str(&remaining.join("\n"));
    }
    if !unchecked.is_empty() {
        job.message
            .push_str("\nStill running; attachment could not be checked:\n");
        job.message.push_str(&unchecked.join("\n"));
    }
    #[cfg(target_os = "linux")]
    let unattached = || survivors.ready_unattached();
    #[cfg(not(target_os = "linux"))]
    let unattached = unattached_after_update;
    job.in_flight = survivors.in_flight_outcomes(unattached);
    if let Err(error) = write_job(state, job) {
        if result.is_ok() {
            return Err(error);
        }
        // Preserve a typed recovery request even when its human-readable job
        // status cannot be recorded. The caller still owns handoff custody.
        eprintln!("Could not record update result: {error}");
    } else {
        retention::remember_success(state, &job.id, &job.phase);
    }
    result.map(|_| ())
}

fn perform_update(
    installation: &Installation,
    state: &Path,
    job: &mut UpdateJob,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    survivors: &mut floor::Survivors,
) -> Result<Completion, UpdateError> {
    let request_bytes = read_private(
        &state.join(format!("{}.request", job.id)),
        SMALL_ASSET_LIMIT,
    )?;
    let request: UpdateRequest = serde_json::from_slice(&request_bytes)?;
    #[cfg(target_os = "macos")]
    let request_digest: [u8; 32] = Sha256::digest(&request_bytes).into();
    let terminal = matches!(request, UpdateRequest::ReleaseFromTerminal(_));
    #[cfg(target_os = "macos")]
    if job.phase == UpdatePhase::Verifying {
        let (UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release)) =
            &request
        else {
            return Err(invalid(
                "Only a verified release can transfer its update worker",
            ));
        };
        let candidate = release_stage::resume(installation, state, job, release, &request_digest)?;
        return installed::perform(
            installation,
            state,
            job,
            installed::Candidate::Release(&candidate),
            handoff,
            survivors,
            if terminal {
                installed::Origin::Terminal {
                    window_owner_bin: None,
                }
            } else {
                installed::Origin::Window
            },
        );
    }
    let selected = match request {
        UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release) => {
            Installation::detect()?;
            release
        }
        UpdateRequest::Installed { root } => {
            return installed::perform(
                installation,
                state,
                job,
                installed::Candidate::Local(&root),
                handoff,
                survivors,
                installed::Origin::Window,
            );
        }
        UpdateRequest::InstalledFromTerminal {
            root,
            window_owner_bin,
        } => {
            return installed::perform(
                installation,
                state,
                job,
                installed::Candidate::Local(&root),
                handoff,
                survivors,
                installed::Origin::Terminal {
                    window_owner_bin: window_owner_bin.as_deref(),
                },
            );
        }
    };
    let cancellation = CancellationToken::for_job(state, &job.id)?;
    let feed = feed::Feed::configured().map_err(invalid)?;
    let release = match selected.required_protocol {
        Some(protocol) if cfg!(target_os = "macos") => {
            feed.macos_for_protocol(&selected.version, protocol, &cancellation)?
        }
        Some(_) => return Err(invalid("The required release is for Apple Silicon")),
        None => feed.release(&selected.version, &cancellation)?,
    };
    if release != selected || !is_newer(&release.version, &installation.version)? {
        return Err(invalid(
            "selected release changed or is no longer an upgrade; check again",
        ));
    }
    set_phase(
        state,
        job,
        UpdatePhase::Downloading,
        "Downloading the release",
    )?;
    let assets = feed.verified_assets(&release, &cancellation)?;
    set_phase(
        state,
        job,
        UpdatePhase::Verifying,
        "Verifying the downloaded release",
    )?;
    #[cfg(target_os = "macos")]
    if cfg!(target_os = "macos") {
        return release_stage::extract_and_exec(
            installation,
            state,
            job,
            &release,
            request_digest,
            &assets,
            &cancellation,
        );
    }
    let feed::VerifiedAssets {
        installer,
        archive,
        checksums,
    } = assets;
    let (staged, daemon_digest) =
        candidate::Staged::from_archive(&release, &archive, &cancellation)?;
    let (source_protocol, _) = source::inspect_identity(None)?;
    if staged.identity.protocol == source_protocol {
        staged.verify_compatible_handshake(&cancellation)?;
    }
    let inspection = reconcile_saved_sources(staged.identity.protocol, false)?;
    let context = ReviewContext::capture(&installation.version, None)?;
    let mut turns = source::TurnReview::default();
    let mut observe = |policy| {
        Installation::detect()?;
        turns.apply(observe_impact(&staged.identity, policy)?)
    };
    let (confirmed, drain) = confirmation::wait_draining(state, job, terminal, |policy| {
        Ok(context.apply(observe(policy)?.with_inspection(&inspection)))
    })?;
    if confirmed.replaces_daemon {
        // Recovery may need to carry high-numbered descriptors through the
        // release installer. Establish its shell support before the source
        // receives any shutdown request.
        preflight_recovery_shell(Path::new("/bin/bash"))?;
        preflight_candidate_preparation(&installer)?;
    }
    let mut recovery = recovery::Context::default();
    recovery.capture(state, job)?;
    let mut guard = crate::instance::UiUpdateGuard::acquire()?;
    // The launch fence now holds new work, as the drain did until here.
    drop(drain);
    confirmation::check_cancelled(state, job)?;
    #[cfg(target_os = "linux")]
    guard.capture_window_displays()?;
    let native_startup_verified = windows::verify_candidate(
        state,
        job,
        guard.has_running_windows()?,
        &cancellation,
        || candidate::archive_binary(&release, &archive, "cagents-ui", &cancellation),
        #[cfg(target_os = "linux")]
        guard.window_displays(),
    )?;
    set_phase(
        state,
        job,
        UpdatePhase::ClosingWindows,
        "Saving and closing all application windows",
    )?;
    confirmation::check_before_window_preparation(state, job, || {
        confirmation::check_window_checkpoint(terminal, &confirmed)
    })?;
    let prepared_slots = guard.prepare_windows(Duration::from_secs(45))?;
    if native_startup_verified {
        windows::remember_slots(
            state,
            job,
            prepared_slots,
            recovery.retained_source(confirmed.replaces_daemon),
            #[cfg(target_os = "linux")]
            guard.window_displays().cloned(),
        )?;
    }
    // The build these windows run, to return to if the new one cannot open.
    let previous = installation.prefix.join("current").canonicalize()?;
    // The daemon serving these windows; one still serving after the install
    // is one they already spoke to, whichever version directory it runs from.
    let daemon_before = crate::daemon::running_executable().ok().flatten();
    {
        let inspected = crate::install_guard::preflight_source_panes(
            &guard,
            confirmed
                .daemon
                .as_ref()
                .map(|daemon| daemon.capability.proof.clone()),
            confirmed.replaces_daemon,
        )?;
        let latest = observe(
            confirmed
                .daemon
                .as_ref()
                .map_or(impact::Policy::WhenIdle, |daemon| daemon.policy),
        )
        .map_err(io::Error::other)?
        .with_inspection(&inspected);
        if !confirmed.covers(&context.apply(latest)) {
            return Err(invalid(
                "Session ownership changed during pane inspection; existing windows were kept open",
            ));
        }
    }
    let target_root = installation.prefix.join("versions").join(&release.version);
    let target_daemon = target_root.join("bin/cagentsd");
    #[cfg(target_os = "linux")]
    let mut candidate_launch_dispatched = false;
    let mut install_result = (|| {
        if confirmed.replaces_daemon {
            // A failed prepare can strand an immutable Prepared checkpoint.
            // Retain the complete verified recovery owner before asking the
            // source to stop; this phase never changes current or clients.
            run_installer(
                installation,
                &release,
                &installer,
                &archive,
                &checksums,
                true,
                &guard,
                None,
                &job.id,
                survivors,
                true,
            )?;
        }
        recovery.shutdown_requested = confirmed.replaces_daemon;
        if let Some(daemon) = &confirmed.daemon
            && recovery.census.as_ref().and_then(|c| c.source.as_ref())
                != Some(&daemon.capability.proof)
        {
            return Err(invalid(
                "The census belongs to a different source; shutdown was not requested",
            ));
        }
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
        if confirmed.replaces_daemon {
            survivors.authorize_successor(
                &target_daemon,
                Some(&daemon_digest),
                handoff.as_ref(),
            )?;
        }
        confirmation::prepared(state, job)?;
        guard.close_remaining_prepared_windows(Duration::from_secs(45))?;
        Installation::detect()?;
        set_phase(
            state,
            job,
            UpdatePhase::Installing,
            "Checkpointing sessions and switching the installation",
        )?;
        #[cfg(target_os = "linux")]
        if handoff.is_some() {
            linux_handoff::arm(
                state,
                job,
                &target_daemon,
                &recovery,
                &guard,
                None,
                survivors,
            )?;
        }
        #[cfg(target_os = "linux")]
        {
            candidate_launch_dispatched = confirmed.replaces_daemon || confirmed.daemon.is_none();
        }
        run_installer(
            installation,
            &release,
            &installer,
            &archive,
            &checksums,
            confirmed.replaces_daemon,
            &guard,
            handoff.as_ref(),
            &job.id,
            survivors,
            false,
        )?;
        Ok(())
    })();
    announce_primary_failure(&install_result);
    let recovery_result = finish_handoff(
        installation,
        state,
        job,
        &mut install_result,
        handoff,
        &recovery,
        survivors,
        &guard,
    );
    #[cfg(target_os = "linux")]
    let recovery_result = match recovery_result {
        Err(error)
            if windows::successor_may_hold_launch_fence(
                &installation.prefix,
                &target_root,
                candidate_launch_dispatched,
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
                &target_root,
                recovery.census.as_ref(),
                guard,
                error,
                None,
            );
        }
        result => result,
    };
    let recording_error = recording_error_before_reopen(recovery_result)?;
    let slots = guard.reopened_slots();
    let reopen_result = guard
        .relaunch_closed_windows(&installation.prefix.join("current/bin/cagents-ui"))
        .map_err(UpdateError::from);
    // A build that cannot open a single window must not leave the person
    // with none. While the daemon is still the previous build's, that build
    // matches it, so it takes the installation back and reopens the windows.
    let restored = match &reopen_result {
        Err(error)
            if restores_previous_build(
                install_result.is_ok(),
                confirmed.replaces_daemon,
                &slots,
                daemon_before.as_deref(),
                crate::daemon::running_executable()
                    .ok()
                    .flatten()
                    .as_deref(),
            ) =>
        {
            eprintln!(
                "cagents {} could not open its window: {error}",
                release.version
            );
            let candidate = installation.prefix.join("versions").join(&release.version);
            Some(restore_previous_build(
                &installation.prefix,
                &candidate,
                &previous,
                &slots,
                #[cfg(target_os = "linux")]
                (state, job),
            ))
        }
        _ => None,
    };
    let handoff_kind = recording_error.map_or_else(
        || {
            verify_reopened_service(
                &recovery,
                state,
                job,
                install_result.is_ok().then_some(survivors),
                reopen_result.is_ok(),
            )
        },
        Err,
    );
    let (new, old) = (&release.version, &installation.version);
    match restored {
        Some(Ok(Ok(()))) => {
            handoff_kind.or_else(|error| report_recovery_failure(state, job, error))?;
            // The phase in progress no longer describes anything.
            job.message.clear();
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "cagents {new} could not start, so cagents {old} was put back and your windows reopened with it. Agents and terminals kept running."
                )),
            );
        }
        Some(Ok(Err(error))) => {
            handoff_kind.or_else(|error| report_recovery_failure(state, job, error))?;
            eprintln!("cagents {old} could not reopen the windows: {error}");
            job.message.clear();
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "cagents {new} could not start, so cagents {old} was put back, but its windows did not reopen either. Run `cagents ui` to open them. Agents and terminals kept running."
                )),
            );
        }
        Some(Err(error)) => eprintln!("Could not put back cagents {old}: {error}"),
        None => (),
    }
    finish_reopening_windows(state, job, install_result, handoff_kind, reopen_result)
}

/// Whether an installed update whose windows did not reopen goes back to the
/// build those windows ran: only when it installed, closed windows that all
/// failed to reopen, and the daemon that served them still serves. A daemon
/// the update started, even at the same protocol, may have moved the store on.
pub(super) fn restores_previous_build(
    installed: bool,
    replaced_daemon: bool,
    slots: &[String],
    daemon_before: Option<&Path>,
    daemon_after: Option<&Path>,
) -> bool {
    installed
        && !replaced_daemon
        && !slots.is_empty()
        && daemon_before.is_some()
        && daemon_before == daemon_after
}

/// Point the installation back at `previous` and reopen `slots` with its
/// application, unless a window of the new build did open after all. The
/// outer error means the installation was left as it was; the inner one that
/// it was put back but the windows did not reopen.
fn restore_previous_build(
    prefix: &Path,
    candidate: &Path,
    previous: &Path,
    slots: &[String],
    #[cfg(target_os = "linux")] (state, job): (&Path, &UpdateJob),
) -> Result<io::Result<()>, UpdateError> {
    // A window or daemon starting this moment holds the launch fence briefly.
    let deadline = Instant::now() + Duration::from_secs(2);
    let guard = loop {
        match crate::instance::UiUpdateGuard::acquire() {
            Ok(guard) => break guard,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error.into()),
        }
    };
    if guard.has_running_windows()? {
        return Err(invalid("a window of the new build is open"));
    }
    #[cfg(target_os = "linux")]
    let mut guard = guard;
    #[cfg(target_os = "linux")]
    windows::restore_displays(&mut guard, state, job, slots)?;
    installed::restore_current(prefix, &candidate.canonicalize()?, previous)?;
    Ok(guard.relaunch_windows(slots, &previous.join("bin/cagents-ui")))
}

pub(super) fn preflight_recovery_shell(shell: &Path) -> Result<(), UpdateError> {
    let mut command = Command::new(shell);
    crate::install_guard::sanitize_child_environment(&mut command);
    command
        .args([
            "--noprofile",
            "--norc",
            "-p",
            "-c",
            "[[ -n $BASH_VERSION ]] || exit 1; exec 189</dev/null 193</dev/null 194</dev/null 195</dev/null 196</dev/null; exec 189<&- 193<&- 194<&- 195<&- 196<&-",
        ])
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .stdin(Stdio::null());
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    bounded_command(
        &mut command,
        "Checking the recovery installer shell",
        4096,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .map(|_| ())
    .map_err(|error| {
        invalid(format!(
            "The update needs /bin/bash to preserve recovery ownership: {error}. The source daemon and panes are still running; nothing was changed in the installation"
        ))
    })
}

pub(super) fn preflight_candidate_preparation(installer: &File) -> Result<(), UpdateError> {
    let fd = installer.as_raw_fd();
    let mut command = Command::new("/bin/bash");
    crate::install_guard::sanitize_child_environment(&mut command);
    command
        .args(["--noprofile", "--norc", "-p"])
        .arg(format!("/proc/self/fd/{fd}"))
        .arg("--supports-prepared-candidate")
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .stdin(Stdio::null());
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    candidate::inherit(&mut command, fd);
    bounded_command(
        &mut command, "Checking retained candidate support", 4096,
        Duration::from_secs(10), &CancellationToken::new(),
    ).map(|_| ()).map_err(|error| invalid(format!(
        "This release installer cannot retain a recovery target before shutdown: {error}. The source daemon and panes are still running; choose a release with prepared-candidate support"
    )))
}

fn run_installer(
    installation: &Installation,
    release: &Release,
    installer: &File,
    archive: &File,
    checksums: &File,
    restart_daemon: bool,
    guard: &crate::instance::UiUpdateGuard,
    handoff: Option<&crate::daemon::lease_handoff::LeaseHandoff>,
    job_id: &str,
    survivors: &floor::Survivors,
    prepare_candidate: bool,
) -> Result<(), UpdateError> {
    // Keep sources above the destinations so remapping cannot overwrite a
    // still-needed input, even in a worker with many open descriptors.
    let files: Vec<File> = [installer, archive, checksums]
        .into_iter()
        .map(|file| {
            let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 200) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        })
        .collect::<io::Result<_>>()?;
    let inherited_files = [190, 191, 192];
    let mut command = Command::new(if restart_daemon {
        "/bin/bash"
    } else {
        "/bin/sh"
    });
    if restart_daemon {
        command.args(["--noprofile", "--norc", "-p"]);
    }
    command
        .arg(format!("/proc/self/fd/{}", inherited_files[0]))
        .args(["--version", &release.version, "--prefix"])
        .arg(&installation.prefix)
        .env(
            "CAGENTS_ARCHIVE",
            format!("/proc/self/fd/{}", inherited_files[1]),
        )
        .env(
            "CAGENTS_CHECKSUMS",
            format!("/proc/self/fd/{}", inherited_files[2]),
        )
        .env("CAGENTS_REPOSITORY", REPOSITORY)
        .env(
            recovery::CENSUS_ENV,
            recovery::census_path(&installation.prefix.join(".update"), job_id),
        )
        .env(
            recovery::OUTCOME_ENV,
            recovery::outcome_path(&installation.prefix.join(".update"), job_id),
        )
        .env(
            "CAGENTS_INSTALL_OWNER_CLI",
            installation
                .prefix
                .join("versions")
                .join(&installation.version)
                .join("bin/cagents"),
        )
        .env_remove("CAGENTS_INSTALL_RESULT_FD")
        .env_remove("ENV")
        .env_remove("BASH_ENV")
        .stdin(Stdio::null());
    if prepare_candidate {
        command.args(["--prepare-candidate", job_id]);
    } else if restart_daemon {
        command.args(["--prepared-candidate", job_id]);
        command.arg("--restart-daemon");
    }
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    guard.inherit_for_install(&mut command)?;
    // SAFETY: descriptor flags only; sealed anonymous files cannot be replaced
    // between checksum verification and the installer's own second verification.
    unsafe {
        command.pre_exec(move || {
            for (fd, target) in files.iter().zip(inherited_files) {
                if libc::dup2(fd.as_raw_fd(), target) == -1
                    || libc::fcntl(target, libc::F_SETFD, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    if let Some(handoff) = handoff {
        handoff.inherit_for_installer(&mut command)?;
    }
    survivors.inherit_recovery(&mut command)?;
    // Do not kill an installer mid-transaction. Its migration protocol owns
    // bounded shutdown/startup and rollback, and its log survives every UI.
    let result = command.status()?;
    if result.success() {
        Ok(())
    } else {
        Err(invalid(format!(
            "installer failed ({result}); inspect the update log before retrying"
        )))
    }
}

pub(super) fn inherited_lock(state: &Path) -> Result<File, UpdateError> {
    // SAFETY: F_GETFD probes existence before taking ownership of the reserved fd.
    if unsafe { libc::fcntl(WORKER_LOCK_FD, libc::F_GETFD) } == -1 {
        return Err(invalid(
            "update-worker must be started by the Update action",
        ));
    }
    let file = unsafe { File::from_raw_fd(WORKER_LOCK_FD) };
    validate_lock(&file)?;
    let actual = file.metadata()?;
    let expected = fs::symlink_metadata(state.join("lock"))?;
    if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(invalid("worker inherited the wrong lock"));
    }
    let lock = lock_file(file)?;
    if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    // The successor may inherit this same description with the acknowledged
    // checkpoint. The worker must close its copy without issuing LOCK_UN.
    Ok(lock.into_file())
}

pub(super) fn finish_reopening_windows(
    state: &Path,
    job: &mut UpdateJob,
    install_result: Result<(), UpdateError>,
    handoff: Result<Handoff, UpdateError>,
    reopened: Result<Option<String>, UpdateError>,
) -> Result<Completion, UpdateError> {
    let pane_notes = match reopened {
        Ok(notes) => notes,
        Err(error) => {
            let error = if install_result.is_ok() {
                job.message.clear();
                windows::reopen_failure(state, job, error)
            } else {
                windows::unrecorded_reopen_failure(error)
            };
            let error = match handoff {
                Ok(_) => error,
                Err(service) => invalid(format!("{error} {service}")),
            };
            return report_recovery_failure(state, job, error);
        }
    };
    let handoff = handoff.or_else(|error| report_recovery_failure(state, job, error))?;
    install_result.map(|()| Completion {
        handoff,
        pane_notes,
    })
}

pub(super) fn verify_reopened_service(
    recovery: &recovery::Context,
    state: &Path,
    job: &UpdateJob,
    successor: Option<&mut floor::Survivors>,
    windows_ready: bool,
) -> Result<Handoff, UpdateError> {
    let census = recovery
        .census
        .as_ref()
        .ok_or_else(|| invalid("No pre-update census exists; recovery readiness is unverified"))?;
    let absence = (!recovery.shutdown_requested && census.source.is_none())
        .then(|| census.verify_absence().ok())
        .flatten();
    let (receipt, recording_error) = if let Some(absence) = absence {
        (absence, None)
    } else {
        let target = state
            .parent()
            .ok_or_else(|| invalid("Update state has no installation root"))?
            .join("versions")
            .join(&job.version);
        let recorded = if windows_ready {
            census.verify_with_target_retiring(&target, state, &job.id)
        } else {
            census.verify_with_target(&target, state, &job.id)
        };
        match recorded {
            Ok(receipt) => (receipt, None),
            #[cfg(target_os = "linux")]
            Err(error) => (census.verify_with_target_transient(&target)?, Some(error)),
            #[cfg(not(target_os = "linux"))]
            Err(error) => return Err(error),
        }
    };
    if receipt.usable()
        && let Some(successor) = successor
    {
        successor.confirm_successor(&receipt)?;
        successor.record_verified_pauses(&receipt.outcome, |id| census.has_recorded_chat(*id));
    }
    if let Some(error) =
        recording_error.or_else(|| receipt.save(&recovery::outcome_path(state, &job.id)).err())
    {
        return finish_recording_recovery(&receipt, vec![error.to_string()]);
    }
    if matches!(receipt.outcome, recovery::Outcome::NoSource) {
        Ok(Handoff::NoDaemon)
    } else if receipt.usable() {
        Ok(Handoff::Served)
    } else {
        Err(receipt.failure())
    }
}

pub(super) struct ReviewContext {
    from_version: String,
    windows: usize,
}

impl ReviewContext {
    pub(super) fn capture(
        selected_version: &str,
        window_owner_bin: Option<&Path>,
    ) -> Result<Self, UpdateError> {
        let guard = crate::instance::UiUpdateGuard::acquire()?;
        let windows = guard.verified_windows()?;
        let layout = locate(&crate::process::current_executable()?)?;
        if let Some(expected) = window_owner_bin {
            verify_installed_window_owner(&layout, expected, &windows)?;
        }
        let from_version = installed_daemon_owner(&layout)?
            .map(|owner| owner.version)
            .or_else(|| {
                windows
                    .first()
                    .and_then(|window| locate(&window.executable).ok().map(|layout| layout.version))
            })
            .unwrap_or_else(|| selected_version.to_owned());
        Ok(Self {
            from_version,
            windows: windows.len(),
        })
    }

    pub(super) fn apply(&self, mut preview: impact::Preview) -> impact::Preview {
        preview.from_version = self.from_version.clone();
        preview.windows = self.windows;
        preview
    }
}

pub(super) fn verify_installed_window_owner(
    layout: &InstallLayout,
    expected: &Path,
    windows: &[crate::instance::VerifiedWindow],
) -> Result<(), UpdateError> {
    if crate::install_guard::window_owner_bin(&layout.prefix, windows)?.as_deref() != Some(expected)
    {
        return Err(invalid(
            "The application windows changed; review the staged update again",
        ));
    }
    Ok(())
}

// Recover only already-owned providers before publishing the inventory the
// user will consent to. Never expand consent after windows have prepared.
pub(super) fn reconcile_saved_sources(
    destination_protocol: u16,
    replaces_compatible_daemon: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    let guard = crate::instance::UiUpdateGuard::acquire()?;
    let (protocol, proof) = source::inspect_identity(None)?;
    inspect_source_panes_mode(
        &guard,
        proof,
        protocol != destination_protocol || replaces_compatible_daemon,
        true,
    )
}

/// Recovery windows may autostart the old version. Publish failure before
/// allowing that start, rather than keeping the runtime reserved until reopen.
pub(super) fn record_handoff_failure(
    state: &Path,
    job: &mut UpdateJob,
    result: &Result<(), UpdateError>,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    recovery_report: &str,
    prepared_report: &str,
) -> Result<(), UpdateError> {
    if let Err(error) = result {
        record_primary_failure(job, error, recovery_report, prepared_report);
        write_job(state, job)?;
        drop(handoff.take());
    }
    Ok(())
}

/// Print why the update failed, before any rollback or recovery text, so the
/// log always leads with the cause. Call once, where the result is settled.
pub(super) fn announce_primary_failure(result: &Result<(), UpdateError>) {
    if let Err(error) = result {
        eprintln!("{error}");
    }
}

/// Lead the job's message with the failure that stopped the update. Recovery
/// reports are appended to it and never replace it.
pub(super) fn record_primary_failure(
    job: &mut UpdateJob,
    error: &UpdateError,
    recovery_report: &str,
    prepared_report: &str,
) {
    job.phase = if matches!(error, UpdateError::Cancelled) {
        UpdatePhase::Cancelled
    } else {
        UpdatePhase::Failed
    };
    job.confirmation = None;
    job.refusal = error.refusal();
    job.message = error.record_message();
    if !job.message.contains("Ended or stopped:") {
        job.message.push_str(recovery_report);
    }
    if !job.message.contains("Current turns interrupted:") {
        job.message.push_str(prepared_report);
    }
}

/// Settle the reservation before reopening clients. The worker, including a
/// headless update with no windows, owns restarting the selected installation.
pub(super) fn finish_handoff(
    installation: &Installation,
    state: &Path,
    job: &mut UpdateJob,
    result: &mut Result<(), UpdateError>,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    recovery: &recovery::Context,
    survivors: &mut floor::Survivors,
    guard: &crate::instance::UiUpdateGuard,
) -> Result<Handoff, UpdateError> {
    let needed =
        recovery.shutdown_requested || handoff.is_some() || survivors.needs_daemon_recovery();
    if let Err(error) = result {
        record_primary_failure(
            job,
            error,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
    }
    let Some(census) = recovery.census.as_ref() else {
        if needed || result.is_ok() {
            return report_recovery_failure(
                state,
                job,
                invalid(
                    "No pre-update terminal census exists. Readiness and surviving terminals are unverified. Keep saved panes and inspect `cagents --no-start terminal list` before retrying.",
                ),
            );
        }
        record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        )?;
        return Ok(Handoff::Served);
    };
    let outcome_path = recovery::outcome_path(state, &job.id);
    let target = installation.prefix.join("versions").join(&job.version);
    // Persistence is subordinate to restoring service. Keep recording errors
    // separate so disk-full or an unwritable job directory cannot suppress the
    // one permitted start after shutdown has already been requested.
    let mut recording_errors = Vec::new();
    let mut verified = probe_recovery(census, &target, state, &job.id, &mut recording_errors)?;
    #[cfg(target_os = "linux")]
    survivors.observe_restored_work(&verified);
    if !needed
        && census.source.is_none()
        && let Ok(absence) = census.verify_absence()
    {
        // A file-only installation did not remove a daemon. Verified absence
        // is a separate outcome, never readiness or preservation of a service.
        recording_errors.extend(absence.save(&outcome_path).err().map(|e| e.to_string()));
        let recorded = record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
        recording_errors.extend(recorded.err().map(|e| e.to_string()));
        if result.is_ok() {
            job.message = NO_DAEMON_INSTALLED.into();
            recording_errors.extend(write_job(state, job).err().map(|e| e.to_string()));
        }
        if !recording_errors.is_empty() {
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "No daemon was serving, but the update could not record that result: {}",
                    recording_errors.join("; ")
                )),
            );
        }
        return Ok(Handoff::NoDaemon);
    }
    if verified.usable() {
        let saved = verified.save(&outcome_path);
        let recorded = record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
        drop(handoff.take());
        survivors.release_recovery_reservation();
        recording_errors.extend(saved.err().map(|e| e.to_string()));
        recording_errors.extend(recorded.err().map(|e| e.to_string()));
        if require_successor(job, result, survivors, &verified) {
            recording_errors.extend(write_job(state, job).err().map(|e| e.to_string()));
        }
        return finish_recording_recovery(&verified, recording_errors);
    }
    if needed {
        let permission = match census.inspect_restart() {
            Ok(p) => p,
            Err(error) => {
                let receipt = census.unverified(error.to_string())?;
                if let Err(error) = receipt.save(&outcome_path) {
                    eprintln!("Could not save recovery proof: {error}");
                }
                return report_recovery_failure(state, job, receipt.failure());
            }
        };
        if let Some(mut required) = permission.target_required() {
            // This worker cannot consume Prepared. Hand custody back for the
            // explicit target recovery command, closing only our duplicates;
            // never LOCK_UN an open-file description shared with a daemon.
            drop(handoff.take());
            survivors.release_recovery_reservation();
            if let Err(error) = permission.save(&outcome_path) {
                eprintln!("Could not save target recovery request: {error}");
            }
            let original = recovery::census_path(state, &job.id);
            match recovery::pending_command_scope(&original) {
                Ok(Some(scope)) => {
                    if scope.pending.checkpoint_hash != required.checkpoint_digest
                        || scope.pending.source != required.source
                    {
                        return report_recovery_failure(
                            state,
                            job,
                            invalid(
                                "The Prepared checkpoint changed before target recovery; keep the retained evidence and inspect it before recovering",
                            ),
                        );
                    }
                    required.recovery_command = Some(
                        scope
                            .pending
                            .command(&target.join("bin/cagents"), scope.original),
                    );
                }
                Ok(None) => {
                    return report_recovery_failure(
                        state,
                        job,
                        invalid(
                            "The Prepared checkpoint disappeared before target recovery; inspect the retained update evidence before restarting",
                        ),
                    );
                }
                Err(error) => {
                    return report_recovery_failure(
                        state,
                        job,
                        invalid(format!(
                            "The original recovery census could not be retained: {error}. Keep {} and the Prepared checkpoint; the previous build was not restarted",
                            original.display()
                        )),
                    );
                }
            }
            return report_recovery_failure(
                state,
                job,
                UpdateError::TargetRecoveryRequired(Box::new(required)),
            );
        }
    }
    // Protocol rejection or a failed verifier is not proof that the socket is
    // dead. Preserve any listener rather than starting a competing daemon.
    let socket_has_listener = crate::terminal_ipc::daemon_socket_path()
        .ok()
        .is_some_and(|p| crate::descriptor::connect_settled(p).is_ok());
    if verified.has_listener() || socket_has_listener {
        if let Err(error) = verified.save(&outcome_path) {
            eprintln!("Could not save recovery proof: {error}");
        }
        return report_recovery_failure(state, job, verified.failure());
    }
    if needed {
        if let Err(error) = survivors.require_normal_restart() {
            return report_recovery_failure(state, job, error);
        }
        // The restarted daemon refuses to serve beside a half-exited window.
        // Settle windows while this job still holds the startup reservation.
        let settled = guard.settle_committed_windows();
        if let Err(error) = &settled
            && error.kind() != io::ErrorKind::Interrupted
        {
            eprintln!("Restarting the terminal service, but windows could not be checked: {error}");
        }
        let recorded = record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
        drop(handoff.take());
        survivors.release_recovery_reservation();
        if let Err(error) = settled
            && error.kind() == io::ErrorKind::Interrupted
        {
            if let Err(record_error) = recorded {
                eprintln!("Could not record the update failure: {record_error}");
            }
            return report_recovery_failure(state, job, invalid(error.to_string()));
        }
        let cli = installation.prefix.join("current/bin/cagents");
        #[cfg(target_os = "linux")]
        let starting_candidate =
            installed::selected_candidate(&installation.prefix, &target).is_ok();
        #[cfg(target_os = "linux")]
        let cli = if starting_candidate {
            target.join("bin/cagents")
        } else {
            cli
        };
        let mut command = Command::new(&cli);
        command.args(["daemon", "start"]);
        crate::install_guard::sanitize_child_environment(&mut command);
        #[cfg(target_os = "linux")]
        if starting_candidate && supports_workspace_candidate(&cli) {
            command.env(
                crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV,
                target.join("bin/cagentsd"),
            );
        }
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        guard.inherit_for_install(&mut command)?;
        let started = crate::install_guard::wait_daemon_start(
            &mut command,
            crate::install_guard::daemon_start_timeout()?,
        );
        verified = probe_recovery(census, &target, state, &job.id, &mut recording_errors)?;
        #[cfg(target_os = "linux")]
        survivors.observe_restored_work(&verified);
        recording_errors.extend(recorded.err().map(|e| e.to_string()));
        recording_errors.extend(verified.save(&outcome_path).err().map(|e| e.to_string()));
        if !verified.usable() {
            return report_recovery_failure(state, job, verified.failure());
        }
        if let Err(error) = started {
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "The daemon is Ready and its original inventory was verified, but its startup command reported failure: {error}. Run `cagents --no-start daemon status` and inspect the update log before retrying.",
                    error = error.error,
                )),
            );
        }
        require_successor(job, result, survivors, &verified);
        job.message.push_str(
            " The terminal service is ready and its original terminal inventory was verified.",
        );
        recording_errors.extend(write_job(state, job).err().map(|e| e.to_string()));
        finish_recording_recovery(&verified, recording_errors)
    } else {
        if let Err(error) = verified.save(&outcome_path) {
            eprintln!("Could not save recovery proof: {error}");
        }
        report_recovery_failure(state, job, verified.failure())
    }
}

/// Whether the daemon serving after a successful install failed to prove it
/// is the successor this update selected. That is an install failure, as it
/// was when the installer checked it: `result` becomes that failure and the
/// job records it, and the caller still reopens windows from `current`, the
/// build matched to the serving daemon. Returning early instead would leave
/// them to the update guard, which reopens this worker's own, older build.
fn require_successor(
    job: &mut UpdateJob,
    result: &mut Result<(), UpdateError>,
    survivors: &mut floor::Survivors,
    verified: &recovery::Receipt,
) -> bool {
    if result.is_err() {
        return false;
    }
    let Err(error) = survivors.verify_successor(verified) else {
        return false;
    };
    // Lead the log with the cause, as for any other install failure.
    eprintln!("{error}");
    record_primary_failure(
        job,
        &error,
        &survivors.recovery_report(),
        &survivors.prepared_report(),
    );
    *result = Err(error);
    true
}

fn probe_recovery(
    census: &recovery::Census,
    target: &Path,
    state: &Path,
    job_id: &str,
    errors: &mut Vec<String>,
) -> Result<recovery::Receipt, UpdateError> {
    match census.verify_with_target(target, state, job_id) {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            errors.push(error.to_string());
            #[cfg(target_os = "linux")]
            if let Ok(receipt) = census.verify_with_target_transient(target) {
                return Ok(receipt);
            }
            census.unobserved(&error)
        }
    }
}

pub(super) fn recording_error_before_reopen(
    recovered: Result<Handoff, UpdateError>,
) -> Result<Option<UpdateError>, UpdateError> {
    match recovered {
        Ok(_) => Ok(None),
        Err(error @ UpdateError::RecoveryUnrecorded { .. }) => Ok(Some(error)),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
pub(super) fn supports_workspace_candidate(cli: &Path) -> bool {
    let mut probe = Command::new(cli);
    probe.args(["daemon", "start", "--help"]);
    crate::install_guard::sanitize_child_environment(&mut probe);
    // SAFETY: the probe takes no authority from this worker.
    unsafe { probe.pre_exec(crate::daemon::seal_inherited_descriptors) };
    let help = bounded_command(
        &mut probe,
        "Checking managed daemon startup support",
        SMALL_ASSET_LIMIT,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .and_then(|mut output| {
        let mut help = String::new();
        output.read_to_string(&mut help)?;
        Ok(help)
    });
    match help {
        Ok(help) => help
            .lines()
            .any(|line| line.trim() == crate::install_guard::INSTALL_CANDIDATE_DAEMON_HELP),
        Err(error) => {
            eprintln!(
                "Starting without the optional workspace marker because the capability check failed. {error}"
            );
            false
        }
    }
}
