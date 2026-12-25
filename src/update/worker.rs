//! Detached update worker execution, handoff, rollback, and installer runner.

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
    #[cfg(target_os = "linux")]
    takeover::forget(job_id);
    #[cfg(target_os = "macos")]
    if outcome.is_err() {
        drop(survivors);
        drop(handoff);
        restart_selected_after_worker(&installation, &state, &job, _lock);
    }
    outcome
}

#[cfg(target_os = "macos")]
pub(super) fn restart_selected_after_worker(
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
        Err(error) => {
            eprintln!("Could not verify the selected background service restart: {error}")
        }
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
    let outcomes = survivors.in_flight_outcomes(unattached);
    if !outcomes.is_empty() {
        job.in_flight = outcomes;
    }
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

pub(super) fn completion_message(
    result: &Result<Completion, UpdateError>,
    job: &UpdateJob,
    settled_failure: bool,
) -> String {
    match result {
        Ok(Completion {
            handoff,
            pane_notes,
        }) => {
            let message = match handoff {
                Handoff::NoDaemon => NO_DAEMON_INSTALLED.into(),
                Handoff::Served => "Update installed; saved windows reopened".into(),
                #[cfg(target_os = "linux")]
                Handoff::Replaced => format!("Updated to cagents {}", job.version),
            };
            match pane_notes {
                Some(notes) => format!("{message}\n\n{notes}"),
                None => message,
            }
        }
        Err(_) if settled_failure => job.message.clone(),
        Err(error) => error.record_message(),
    }
}

/// What the serving daemon recorded of the conversations its restore could
/// not reattach. A record that can't be read reports none: the fates it
/// would refine are still the reviewed ones.
pub(super) fn unattached_after_update(
    #[cfg(target_os = "linux")] source: &crate::model::HostSessionProof,
) -> Vec<crate::upgrade::handoff::UnattachedSummary> {
    let read = || {
        let Some(store) = crate::upgrade::handoff::Store::existing()? else {
            return Ok(Vec::new());
        };
        #[cfg(target_os = "linux")]
        return store.unattached_from(source);
        #[cfg(not(target_os = "linux"))]
        store.unattached()
    };
    read().unwrap_or_else(|error| {
        eprintln!("Could not read the chats the update could not reattach: {error}");
        Vec::new()
    })
}

pub(super) fn perform_update(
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
    let target_root = installation.prefix.join("versions").join(&release.version);
    let target_daemon = target_root.join("bin/cagentsd");
    let supports_prepared = preflight_candidate_preparation(&installer).is_ok();
    let archive_digest = crate::digest::hex(&release.archive.sha256);
    // Extract the verified release ONCE while windows remain open and
    // interactive, then probe the CLI, daemon digest, and first-frame UI
    // directly from the prepared tree instead of re-decompressing the tarball.
    let (staged, daemon_digest, prepared_ui_digest) = if supports_prepared {
        let guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
        let logged = fs::metadata(&job.log_path).map_or(0, |log| log.len());
        run_installer(
            installation,
            &release,
            &installer,
            &archive,
            &checksums,
            false,
            &guard,
            None,
            &job.id,
            survivors,
            true,
            false,
        )
        .map_err(|error| match installer_reason(&job.log_path, logged) {
            Some(reason) => invalid(format!("The release could not be prepared: {reason}")),
            None => error,
        })?;
        let (cli_file, _) =
            candidate::open_prepared_binary(&target_root.join("bin/cagents"), None)?;
        let staged = candidate::Staged::from_file(
            cli_file,
            release.version.clone(),
            archive_digest,
            &cancellation,
        )?;
        let (_, daemon_digest) = candidate::open_prepared_binary(&target_daemon, None)?;
        let (_, ui_digest) =
            candidate::open_prepared_binary(&target_root.join("bin/cagents-ui"), None)?;
        drop(guard);
        (staged, daemon_digest, Some(ui_digest))
    } else {
        let (staged, daemon_digest) =
            candidate::Staged::from_archive(&release, &archive, &cancellation)?;
        (staged, daemon_digest, None)
    };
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
            if confirmed.replaces_daemon {
                // Recovery may need to carry high-numbered descriptors through the
                // release installer. Establish its shell support before the source
                // receives any shutdown request.
                preflight_recovery_shell(Path::new("/bin/bash"))?;
                if !supports_prepared {
                    preflight_candidate_preparation(&installer)?;
                }
            }
            let mut recovery = recovery::Context::default();
            // Recorded again once the windows stand still; one that can't be
            // recorded ends the update before it asks anything of them.
            recovery.capture(state, job)?;
            let mut guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
            // The launch fence now holds new work, as the drain did until here.
            drop(drain);
            confirmation::check_cancelled(state, job)?;
            #[cfg(target_os = "linux")]
            guard.capture_window_displays()?;
            if !verified_native_startup {
                verified_native_startup = windows::verify_candidate(
                    state,
                    job,
                    guard.has_running_windows()?,
                    &cancellation,
                    || {
                        if let Some(expected_ui_digest) = prepared_ui_digest.as_deref() {
                            candidate::open_prepared_binary(
                                &target_root.join("bin/cagents-ui"),
                                Some(expected_ui_digest),
                            )
                            .map(|(file, _)| file)
                        } else {
                            candidate::archive_binary(
                                &release,
                                &archive,
                                "cagents-ui",
                                &cancellation,
                            )
                        }
                    },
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
    // The build these windows run, to return to if the new one cannot open.
    let previous = installation.prefix.join("current").canonicalize()?;
    // The daemon serving these windows; one still serving after the install
    // is one they already spoke to, whichever version directory it runs from.
    let daemon_before = crate::daemon::running_executable().ok().flatten();
    #[cfg(target_os = "linux")]
    let mut candidate_launch_dispatched = false;
    let mut install_result = (|| {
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
            "Saving chats and terminals and switching the installation",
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
            supports_prepared,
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
pub(super) fn restore_previous_build(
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
        let guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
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

/// Invoke only the matched host implementation: SQLite stays out of the CLI
/// graph, and an older helper must refuse its unknown option before admission.
pub(crate) fn inspect_source_panes(
    guard: &crate::instance::UiUpdateGuard,
    proof: Option<crate::model::HostSessionProof>,
    require_resumable: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    inspect_source_panes_mode(guard, proof, require_resumable, false)
}

pub(super) fn write_job_log(job: &UpdateJob, line: &str) {
    if let Ok(mut file) = OpenOptions::new().append(true).open(&job.log_path) {
        let _ = writeln!(file, "{line}");
    } else {
        eprintln!("{line}");
    }
}

/// How long the windows may take to get ready for an update.
pub(super) const WINDOW_WAIT: Duration = Duration::from_secs(45);

/// Has every window save itself and stand still, which `windows` waits for.
/// One that isn't ready, as while a dialog is open in it, has a moment to get
/// there: the person has confirmed the update by now, and may not see that
/// window. It can still be used until then, so `record` takes the sessions to
/// look for after the update only now: one closed meanwhile isn't missing.
pub(super) fn prepare_windows(
    state: &Path,
    job: &mut UpdateJob,
    windows: impl FnOnce(
        &mut dyn FnMut(&str) -> Result<(), UpdateError>,
    ) -> Result<Vec<String>, UpdateError>,
    record: impl FnOnce(&Path, &UpdateJob) -> Result<(), UpdateError>,
) -> Result<Vec<String>, UpdateError> {
    let mut said = String::new();
    let slots = windows(&mut |reason| {
        confirmation::check_cancelled(state, job)?;
        if said != reason {
            said = reason.to_owned();
            let message = format!("Waiting for a window. {reason}");
            set_phase(state, job, UpdatePhase::ClosingWindows, &message)?;
        }
        Ok::<_, UpdateError>(())
    })?;
    if !said.is_empty() {
        set_phase(
            state,
            job,
            UpdatePhase::ClosingWindows,
            "Saving and closing all application windows",
        )?;
    }
    record(state, job)?;
    Ok(slots)
}

/// Confirm the update impact, prepare windows, and re-inspect source panes.
/// Shrinking or settling churn proceeds without interruption; widening impact
/// records the exact uncovered delta in the job log, releases prepared windows,
/// and returns to `AwaitingConfirmation` with the delta shown instead of
/// failing the job. So does a window that never gets ready, with its reason,
/// unless the update was started from a terminal. That review treats turns as
/// the last answer chose to.
pub(super) fn confirm_and_inspect_panes<O, I, T>(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    observer: &mut O,
    mut inspection: I,
    mut observe_review: impl FnMut(&mut O, impact::Policy, &I) -> Result<impact::Preview, UpdateError>,
    mut prepare_and_inspect: impl FnMut(
        &mut O,
        &mut UpdateJob,
        &impact::Preview,
        confirmation::Drain,
    ) -> Result<(impact::Preview, I, T), UpdateError>,
) -> Result<(impact::Preview, I, T), UpdateError> {
    let mut review_notice: Option<String> = None;
    let mut chosen = confirmation::DEFAULT_POLICY;
    loop {
        let (confirmed, drain) = confirmation::wait_draining_with_notice(
            state,
            job,
            terminal,
            chosen,
            review_notice.take(),
            |policy| {
                // The service may be gone from the review that is confirmed,
                // so its preview need not say.
                chosen = policy;
                observe_review(observer, policy, &inspection)
            },
        )?;
        let (latest, next_inspection, prepared) =
            match prepare_and_inspect(observer, job, &confirmed, drain) {
                Ok(prepared) => prepared,
                // Nothing has closed yet, and the windows already prepared
                // were let go with the guard. A terminal shows no window's
                // review, so there the update ends and says why.
                Err(error) => {
                    let Some(reason) = error.window_refusal().filter(|_| !terminal) else {
                        return Err(error);
                    };
                    write_job_log(job, &format!("{error}; returning to review"));
                    windows::forget_slots(state, job);
                    review_notice = Some(format!("A window isn't ready to update. {reason}"));
                    continue;
                }
            };
        if let Some(gap) = pane_inspection_gap(&confirmed, &latest) {
            write_job_log(
                job,
                &format!(
                    "Chats or terminals changed during pane inspection ({gap}); existing windows were kept open and returning to review"
                ),
            );
            drop(prepared);
            windows::forget_slots(state, job);
            inspection = next_inspection;
            review_notice = Some(format!(
                "Chats or terminals changed during pane inspection; review the update again: {gap}"
            ));
            continue;
        }
        return Ok((confirmed, next_inspection, prepared));
    }
}

/// Check whether post-window-preparation pane inspection still remains covered
/// by `confirmed` consent. Benign background churn (finished turns, idle actor
/// retirement, closed tabs, cleared blockers, or new non-blocking sessions that
/// continue/resume cleanly) does not abort the update; any newly blocking,
/// newly disrupted, or owner-changed session returns the specific gap so callers
/// can log it and return to review.
pub(super) fn pane_inspection_gap(
    confirmed: &impact::Preview,
    observed: &impact::Preview,
) -> Option<String> {
    if confirmed.covers(observed) {
        return None;
    }
    if confirmed.candidate != observed.candidate {
        return Some(
            if confirmed.candidate.version != observed.candidate.version {
                format!(
                    "the target update build changed from {} to {}",
                    confirmed.candidate.version, observed.candidate.version
                )
            } else {
                format!(
                    "the target update build {} changed",
                    confirmed.candidate.version
                )
            },
        );
    }
    if confirmed.replaces_daemon != observed.replaces_daemon {
        return Some("whether the update replaces the background service changed".into());
    }
    let label_for = |id: &crate::model::TerminalId| {
        observed
            .labels
            .names
            .get(id)
            .or_else(|| confirmed.labels.names.get(id))
            .cloned()
            .unwrap_or_else(|| id.to_string())
    };
    // Reject any newly blocked console capability.
    for (id, review) in &observed.labels.details.console_capabilities {
        if review.capability == source_inspection::ConsoleCapability::Blocked
            && !confirmed
                .labels
                .details
                .console_capabilities
                .get(id)
                .is_some_and(|prev| {
                    prev.capability == source_inspection::ConsoleCapability::Blocked
                })
        {
            return Some(format!(
                "console {} became blocked for update",
                label_for(id)
            ));
        }
    }
    // Reject any newly stopped panes or windows beyond those already reviewed.
    for pane in &observed.stopped {
        if !confirmed.stopped.iter().any(|prev| {
            prev.pane == pane.pane
                && prev.kind == pane.kind
                && prev.reason == pane.reason
                && prev.recovery == pane.recovery
        }) {
            return Some(format!(
                "pane \"{}\" would now be stopped: {}",
                pane.label, pane.reason
            ));
        }
    }
    for window in &observed.stopped_windows {
        if !confirmed.stopped_windows.iter().any(|prev| {
            prev.window == window.window
                && prev.reason == window.reason
                && prev.recovery == window.recovery
        }) {
            return Some(format!(
                "window {} would now be stopped: {}",
                window.window, window.reason
            ));
        }
    }
    match (&confirmed.daemon, &observed.daemon) {
        (None, None) => None,
        (None, Some(_)) => Some("the background service became active since review".into()),
        (Some(_), None) => Some("the background service stopped since review".into()),
        (Some(prev), Some(cur)) => {
            if prev.policy != cur.policy || prev.capability.proof != cur.capability.proof {
                return prev.uncovered(cur);
            }
            // Blockers disappearing is benign; a newly introduced blocker requires review.
            if let Some(blocker) = cur
                .blockers
                .iter()
                .find(|blocker| !prev.blockers.contains(blocker))
            {
                return Some(format!("new update blocker: {blocker}"));
            }
            // Reject duplicate (id, kind) entries in observed sessions.
            let mut seen = std::collections::BTreeSet::new();
            for session in &cur.sessions {
                if !seen.insert((session.id, session.kind)) {
                    return Some(format!("{} was reported more than once", session.title));
                }
            }
            // Partition observed sessions into those already reviewed (validated
            // through DaemonImpact::uncovered so every consent invariant—identity,
            // input_only_consent, agent-run warnings, subagents—stays intact)
            // and newly appeared sessions (only benign Continues/Resumes with
            // no unconfirmed agent-run warning and no interrupted subagents).
            let prev_keys: std::collections::BTreeSet<_> = prev
                .sessions
                .iter()
                .map(|session| (session.id, session.kind))
                .collect();
            let mut cur_existing_sessions = Vec::new();
            for session in &cur.sessions {
                if prev_keys.contains(&(session.id, session.kind)) {
                    cur_existing_sessions.push(session.clone());
                } else if !matches!(
                    session.disposition,
                    impact::Disposition::Continues | impact::Disposition::Resumes
                ) || session.reason.unconfirmed_agent_run()
                    || !session.interrupted_subagents.is_empty()
                {
                    return Some(format!(
                        "new chat or terminal {} requires review ({}: {})",
                        session.title,
                        session.disposition.label(),
                        session.reason
                    ));
                }
            }
            let cur_existing_keys: std::collections::BTreeSet<_> = cur_existing_sessions
                .iter()
                .map(|session| (session.id, session.kind))
                .collect();
            let mut prev_subset = prev.clone();
            prev_subset
                .sessions
                .retain(|session| cur_existing_keys.contains(&(session.id, session.kind)));
            prev_subset.blockers.clone_from(&cur.blockers);
            let mut cur_existing = cur.clone();
            cur_existing.sessions = cur_existing_sessions;
            prev_subset.uncovered(&cur_existing)
        }
    }
}

#[cfg(test)]
pub(super) fn pane_inspection_remains_covered(
    confirmed: &impact::Preview,
    observed: &impact::Preview,
) -> bool {
    pane_inspection_gap(confirmed, observed).is_none()
}

// Recover only already-owned providers before publishing the inventory the
// user will consent to. Never expand consent after windows have prepared.
pub(super) fn reconcile_saved_sources(
    destination_protocol: u16,
    replaces_compatible_daemon: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    let guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
    let (protocol, proof) = source::inspect_identity(None)?;
    inspect_source_panes_mode(
        &guard,
        proof,
        protocol != destination_protocol || replaces_compatible_daemon,
        true,
    )
}

pub(super) fn inspect_source_panes_mode(
    guard: &crate::instance::UiUpdateGuard,
    proof: Option<crate::model::HostSessionProof>,
    require_resumable: bool,
    reconcile_retained: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    let (protocol, proof) = source::inspect_identity(proof.as_ref())?;
    let helper = crate::companion::Product::Daemon.beside(&crate::process::current_executable()?)?;
    let before = fs::symlink_metadata(&helper)?;
    if !before.is_file()
        || !crate::install_guard::trusted_executable_owner(before.uid())
        || before.mode() & 0o022 != 0
    {
        return Err(invalid(
            "The matched source inspector is unavailable; source windows remain usable",
        ));
    }
    let request = crate::install_guard::SourceInspectionRequest {
        protocol,
        proof,
        require_resumable,
        reconcile_retained,
    };
    let mut command = Command::new(&helper);
    crate::install_guard::sanitize_child_environment(&mut command);
    command.args([
        "--inspect-upgrade-source",
        &serde_json::to_string(&request)?,
    ]);
    guard.inherit_for_install(&mut command)?;
    let output = bounded_command(
        &mut command,
        "source pane inspection (windows remain open)",
        JOB_STATE_LIMIT,
        Duration::from_secs(35),
        &CancellationToken::new(),
    )?;
    let after = fs::symlink_metadata(helper)?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
    {
        return Err(invalid(
            "The source inspector changed during inspection; source windows remain usable",
        ));
    }
    let result: Result<source_inspection::SourceInspection, String> = read_json(output)?;
    let inspection = result.map_err(invalid)?;
    let (current_protocol, current_proof) = source::inspect_identity(request.proof.as_ref())?;
    if current_protocol != request.protocol || current_proof != request.proof {
        return Err(invalid(
            "Source ownership changed during pane inspection; source windows remain usable",
        ));
    }
    Ok(inspection)
}

/// Probe only a fixed, owned companion beside an authenticated editor process.
/// No daemon startup command or inherited installer authority is passed.
pub(crate) fn companion_protocol(executable: &Path) -> Result<u16, UpdateError> {
    owned_cli_protocol(
        executable,
        CEDITOR_COMPANION,
        "editor companion protocol check",
    )
}

pub(super) const CEDITOR_COMPANION: &str = "Ceditor's companion";

pub(crate) fn owned_cli_protocol(
    executable: &Path,
    subject: &str,
    operation: &'static str,
) -> Result<u16, UpdateError> {
    let mut command = Command::new(executable);
    command.args(["--json", "daemon", "protocol-version"]);
    let envelope = companion_read(command, subject, operation, &CancellationToken::new(), None)?;
    envelope
        .get("data")
        .and_then(|data| data.get("protocol_version"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u16::try_from(version).ok())
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid(format!("{subject} did not report a valid protocol")))
}

pub(crate) fn companion_identity(
    executable: &Path,
) -> Result<(String, Option<String>), UpdateError> {
    // `daemon status` reports the compiled instance even when stopped. Give it
    // a fresh nonexistent runtime, so it cannot contact production or start a
    // service. This also works with older unmarked companion sets.
    let isolated = std::env::temp_dir().join(format!(
        "cagents-namespace-inspect-{}",
        uuid::Uuid::new_v4()
    ));
    let mut command = Command::new(executable);
    command
        .args(["--json", "daemon", "status"])
        .env("XDG_RUNTIME_DIR", isolated);
    let envelope = companion_read(
        command,
        CEDITOR_COMPANION,
        "editor companion instance check",
        &CancellationToken::new(),
        None,
    )?;
    match envelope
        .get("data")
        .and_then(|data| data.get("instance"))
        .and_then(serde_json::Value::as_str)
    {
        Some(instance @ ("production" | "development")) => Ok((
            instance.into(),
            envelope
                .get("data")
                .and_then(|data| data.get("cli_version"))
                .and_then(serde_json::Value::as_str)
                .filter(|version| !version.is_empty())
                .map(str::to_owned),
        )),
        _ => Err(invalid(
            "Ceditor's companion has no verifiable application instance",
        )),
    }
}

pub(super) fn companion_read(
    mut command: Command,
    subject: &str,
    operation: &'static str,
    cancellation: &CancellationToken,
    expected: Option<&fs::Metadata>,
) -> Result<serde_json::Value, UpdateError> {
    let before = fs::symlink_metadata(command.get_program())?;
    if !before.is_file()
        || !crate::install_guard::trusted_executable_owner(before.uid())
        || before.mode() & 0o022 != 0
    {
        return Err(invalid(format!("{subject} is not an owned executable")));
    }
    if expected.is_some_and(|expected| !same_companion_executable(expected, &before)) {
        return Err(invalid(format!("{subject} changed before preflight")));
    }
    crate::install_guard::sanitize_child_environment(&mut command);
    command.env_remove(crate::agent_execution::AUTHORITY_ENV);
    let output = bounded_command(
        &mut command,
        operation,
        SMALL_ASSET_LIMIT,
        Duration::from_secs(5),
        cancellation,
    )?;
    let after = fs::symlink_metadata(command.get_program())?;
    if !same_companion_executable(&before, &after) {
        return Err(invalid(format!("{subject} changed during preflight")));
    }
    read_json(output)
}

pub(super) fn same_companion_executable(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
        && before.uid() == after.uid()
        && before.mode() == after.mode()
}

pub(super) fn observe_impact(
    candidate: &impact::Candidate,
    policy: impact::Policy,
) -> Result<impact::Preview, UpdateError> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let mut client = match source::Client::connect(&socket) {
        Ok(client) => Some(client),
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            let paths = crate::daemon::RuntimePaths::discover()
                .map_err(|error| invalid(error.to_string()))?;
            if crate::daemon::HostLease::is_held(&paths)
                .map_err(|error| invalid(error.to_string()))?
            {
                return Err(invalid(
                    "The background service is starting or stopping; retry the update preview shortly",
                ));
            }
            None
        }
        Err(error) => return Err(invalid(error.to_string())),
    };
    let replaces_daemon = client
        .as_ref()
        .is_some_and(|client| candidate.protocol != client.protocol());
    let daemon = if replaces_daemon {
        Some(
            client
                .as_mut()
                .expect("connected above")
                .upgrade_impact(policy)
                .map_err(|error| invalid(error.to_string()))?,
        )
    } else {
        None
    };
    let running_commands = client
        .as_mut()
        .zip(daemon.as_ref())
        .map(|(client, daemon)| client.running_commands(daemon))
        .unwrap_or_default();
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
        candidate: candidate.clone(),
        replaces_daemon,
        daemon,
    })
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
                    "No background service was serving, but the update could not record that result: {}",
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
        let permission = match census.inspect_restart(None) {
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
            eprintln!(
                "Restarting the background service, but windows could not be checked: {error}"
            );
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
                    "The background service is Ready and its original inventory was verified, but its startup command reported failure: {error}. Run `cagents --no-start daemon status` and inspect the update log before retrying.",
                    error = error.error,
                )),
            );
        }
        require_successor(job, result, survivors, &verified);
        job.message.push_str(
            " The background service is ready and its original terminal inventory was verified.",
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
pub(super) fn require_successor(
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

pub(super) fn probe_recovery(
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

pub(super) fn finish_recording_recovery(
    verified: &recovery::Receipt,
    errors: Vec<String>,
) -> Result<Handoff, UpdateError> {
    if errors.is_empty() {
        Ok(Handoff::Served)
    } else if let recovery::Outcome::Usable { serving, .. } = &verified.outcome {
        Err(UpdateError::RecoveryUnrecorded {
            serving: Box::new(serving.clone()),
            detail: errors.join("; "),
        })
    } else {
        Err(invalid(format!(
            "{} Could not record recovery: {}",
            verified.failure(),
            errors.join("; ")
        )))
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

pub(super) fn report_recovery_failure<T>(
    state: &Path,
    job: &mut UpdateJob,
    error: UpdateError,
) -> Result<T, UpdateError> {
    job.phase = UpdatePhase::Failed;
    job.confirmation = None;
    if !job.message.is_empty() {
        job.message.push(' ');
    }
    job.message.push_str(&error.to_string());
    if let Err(record_error) = write_job(state, job) {
        eprintln!("Could not record update failure: {record_error}. {error}");
    }
    Err(error)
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
            "The update needs /bin/bash to preserve recovery ownership: {error}. The background service and its panes are still running; nothing was changed in the installation"
        ))
    })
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
        "Checking managed background service startup support",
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
        "This release installer cannot retain a recovery target before shutdown: {error}. The background service and its panes are still running; choose a release with prepared-candidate support"
    )))
}

/// Why the installer stopped, as the last thing it said in the job's log
/// after its first `from` bytes: a disk too full for the release, for one,
/// which the person can put right without reading the log.
pub(super) fn installer_reason(log: &Path, from: u64) -> Option<String> {
    const LONGEST: u64 = 64 * 1024;
    let mut log = File::open(log).ok()?;
    let start = from.max(log.metadata().ok()?.len().saturating_sub(LONGEST));
    log.seek(SeekFrom::Start(start)).ok()?;
    let mut said = Vec::new();
    log.take(LONGEST).read_to_end(&mut said).ok()?;
    String::from_utf8_lossy(&said)
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("cagents-install: "))
        .map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_installer(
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
    use_prepared_candidate: bool,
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
    } else {
        if use_prepared_candidate {
            command.args(["--prepared-candidate", job_id]);
        }
        if restart_daemon {
            command.arg("--restart-daemon");
        }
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

pub(super) fn set_phase(
    state: &Path,
    job: &mut UpdateJob,
    phase: UpdatePhase,
    message: &str,
) -> Result<(), UpdateError> {
    job.phase = phase;
    job.message = message.into();
    write_job(state, job)
}
