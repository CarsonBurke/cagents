//! Execute the update against a verified installation already on disk.

use super::*;
#[cfg(target_os = "linux")]
use crate::update::worker::supports_workspace_candidate;
use crate::update::worker::{
    ReviewContext, announce_primary_failure, finish_handoff, finish_reopening_windows,
    reconcile_saved_sources, recording_error_before_reopen, verify_installed_window_owner,
    verify_reopened_service,
};

pub(in crate::update) enum Origin<'a> {
    Window,
    Terminal { window_owner_bin: Option<&'a Path> },
}

pub(in crate::update) fn perform(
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
    let (source_protocol, _) = source::inspect_identity(None)?;
    // Retain the exact installation boundary even for an older source.
    let source_owner = installed_daemon_owner(&layout)?;
    if layout.version_root != root {
        return Err(invalid(
            "the installed candidate changed; inspect the installation again",
        ));
    }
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
    let selected_version = selection
        .current
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(unsupported_install)?;
    let context = ReviewContext::capture(selected_version, window_owner_bin)?;
    let (confirmed, drain) = confirmation::wait_draining(state, job, terminal, |policy| {
        Ok(context.apply(observe(policy)?.with_inspection(&inspection)))
    })?;
    let mut recovery = recovery::Context::default();
    recovery.capture(state, job)?;
    let mut guard = crate::instance::UiUpdateGuard::acquire()?;
    // The launch fence now holds new work, as the drain did until here.
    drop(drain);
    confirmation::check_cancelled(state, job)?;
    if let Some(expected) = window_owner_bin {
        verify_installed_window_owner(&layout, expected, &guard.verified_windows()?)?;
    }
    #[cfg(target_os = "linux")]
    guard.capture_window_displays()?;
    let native_startup_verified = windows::verify_candidate(
        state,
        job,
        guard.has_running_windows()?,
        &cancellation,
        || before.open_ui(root),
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
        if !confirmed.covers(&context.apply(latest))
            || candidate.digest().map_err(io::Error::other)? != staged.identity.digest
        {
            return Err(invalid(
                "The installed build or session ownership changed during pane inspection; existing windows were kept open",
            ));
        }
    }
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
        !parks_successor && confirmed.daemon.is_none() && supports_workspace_candidate(&cli);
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
            invalid(format!("The replacement terminal service could not start. Your current workspace is still open. {error}"))
        })?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[cfg(target_os = "macos")]
    if standby.is_some() {
        ready_plan::require_no_activation()?;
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
                original_image = Some(ready_plan::SourceImage::capture(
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
                    "The replacement did not receive the terminal service lease",
                ));
            }
            let receipt = survivors.recovery_receipt();
            #[cfg(target_os = "macos")]
            let ready_plan = receipt
                .filter(|receipt| receipt.is_ready())
                .map(|receipt| {
                    ready_plan::record(
                        state,
                        job,
                        receipt,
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
                    tracing::warn!(
                        target: "cagents::update::installed",
                        %error,
                        "retrying the exact installed successor before restoration began"
                    );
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
                    "The replacement terminal service did not confirm startup: {error}"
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
        "Preparing terminal service recovery",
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
            || (selected == candidate.version_root
                && link == Path::new("versions").join(&candidate.version))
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

pub(in crate::update) fn restore_current(
    prefix: &Path,
    candidate: &Path,
    previous: &Path,
) -> Result<(), UpdateError> {
    selected_candidate(prefix, candidate)?;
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

/// A compatible protocol is not proof that the daemon already runs the
/// selected executable. Replacing an older installed build still needs its
/// exact impact, consent and ordinary checkpoint; never use the candidate's
/// compatible-handshake fallback to turn a failed inspection into UI-only.
pub(super) fn observe_installed_source(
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
        labels: Default::default(),
        editors: crate::install_guard::editor_companions(),
        candidate: staged.identity.clone(),
        replaces_daemon: true,
        daemon: Some(daemon),
    })
}

pub(super) fn wait_for_daemon_start(
    command: &mut Command,
    timeout: Duration,
    state: &Path,
    job: &mut UpdateJob,
) -> Result<(), crate::install_guard::DaemonStartError> {
    crate::install_guard::wait_daemon_start_with_progress(command, timeout, || {
        report_overdue_startup(state, job)
    })
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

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
}
