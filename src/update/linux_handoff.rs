//! Finish the update accepted by the replacement daemon in the user's launch context.
use super::{
    floor::{RecordedWork, WorkRestore, interrupted_turns_report},
    *,
};
use crate::digest::sha256_hex;
use crate::{
    daemon::holder_registry::Process,
    descriptor_frame::{FrameByteOrder, receive_json_with_fds_until, send_json_with_fds_until},
    instance::{UiUpdateGuard, WindowRestorePolicy},
    model::HostSessionProof,
    pinned_process::PinnedProcess,
    upgrade::handoff::Phase,
};
use std::os::{
    fd::{AsFd, BorrowedFd},
    unix::net::UnixStream,
};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Handoff {
    job: String,
    worker: Process,
    finisher: Option<Process>,
    request_digest: String,
    census_digest: String,
    source: HostSessionProof,
    checkpoint_digest: String,
    checkpoint_phase: Phase,
    target: PathBuf,
    build: installed::Stamp,
    windows: Vec<String>,
    restore_policy: WindowRestorePolicy,
    accepted: Option<Acceptance>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Acceptance {
    proof: HostSessionProof,
    process: Process,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationWork<Entries> {
    handoff_digest: String,
    entries: Entries,
}

fn work_artifact(job: &str) -> String {
    format!("{job}.linux-handoff-work.json")
}

fn artifact(job: &str) -> String {
    format!("{job}.linux-handoff.json")
}

fn request(state: &Path, job: &str) -> Result<Vec<u8>, UpdateError> {
    read_private(&state.join(format!("{job}.request")), SMALL_ASSET_LIMIT)
}

fn request_digest(request: &[u8]) -> String {
    sha256_hex(request)
}

impl Handoff {
    fn read(state: &Path, job: &UpdateJob) -> Result<Option<Self>, UpdateError> {
        if job.phase != UpdatePhase::Installing {
            return Ok(None);
        }
        if uuid::Uuid::parse_str(&job.id).is_err() {
            return Err(invalid("Invalid update handoff job"));
        }
        let handoff: Self = match read_private(&state.join(artifact(&job.id)), JOB_STATE_LIMIT) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if handoff.job != job.id || !handoff.source.is_complete() {
            return Err(invalid(
                "The retained handoff belongs to a different update",
            ));
        }
        let slots: std::collections::BTreeSet<_> = handoff.windows.iter().collect();
        if slots.len() != handoff.windows.len() {
            return Err(invalid(
                "The approved handoff contains duplicate window slots",
            ));
        }
        for slot in slots {
            crate::instance::validate_window_slot(slot)?;
        }
        Ok(Some(handoff))
    }

    fn verify_target(&self, layout: &InstallLayout, state: &Path) -> Result<(), UpdateError> {
        let request = request(state, &self.job)?;
        if request_digest(&request) != self.request_digest {
            return Err(invalid("The approved update request changed"));
        }
        let current = match serde_json::from_slice::<UpdateRequest>(&request)? {
            UpdateRequest::Release(_) | UpdateRequest::ReleaseFromTerminal(_) => {
                // The signed archive checks the entire tree. Preserve the
                // core stamp exchanged between workers from different builds.
                layout.validated_programs()?;
                installed::core_stamp(&layout.version_root)?
            }
            UpdateRequest::Installed { .. } | UpdateRequest::InstalledFromTerminal { .. } => {
                installed::stamp(&layout.version_root)?
            }
        };
        if self.target != layout.version_root.join("bin/cagentsd") || current != self.build {
            return Err(invalid("The approved replacement executable changed"));
        }
        Ok(())
    }

    fn census(&self, state: &Path) -> Result<recovery::Census, UpdateError> {
        let census = recovery::Census::load(&recovery::census_path(state, &self.job))?;
        if census.transaction != self.job
            || census.source.as_ref() != Some(&self.source)
            || census.digest()? != self.census_digest
            || request_digest(&request(state, &self.job)?) != self.request_digest
        {
            return Err(invalid(
                "The approved update request or original census changed",
            ));
        }
        Ok(census)
    }

    fn work_scope(&self) -> Result<String, UpdateError> {
        // These fields are fixed before the finisher is spawned, so disk
        // persistence cannot consume its existing frame receive deadline.
        Ok(request_digest(&serde_json::to_vec(&(
            &self.job,
            &self.worker,
            &self.request_digest,
            &self.census_digest,
            &self.source,
            &self.checkpoint_digest,
            self.checkpoint_phase,
            &self.target,
            &self.build,
        ))?))
    }

    fn save_work(&self, state: &Path, work: &[RecordedWork]) -> Result<[u8; 32], UpdateError> {
        let saved = serde_json::value::to_raw_value(&ConversationWork {
            handoff_digest: self.work_scope()?,
            entries: work,
        })?;
        if saved.get().len() as u64 >= JOB_STATE_LIMIT {
            return Err(invalid("The update chat report exceeds its size limit"));
        }
        write_state_file(state, &work_artifact(&self.job), &saved)?;
        Ok(work_digest(saved.get().as_bytes()))
    }

    fn read_work(
        &self,
        state: &Path,
        expected: [u8; 32],
    ) -> Result<Vec<RecordedWork>, UpdateError> {
        let bytes = read_private(&state.join(work_artifact(&self.job)), JOB_STATE_LIMIT)?;
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        if work_digest(bytes) != expected {
            return Err(invalid("The original worker's chat report changed"));
        }
        let saved: ConversationWork<Vec<RecordedWork>> = serde_json::from_slice(bytes)?;
        if saved.handoff_digest != self.work_scope()? {
            return Err(invalid("The chat report belongs to a different handoff"));
        }
        Ok(saved.entries)
    }

    fn original_work(
        &self,
        state: &Path,
        expected: Option<[u8; 32]>,
    ) -> Result<Vec<RecordedWork>, UpdateError> {
        if let Some(expected) = expected {
            return self.read_work(state, expected);
        }
        // A previous worker can hand off a checkpoint without this report.
        // Its acknowledged census can supply what was underway, but not the
        // worker's actions or the reviewed dispositions.
        let Some(store) = crate::upgrade::handoff::Store::existing().map_err(invalid)? else {
            return Ok(Vec::new());
        };
        let Some(census) = crate::upgrade::recovery::acknowledged_conversation_census(
            &store.path,
            &self.checkpoint_digest,
            &self.source,
            &self.job,
            &self.request_digest,
        )
        .map_err(invalid)?
        else {
            return Ok(Vec::new());
        };
        Ok(census
            .in_flight
            .iter()
            .filter_map(|work| {
                let saved = census
                    .snapshots
                    .iter()
                    .find(|saved| saved.source.id == work.id)?;
                Some(RecordedWork::from_capture(work, saved))
            })
            .collect())
    }

    fn accepted_from(&self, mut retained: Handoff) -> Result<Option<Acceptance>, UpdateError> {
        let accepted = retained.accepted.take();
        if retained != *self {
            return Err(invalid("The accepted update handoff record changed"));
        }
        Ok(accepted)
    }
}

/// Persist the continuation before giving the target any startup authority.
pub(super) fn arm(
    state: &Path,
    job: &UpdateJob,
    target: &Path,
    recovery: &recovery::Context,
    guard: &UiUpdateGuard,
    local_stamp: Option<&installed::Stamp>,
    survivors: &floor::Survivors,
) -> Result<(), UpdateError> {
    let Some(census) = &recovery.census else {
        return Ok(());
    };
    let Some(checkpoint) = recovery::checkpoint_status()? else {
        return Ok(());
    };
    if census.source.as_ref() != Some(&checkpoint.proof)
        || !matches!(checkpoint.phase, Phase::Ready | Phase::Prepared)
    {
        return Err(invalid(
            "The retained checkpoint does not match this update handoff",
        ));
    }
    let layout = locate(target)?;
    let build = match local_stamp {
        Some(stamp) => stamp.clone(),
        None => installed::core_stamp(&layout.version_root)?,
    };
    let handoff = Handoff {
        job: job.id.clone(),
        worker: Process::read(std::process::id() as i32)?,
        finisher: None,
        request_digest: request_digest(&request(state, &job.id)?),
        census_digest: census.digest()?,
        source: checkpoint.proof,
        checkpoint_digest: checkpoint.digest,
        checkpoint_phase: checkpoint.phase,
        target: target.to_owned(),
        build,
        windows: guard.reopened_slots(),
        restore_policy: guard.restore_policy(),
        accepted: None,
    };
    let work = survivors.recorded_work();
    match start_finisher(
        &layout.version_root.join("bin/cagents"),
        handoff,
        state,
        &work,
    ) {
        Ok(armed) => write_state_file(state, &artifact(&job.id), &armed),
        Err(error) => {
            // An earlier target can still complete through the original worker.
            eprintln!("Could not arm the update finisher: {error}");
            Ok(())
        }
    }
}

const PLAN_TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);

fn work_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn receive_work_digest(channel: &mut UnixStream) -> io::Result<Option<[u8; 32]>> {
    let mut digest = [0; 32];
    if channel.read(&mut digest[..1])? == 0 {
        return Ok(None);
    }
    channel.read_exact(&mut digest[1..])?;
    Ok(Some(digest))
}

fn start_finisher(
    cli: &Path,
    mut approved: Handoff,
    state: &Path,
    work: &[RecordedWork],
) -> Result<Handoff, UpdateError> {
    // Use the worker's login and display context for the same inventory and
    // window startup calls it makes normally. Daemon children are hosted peers.
    let (mut coordinator, receiver) = UnixStream::pair()?;
    coordinator.set_read_timeout(Some(PLAN_TRANSFER_TIMEOUT))?;
    coordinator.set_write_timeout(Some(PLAN_TRANSFER_TIMEOUT))?;
    if unsafe { libc::fcntl(WORKER_LOCK_FD, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: run_worker owns this reserved description for the entire handoff.
    let worker = unsafe { BorrowedFd::borrow_raw(WORKER_LOCK_FD) };
    let mut command = Command::new(cli);
    command
        .arg("finish-update-handoff")
        .stdin(Stdio::from(OwnedFd::from(receiver)))
        .stdout(Stdio::null())
        .process_group(0);
    crate::install_guard::sanitize_child_environment(&mut command);
    // SAFETY: the new process can keep the launcher's output and private
    // channel. The worker and launch fences must settle independently of it.
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    let work_digest = approved.save_work(state, work).map_err(|error| {
        eprintln!("Could not save the update chat report: {error}");
    });
    let mut child = command.spawn()?;
    drop(command);
    let finisher = Process::read(child.id() as i32);
    thread::spawn(move || {
        let _ = child.wait();
    });
    approved.finisher = Some(finisher?);
    send_json_with_fds_until(
        &coordinator,
        &approved,
        &[worker],
        Instant::now() + PLAN_TRANSFER_TIMEOUT,
        JOB_STATE_LIMIT as usize,
        1,
        FrameByteOrder::LittleEndian,
    )
    .map_err(invalid)?;
    // The original frame and acknowledgement still work with older builds.
    // Older finishers ignore the digest. Older workers close after the ACK.
    if let Ok(digest) = work_digest {
        coordinator.write_all(&digest)?;
    }
    coordinator.shutdown(std::net::Shutdown::Write)?;
    let mut ready = [0];
    coordinator.read_exact(&mut ready)?;
    if ready != [1] {
        return Err(invalid(
            "The installed update finisher did not accept the approved handoff",
        ));
    }
    Ok(approved)
}

/// What the worker of `job` recorded of the conversations before it let the
/// replacement service start, and when. Nothing where it recorded none.
#[cfg(feature = "host")]
pub fn recorded_outcomes(
    state: &Path,
    job: &str,
) -> Result<Option<(std::time::SystemTime, Vec<in_flight::Outcome>)>, UpdateError> {
    let path = state.join(work_artifact(job));
    let bytes = match read_private(&path, JOB_STATE_LIMIT) {
        Ok(bytes) => bytes,
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let work: ConversationWork<Vec<RecordedWork>> = serde_json::from_slice(&bytes)?;
    let outcomes = work.entries.into_iter().map(|entry| entry.outcome);
    Ok(Some((
        fs::symlink_metadata(&path)?.modified()?,
        outcomes.collect(),
    )))
}

/// Called before restoration, with the authenticated inherited runtime and
/// launch leases held. An ordinary restart has no authority to accept this job.
#[cfg(feature = "host")]
pub fn accept(serving: &HostSessionProof) -> Result<Option<String>, UpdateError> {
    let layout = match locate(&crate::process::current_executable()?) {
        Ok(layout) => layout,
        Err(UpdateError::UnsupportedInstallation) => return Ok(None),
        Err(error) => return Err(error),
    };
    let state = layout.prefix.join(".update");
    let Some(job) = read_job(&state)? else {
        return Ok(None);
    };
    if layout.version != job.version {
        return Ok(None);
    }
    let Some(mut handoff) = Handoff::read(&state, &job)? else {
        return Ok(None);
    };
    if handoff.accepted.is_some() || handoff.source.boot_id != serving.boot_id {
        return Ok(None);
    }
    handoff.verify_target(&layout, &state)?;
    if fs::metadata("/proc/self/exe").map(|m| (m.dev(), m.ino()))? != handoff.build.daemon_inode() {
        return Err(invalid(
            "The successor is not the approved background service image",
        ));
    }
    handoff.census(&state)?;
    recovery::checkpoint_status()?
        .filter(|status| {
            status.proof == handoff.source
                && status.digest == handoff.checkpoint_digest
                && status.phase == handoff.checkpoint_phase
        })
        .ok_or_else(|| invalid("The successor did not receive the approved checkpoint"))?;
    handoff.accepted = Some(Acceptance {
        proof: serving.clone(),
        process: Process::read(std::process::id() as i32)?,
    });
    write_state_file(&state, &artifact(&job.id), &handoff)?;
    Ok((handoff.checkpoint_phase == Phase::Ready).then_some(handoff.checkpoint_digest))
}

fn process_exited(expected: &Process, timeout: Duration) -> io::Result<bool> {
    let pin = match PinnedProcess::open_unreaped(expected.pid as u32) {
        Ok(pin) => pin,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    match Process::read(expected.pid) {
        Ok(current) if &current == expected => pin.wait_for_exit(timeout),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// Status and competing updates can obtain the worker lease ahead of the
/// successor. The startup fence covers the gap before it records acceptance.
pub(super) fn pending(state: &Path, job: &UpdateJob) -> Result<bool, UpdateError> {
    let Some(handoff) = Handoff::read(state, job)? else {
        return Ok(false);
    };
    let Some(finisher) = &handoff.finisher else {
        return Ok(false);
    };
    if handoff.source.boot_id != crate::daemon::read_boot_id()?
        || process_exited(finisher, Duration::ZERO)?
    {
        return Ok(false);
    }
    if handoff.accepted.is_none()
        && crate::instance::private_lock_is_held(&crate::instance::update_fence_path()?)?
    {
        return Ok(true);
    }
    // Acceptance is written before startup releases its fence. Read again
    // if the fence went away between the first observation and the probe.
    let accepted = match handoff.accepted {
        Some(accepted) => Some(accepted),
        None => Handoff::read(state, job)?.and_then(|handoff| handoff.accepted),
    };
    accepted.map_or(Ok(false), |accepted| {
        Ok(!process_exited(&accepted.process, Duration::ZERO)?)
    })
}

/// Hidden entry point. The worker must send its exact pre-transfer approval
/// over a private channel it created, while it still owns the worker lease.
pub fn run_finisher() -> Result<(), UpdateError> {
    let mut channel = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let (approved, descriptors): (Handoff, _) = receive_json_with_fds_until(
        &channel,
        Instant::now() + PLAN_TRANSFER_TIMEOUT,
        JOB_STATE_LIMIT as usize,
        1,
        FrameByteOrder::LittleEndian,
    )
    .map_err(invalid)?;
    let peer = crate::pinned_process::peer_credentials(&channel)?;
    let layout = locate(&crate::process::current_executable()?)?;
    let caller = PinnedProcess::open(peer.pid)?;
    let worker_executable = caller.executable()?;
    if peer.uid != crate::daemon::current_uid()
        || Process::read(peer.pid as i32)? != approved.worker
        || approved.finisher.as_ref() != Some(&Process::read(std::process::id() as i32)?)
        || approved.accepted.is_some()
        || worker_executable.file_name().and_then(|name| name.to_str()) != Some("cagents")
        || locate(&worker_executable)?.prefix != layout.prefix
    {
        return Err(invalid("The update finisher requires its original worker"));
    }
    let state = state_dir(&layout.prefix)?;
    let [worker]: [OwnedFd; 1] = descriptors
        .try_into()
        .map_err(|_| invalid("The update finisher requires the original worker lease"))?;
    let worker = File::from(worker);
    let actual = worker.metadata()?;
    let expected = fs::symlink_metadata(state.join("lock"))?;
    validate_lock(&worker)?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino())
        || !crate::flock::description_holds_exclusive_lock(&worker)?
    {
        return Err(invalid(
            "The update finisher received a different or unheld worker lease",
        ));
    }
    approved.verify_target(&layout, &state)?;
    approved.census(&state)?;
    // Capture before acknowledging. The successor may consume its checkpoint
    // while it still holds the launch fence for startup.
    let fence_timeout = windows::recovery_window_fence_timeout();
    // Close the proof copy before acknowledging. The finisher waits on a
    // fresh description and must never keep the worker's flock alive itself.
    drop(worker);
    channel.write_all(&[1])?;
    let work = (|| {
        channel.set_read_timeout(Some(PLAN_TRANSFER_TIMEOUT))?;
        let expected = receive_work_digest(&mut channel)?;
        approved.original_work(&state, expected)
    })()
    .unwrap_or_else(|error| {
        eprintln!("Could not read the update chat report: {error}");
        Vec::new()
    });
    drop(channel);
    let _worker = crate::instance::owned_file_lock(open_worker_lock(&state)?, libc::LOCK_EX)?;
    finish_under_lease(&layout, &state, &approved, &work, fence_timeout)
}

fn finish_under_lease(
    layout: &InstallLayout,
    state: &Path,
    approved: &Handoff,
    work: &[RecordedWork],
    fence_timeout: Duration,
) -> Result<(), UpdateError> {
    let Some(mut job) = read_job(state)? else {
        return Ok(());
    };
    if job.phase != UpdatePhase::Installing
        || job.id != approved.job
        || layout.version != job.version
        || approved.source.boot_id != crate::daemon::read_boot_id()?
        || !process_exited(&approved.worker, Duration::from_secs(1))?
    {
        return Ok(());
    }
    // The signed installer and parked daemon can outlive the worker while
    // holding the same launch description. Neither may race a reopen.
    let guard = match UiUpdateGuard::acquire_after_updater(fence_timeout) {
        Ok(guard) => guard,
        Err(error) => {
            let error = if approved.windows.is_empty() {
                error.into()
            } else {
                windows::reopen_failure(state, &job, error)
            };
            return report_recovery_failure(state, &mut job, error);
        }
    };
    let Some(retained) = Handoff::read(state, &job)? else {
        return Ok(());
    };
    settle_accepted_job(state, job, approved, retained, work, |job, accepted| {
        finish_windows(layout, state, job, approved, accepted, guard, work)
    })
}

fn settle_accepted_job(
    state: &Path,
    mut job: UpdateJob,
    approved: &Handoff,
    retained: Handoff,
    work: &[RecordedWork],
    finish: impl FnOnce(&mut UpdateJob, &Acceptance) -> Result<Completion, UpdateError>,
) -> Result<(), UpdateError> {
    job.message.clear();
    let result = match approved.accepted_from(retained) {
        Ok(Some(accepted)) => {
            job.in_flight = work.iter().map(|record| record.outcome.clone()).collect();
            finish(&mut job, &accepted)
        }
        Ok(None) => return Ok(()),
        Err(error) => Err(error),
    };
    job.confirmation = None;
    job.refusal = result.as_ref().err().and_then(UpdateError::refusal);
    job.message = completion_message(&result, &job, !job.message.is_empty());
    job.phase = if result.is_ok() {
        UpdatePhase::Complete
    } else {
        UpdatePhase::Failed
    };
    append_interruption_report(&mut job, JOB_STATE_LIMIT as usize)?;
    write_job(state, &job)?;
    retention::remember_success(state, &job.id, &job.phase);
    result.map(drop)
}

fn append_interruption_report(job: &mut UpdateJob, limit: usize) -> Result<(), UpdateError> {
    let labels = job
        .in_flight
        .iter()
        .filter(|outcome| outcome.fate == in_flight::Fate::Interrupted)
        .map(|outcome| outcome.label.as_str());
    let report = interrupted_turns_report(labels.clone());
    if report.is_empty() {
        return Ok(());
    }
    // The same labels are already in the durable outcomes. Keep the status
    // readable when a textual copy would exceed its encoded read limit.
    let remaining = limit.saturating_sub(serde_json::to_vec(job)?.len() + 1);
    let encoded_text_bytes =
        |message: &str| serde_json::to_vec(message).map(|bytes| bytes.len() - 2);
    if encoded_text_bytes(&report)? <= remaining {
        job.message.push_str(&report);
    } else {
        let summary = format!("\nCurrent turns interrupted: {}\n", labels.count());
        if encoded_text_bytes(&summary)? <= remaining {
            job.message.push_str(&summary);
        }
    }
    Ok(())
}

fn finish_windows(
    layout: &InstallLayout,
    state: &Path,
    job: &mut UpdateJob,
    handoff: &Handoff,
    accepted: &Acceptance,
    mut guard: UiUpdateGuard,
    work: &[RecordedWork],
) -> Result<Completion, UpdateError> {
    let serving = &accepted.proof;
    let verify_target = || {
        handoff.verify_target(layout, state)?;
        if served_version_root(layout)? != layout.version_root
            || serving.boot_id != handoff.source.boot_id
        {
            return Err(invalid("The approved replacement is no longer selected"));
        }
        let client = source::Client::connect_matched(&crate::terminal_ipc::daemon_socket_path()?)
            .map_err(|error| invalid(error.to_string()))?;
        if client.proof() != serving
            || client.peer_pid() as i32 != accepted.process.pid
            || client.serving_executable()? != handoff.target
            || fs::metadata(format!("/proc/{}/exe", accepted.process.pid))
                .map(|m| (m.dev(), m.ino()))?
                != handoff.build.daemon_inode()
            || !accepted.process.is_current()
        {
            return Err(invalid(
                "The serving process is not the successor that accepted the handoff",
            ));
        }
        Ok(())
    };
    let census = handoff.census(state)?;
    let (confirmed, startup) = installed::confirm_successor_startup(
        &handoff.target,
        accepted.process.pid as u32,
        crate::install_guard::daemon_start_timeout()?,
    )?;
    if confirmed != *serving {
        return Err(invalid(
            "The serving process changed while waiting for startup",
        ));
    }
    verify_target()?;
    let ui = layout.version_root.join("bin/cagents-ui");
    let reopen = |mut guard, job: &UpdateJob| {
        verify_target()
            .and_then(|()| windows::restore_displays(&mut guard, state, job, &handoff.windows))
            .and_then(|()| windows::reopen_verified_windows(guard, &handoff.windows, &ui))
            .map_err(|error| {
                let error = windows::reopen_failure(state, job, error);
                if !handoff.windows.is_empty() && verify_target().is_ok() {
                    windows::show_reopen_failure(state, job, &ui, &error);
                } else {
                    eprintln!("{error}");
                }
                error
            })
    };
    if let crate::terminal_ipc::StartupState::Retained { detail } = startup {
        guard.set_recovery_restore_only();
        let error = installed::retained_startup_error(&detail);
        return match reopen(guard, job) {
            Ok((_guard, notes)) => complete_after_reopening(job, notes, Err(error)),
            Err(reopen) => Err(invalid(format!("{error} {reopen}"))),
        };
    }
    let prepared = if handoff.checkpoint_phase == Phase::Prepared {
        let store = crate::upgrade::handoff::Store::existing()
            .map_err(invalid)?
            .ok_or_else(|| invalid("The approved Prepared recovery is missing"))?;
        let recovered = crate::upgrade::recovery::pending_retirement_for_source(
            &store.path,
            &handoff.target,
            &handoff.source,
        )
        .map_err(invalid)?;
        Some(
            recovered
                .filter(|record| {
                    record.job == handoff.job
                        && record.witness.checkpoint_hash == handoff.checkpoint_digest
                        && record.windows == handoff.windows
                        && record.witness.successor == *serving
                })
                .ok_or_else(|| {
                    invalid("The successor did not settle the approved Prepared recovery")
                })?,
        )
    } else {
        None
    };
    let verify_inventory = || {
        let receipt = census.verify(source::BusyPatience::for_one_run())?;
        if !receipt.verifies_replacement(&handoff.source, serving) {
            return Err(receipt.failure());
        }
        Ok(receipt)
    };
    let receipt = match verify_inventory() {
        Err(_) if census.retirement_archive_available() => verify_inventory(),
        result => result,
    };
    // A Ready successor can prove individual outcomes even if the complete
    // inventory fails verification or a window later fails to reopen.
    if !work.is_empty() {
        let unattached;
        let adopted;
        let (unattached, paused, adopted) = if let Some(record) = &prepared {
            adopted = record
                .witness
                .adopted_chats
                .iter()
                .map(|chat| chat.id)
                .collect::<Vec<_>>();
            (&[][..], record.paused_chats.as_slice(), adopted.as_slice())
        } else {
            unattached = unattached_after_update(&handoff.source);
            let paused = match receipt.as_ref().map(|receipt| &receipt.outcome) {
                Ok(recovery::Outcome::Usable { paused_chats, .. }) => paused_chats.as_slice(),
                _ => &[],
            };
            (unattached.as_slice(), paused, &[][..])
        };
        record_restored_work(
            job,
            work,
            &WorkRestore::Successor {
                inventory_verified: receipt.is_ok(),
                unattached,
                paused,
                adopted,
            },
        );
    }
    guard.set_restore_policy(if receipt.is_ok() {
        handoff.restore_policy
    } else {
        WindowRestorePolicy::ExistingOnly
    });
    let (_reopened_guard, pane_notes) = match (reopen(guard, job), receipt) {
        (Ok(reopened), Ok(_)) => reopened,
        (Ok((_guard, notes)), Err(error)) => {
            return complete_after_reopening(job, notes, Err(error));
        }
        (Err(reopen), Ok(_)) => return Err(reopen),
        (Err(reopen), Err(error)) => return Err(invalid(format!("{error} {reopen}"))),
    };

    let verify_reopened_service = || {
        let busy = source::BusyPatience::for_one_run();
        let verify_completion = || {
            let receipt = census.verify_completion(busy)?;
            if !receipt.verifies_replacement(&handoff.source, serving) {
                return Err(receipt.failure());
            }
            Ok(receipt)
        };
        verify_completion()?;
        recovery::retire_current_service(source::BusyPatience::for_one_run())?;
        let receipt = verify_completion()?;
        verify_target()?;
        match receipt.save(&recovery::outcome_path(state, &handoff.job)) {
            Ok(()) => Ok(()),
            Err(error) => finish_recording_recovery(&receipt, vec![error.to_string()]).map(drop),
        }
    };
    complete_after_reopening(job, pane_notes, verify_reopened_service())
}

fn complete_after_reopening(
    job: &mut UpdateJob,
    pane_notes: Option<String>,
    verification: Result<(), UpdateError>,
) -> Result<Completion, UpdateError> {
    if let Err(error) = verification {
        if let Some(notes) = pane_notes {
            job.message = format!("{}\n\n{notes}", error.record_message());
        }
        return Err(error);
    }
    Ok(Completion {
        handoff: super::Handoff::Served,
        pane_notes,
    })
}

fn record_restored_work(job: &mut UpdateJob, work: &[RecordedWork], restore: &WorkRestore<'_>) {
    job.in_flight = work.iter().map(|record| record.settle(restore)).collect();
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;
    use crate::model::{HostIncarnation, HostSessionId};

    #[test]
    fn the_finisher_keeps_authenticated_pane_notes_after_daemon_verification_fails() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut approved) = saved_handoff(state.path(), worker);
        write_state_file(state.path(), &artifact(&job.id), &approved).unwrap();
        let retained = Handoff::read(state.path(), &job).unwrap().unwrap();
        approved.accepted = None;
        let error = settle_accepted_job(state.path(), job, &approved, retained, &[], |job, _| {
            complete_after_reopening(
                job,
                Some("primary: A pane could not restore".into()),
                Err(UpdateError::Timeout("Daemon inventory verification")),
            )
        })
        .unwrap_err();
        assert!(matches!(error, UpdateError::Timeout(_)));
        let settled = read_job(state.path()).unwrap().unwrap();
        assert_eq!(settled.phase, UpdatePhase::Failed);
        assert_eq!(
            settled.message,
            "Daemon inventory verification timed out\n\nprimary: A pane could not restore"
        );
    }

    fn proof(id: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(id),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(id),
        }
    }

    fn saved_handoff(state: &Path, worker: Process) -> (UpdateJob, Handoff) {
        let id = uuid::Uuid::new_v4().to_string();
        let candidate = state.join("versions/0.2.4");
        fs::create_dir_all(candidate.join("bin")).unwrap();
        for executable in ["cagentsd", "cagents", "cagents-ui"] {
            fs::write(candidate.join("bin").join(executable), b"fixture").unwrap();
        }
        installed::write_dictation_fixture(&candidate.join("bin"));
        let source = proof("original");
        let census = serde_json::json!({
            "version": 1, "transaction": id, "source": source, "terminals": [], "chats": [],
        });
        write_state_file(state, &format!("{id}.census.json"), &census).unwrap();
        write_state_file(
            state,
            &format!("{id}.request"),
            &UpdateRequest::Installed {
                root: candidate.clone(),
            },
        )
        .unwrap();
        let handoff = Handoff {
            job: id.clone(),
            worker,
            finisher: Some(Process::read(std::process::id() as i32).unwrap()),
            request_digest: request_digest(&request(state, &id).unwrap()),
            census_digest: recovery::Census::load(&recovery::census_path(state, &id))
                .unwrap()
                .digest()
                .unwrap(),
            source,
            checkpoint_digest: "a".repeat(64),
            checkpoint_phase: Phase::Ready,
            target: candidate.join("bin/cagentsd"),
            build: installed::stamp(&candidate).unwrap(),
            windows: vec!["primary".into(), "second".into()],
            restore_policy: WindowRestorePolicy::Ordinary,
            accepted: Some(Acceptance {
                proof: proof("successor"),
                process: Process::read(std::process::id() as i32).unwrap(),
            }),
        };
        let job = UpdateJob {
            id,
            version: "0.2.4".into(),
            phase: UpdatePhase::Installing,
            message: "Starting the installed application".into(),
            log_path: state.join("update.log"),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        (job, handoff)
    }

    #[test]
    fn the_original_worker_is_proven_exited_before_it_is_reaped() {
        let mut worker = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let epoch = Process::read(worker.id() as i32).unwrap();
        let alive = !process_exited(&epoch, Duration::ZERO).unwrap();
        // The pidfd proves exit even before the parent reaps the original PID.
        worker.kill().unwrap();
        let exited = process_exited(&epoch, Duration::from_secs(2)).unwrap();
        worker.wait().unwrap();
        assert!(alive && exited);

        assert!(process_exited(&epoch, Duration::ZERO).unwrap());
    }

    #[test]
    fn interruption_text_respects_the_encoded_job_limit() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (mut job, approved) = saved_handoff(state.path(), worker);
        let mut record = worker_observation(
            &conversation(&approved.source),
            None,
            in_flight::Fate::Interrupted,
        );
        record.outcome.label = "Quoted \"conversation\"\n".repeat(4);
        job.in_flight.push(record.outcome);
        job.phase = UpdatePhase::Complete;
        let base = job.message.clone();
        let base_size = serde_json::to_vec(&job).unwrap().len() + 1;
        let detail = interrupted_turns_report([job.in_flight[0].label.as_str()].into_iter());
        let encoded_limit = base_size + serde_json::to_vec(&detail).unwrap().len() - 2;

        append_interruption_report(&mut job, encoded_limit - 1).unwrap();
        assert_eq!(
            job.message,
            format!("{base}\nCurrent turns interrupted: 1\n")
        );
        assert_eq!(
            job.in_flight[0].label,
            "Quoted \"conversation\"\n".repeat(4)
        );

        job.message.clone_from(&base);
        append_interruption_report(&mut job, base_size).unwrap();
        assert_eq!(job.message, base);

        append_interruption_report(&mut job, encoded_limit).unwrap();
        assert_eq!(job.message, format!("{base}{detail}"));
        assert_eq!(serde_json::to_vec(&job).unwrap().len() + 1, encoded_limit);
    }

    #[test]
    fn a_finisher_completed_ready_job_reports_a_verified_restart_and_never_reopens_again() {
        use in_flight::Fate;
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut approved) = saved_handoff(state.path(), worker);
        write_state_file(state.path(), &artifact(&job.id), &approved).unwrap();
        assert!(pending(state.path(), &job).unwrap());
        let retained = Handoff::read(state.path(), &job).unwrap().unwrap();
        approved.accepted = None;
        let chat = conversation(&approved.source);
        let mut interrupted =
            worker_observation(&conversation(&approved.source), None, Fate::Interrupted);
        interrupted.outcome.label = "Interrupted conversation".into();
        interrupted.outcome.resume_point = None;
        interrupted.outcome.resume_unverified = true;
        let work = [
            worker_observation(&chat, Some(impact::Disposition::Resumes), Fate::Unknown),
            interrupted,
        ];
        settle_accepted_job(state.path(), job, &approved, retained, &work, |job, _| {
            record_restored_work(
                job,
                &work,
                &WorkRestore::Successor {
                    inventory_verified: true,
                    unattached: &[],
                    paused: &[],
                    adopted: &[],
                },
            );
            Ok(Completion {
                handoff: super::super::Handoff::Served,
                pane_notes: None,
            })
        })
        .unwrap();
        let settled = read_job(state.path()).unwrap().unwrap();
        assert_eq!(settled.phase, UpdatePhase::Complete);
        assert_eq!(
            settled.message,
            format!(
                "Updated to cagents {}\nCurrent turns interrupted:\n  Interrupted conversation\n",
                settled.version
            )
        );
        assert_eq!(settled.in_flight[0].fate, Fate::Restarted);
        assert!(settled.in_flight[0].resumable());
        assert!(!settled.in_flight[1].resumable());
        assert!(!pending(state.path(), &settled).unwrap());
        assert!(Handoff::read(state.path(), &settled).unwrap().is_none());
    }

    #[test]
    fn continuation_rejects_changed_original_evidence() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut handoff) = saved_handoff(state.path(), worker);
        assert!(handoff.census(state.path()).is_ok());
        let original = std::mem::replace(&mut handoff.census_digest, "b".repeat(64));
        assert!(handoff.census(state.path()).is_err());
        handoff.census_digest = original;
        write_state_file(state.path(), &format!("{}.request", job.id), &"changed").unwrap();
        assert!(handoff.census(state.path()).is_err());
    }

    #[test]
    fn local_handoff_binds_the_helper_and_archive_handoff_accepts_the_core_stamp() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut handoff) = saved_handoff(state.path(), worker);
        let version_root = handoff
            .target
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        let layout = InstallLayout {
            prefix: state.path().to_owned(),
            version_root,
            version: job.version.clone(),
        };
        let helper = layout.version_root.join("bin/cagents-dictate");
        assert!(handoff.verify_target(&layout, state.path()).is_ok());
        fs::write(&helper, b"replacement").unwrap();
        assert!(handoff.verify_target(&layout, state.path()).is_err());

        let asset = Asset {
            name: "asset".into(),
            size: 1,
            sha256: [0; 32],
        };
        let release = Release {
            version: job.version,
            url: String::new(),
            notes: String::new(),
            metadata: [0; 32],
            required_protocol: None,
            archive: asset.clone(),
            checksums: asset.clone(),
            installer: asset,
            nightly: false,
        };
        write_state_file(
            state.path(),
            &format!("{}.request", job.id),
            &UpdateRequest::Release(release),
        )
        .unwrap();
        handoff.request_digest = request_digest(&request(state.path(), &job.id).unwrap());
        handoff.build = installed::core_stamp(&layout.version_root).unwrap();
        assert!(handoff.verify_target(&layout, state.path()).is_ok());
        fs::remove_file(helper).unwrap();
        assert!(handoff.verify_target(&layout, state.path()).is_err());
    }

    #[test]
    fn the_accepted_window_roster_cannot_be_replaced() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut approved) = saved_handoff(state.path(), worker);
        write_state_file(state.path(), &artifact(&job.id), &approved).unwrap();
        approved.accepted = None;
        let accepted = Handoff::read(state.path(), &job).unwrap().unwrap();
        assert!(approved.accepted_from(accepted).unwrap().is_some());
        let mut changed = Handoff::read(state.path(), &job).unwrap().unwrap();
        changed.windows.push("unapproved".into());
        assert!(approved.accepted_from(changed).is_err());
    }

    fn conversation(owner: &HostSessionProof) -> crate::chat::Session {
        let id = crate::model::TerminalId::new();
        crate::chat::Session {
            id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: Some(owner.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }
    }

    fn worker_observation(
        chat: &crate::chat::Session,
        disposition: Option<impact::Disposition>,
        fate: in_flight::Fate,
    ) -> RecordedWork {
        serde_json::from_value(serde_json::json!({
            "outcome": {
                "id": chat.id,
                "turn": true,
                "label": "Reviewed label",
                "resume_point": {
                    "provider": chat.launch.provider,
                    "session": chat.launch.session_id,
                    "turn": uuid::Uuid::new_v4(),
                },
                "fate": fate,
            },
            "disposition": disposition,
        }))
        .unwrap()
    }

    #[test]
    fn a_lost_ready_worker_reports_a_verified_detachment_and_ignores_older_unattached_work() {
        use crate::upgrade::handoff::{Chat, Store, UnattachedChat};
        use in_flight::Fate;
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut approved) = saved_handoff(state.path(), worker);
        let acceptance = approved.accepted.take().unwrap();
        let restarted = conversation(&approved.source);
        let detached = conversation(&approved.source);
        let mut stale = restarted.clone();
        stale.proof = Some(proof("an earlier source"));
        let entry = |source: crate::chat::Session| {
            UnattachedChat::new(
                Chat {
                    launch: source.launch.clone(),
                    source,
                    previous_sources: Vec::new(),
                },
                "refused".into(),
            )
        };
        let store = Store::open(state.path()).unwrap();
        store
            .record_unattached(&[entry(stale), entry(detached.clone())], &[])
            .unwrap();
        let work = [
            worker_observation(
                &restarted,
                Some(impact::Disposition::Resumes),
                Fate::Unknown,
            ),
            worker_observation(
                &detached,
                Some(impact::Disposition::Continues),
                Fate::Unknown,
            ),
        ];
        let digest = approved.save_work(state.path(), &work).unwrap();
        let work = approved.read_work(state.path(), digest).unwrap();
        approved.accepted = Some(acceptance);
        write_state_file(state.path(), &artifact(&job.id), &approved).unwrap();
        approved.accepted = None;
        let retained = Handoff::read(state.path(), &job).unwrap().unwrap();

        settle_accepted_job(
            state.path(),
            job,
            &approved,
            retained,
            &work,
            |job, accepted| {
                let unattached = store.unattached_from(&approved.source).unwrap();
                assert_eq!(unattached.len(), 1);
                assert_eq!(unattached[0].id, detached.id);
                assert_eq!(accepted.proof, proof("successor"));
                record_restored_work(
                    job,
                    &work,
                    &WorkRestore::Successor {
                        inventory_verified: false,
                        unattached: &unattached,
                        paused: &[],
                        adopted: &[],
                    },
                );
                Err(invalid(
                    "The detached conversation is absent from the verified inventory",
                ))
            },
        )
        .unwrap_err();
        let settled = read_job(state.path()).unwrap().unwrap();
        assert_eq!(settled.phase, UpdatePhase::Failed);
        assert_eq!(settled.in_flight[0].fate, Fate::Unknown);
        assert_eq!(settled.in_flight[0].label, "Reviewed label");
        assert!(
            settled.in_flight[0]
                .resume_point
                .as_ref()
                .unwrap()
                .matches_launch(&restarted.launch)
        );
        assert_eq!(settled.in_flight[1].fate, Fate::Detached);
        assert!(!settled.in_flight[1].resumable());
    }

    #[test]
    fn a_lost_prepared_worker_distinguishes_prior_interruptions_from_other_paused_work() {
        use in_flight::Fate;
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut approved) = saved_handoff(state.path(), worker);
        approved.checkpoint_phase = Phase::Prepared;
        let acceptance = approved.accepted.take().unwrap();
        let interrupted = conversation(&approved.source);
        let mut paused = conversation(&approved.source);
        paused.launch.session_id = None;
        let adopted = conversation(&approved.source);
        let unknown = conversation(&approved.source);
        let work = [
            worker_observation(
                &interrupted,
                Some(impact::Disposition::Continues),
                Fate::Interrupted,
            ),
            RecordedWork::from_capture(
                &in_flight::InFlight {
                    id: paused.id,
                    turn: true,
                    ..Default::default()
                },
                &crate::upgrade::floor::StoppedSnapshot {
                    source: paused.clone(),
                    snapshot: Default::default(),
                    limitation: None,
                },
            ),
            worker_observation(&adopted, None, Fate::Unknown),
            worker_observation(&unknown, None, Fate::Unknown),
        ];
        let digest = approved.save_work(state.path(), &work).unwrap();
        let work = approved.read_work(state.path(), digest).unwrap();
        approved.accepted = Some(acceptance);
        write_state_file(state.path(), &artifact(&job.id), &approved).unwrap();
        approved.accepted = None;
        let retained = Handoff::read(state.path(), &job).unwrap().unwrap();

        let result = settle_accepted_job(
            state.path(),
            job,
            &approved,
            retained,
            &work,
            |job, accepted| {
                assert_eq!(accepted.proof, proof("successor"));
                record_restored_work(
                    job,
                    &work,
                    &WorkRestore::Successor {
                        inventory_verified: true,
                        unattached: &[],
                        paused: &[interrupted.id, paused.id],
                        adopted: &[adopted.id],
                    },
                );
                Err(invalid("A window failed to reopen"))
            },
        );
        assert!(result.is_err());
        let settled = read_job(state.path()).unwrap().unwrap();
        assert_eq!(settled.phase, UpdatePhase::Failed);
        assert_eq!(
            settled.message,
            "A window failed to reopen\nCurrent turns interrupted:\n  Reviewed label\n"
        );
        assert_eq!(
            settled
                .in_flight
                .iter()
                .map(|outcome| outcome.fate)
                .collect::<Vec<_>>(),
            [
                Fate::Interrupted,
                Fate::Stopped,
                Fate::Continued,
                Fate::Unknown
            ]
        );
        assert!(settled.in_flight[0].resumable());
        assert!(!settled.in_flight[1].resumable());
    }

    #[test]
    fn a_bound_captured_page_can_supply_the_confirmed_turn_for_an_older_worker() {
        use crate::chat::{Item, ItemContent, Role, Snapshot};
        let mut chat = conversation(&proof("original"));
        let confirmed = chat.launch.session_id.take();
        let mut saved = crate::upgrade::floor::StoppedSnapshot {
            source: chat,
            snapshot: Snapshot {
                session_id: confirmed.clone(),
                items: vec![std::sync::Arc::new(Item {
                    id: format!("{}:0", uuid::Uuid::new_v4()),
                    role: Role::User,
                    content: ItemContent::Text {
                        text: "Hello".into(),
                        thinking: false,
                        phase: Default::default(),
                    },
                    started_at: None,
                    at: None,
                })],
                ..Default::default()
            },
            limitation: None,
        };
        let work = in_flight::InFlight {
            id: saved.source.id,
            turn: true,
            ..Default::default()
        };
        let record = RecordedWork::from_capture(&work, &saved);
        let launch = crate::chat::Launch {
            session_id: confirmed,
            ..saved.source.launch.clone()
        };
        assert!(record.outcome.resume_point.unwrap().matches_launch(&launch));
        saved.source.launch.session_id = Some("another conversation".into());
        let other = RecordedWork::from_capture(&work, &saved);
        assert!(other.outcome.resume_unverified);
        assert!(other.outcome.resume_point.is_none());
    }

    #[test]
    fn the_report_digest_is_optional_for_an_older_worker() {
        let (worker, mut finisher) = UnixStream::pair().unwrap();
        drop(worker);
        assert_eq!(receive_work_digest(&mut finisher).unwrap(), None);

        let (mut worker, mut finisher) = UnixStream::pair().unwrap();
        let digest = work_digest(b"the worker report");
        worker.write_all(&digest).unwrap();
        worker.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(receive_work_digest(&mut finisher).unwrap(), Some(digest));

        let (mut worker, mut finisher) = UnixStream::pair().unwrap();
        worker.write_all(&digest[..12]).unwrap();
        drop(worker);
        assert!(receive_work_digest(&mut finisher).is_err());
    }

    #[test]
    fn a_conversation_report_cannot_be_reused_for_another_checkpoint() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (_, mut approved) = saved_handoff(state.path(), worker);
        approved.accepted = None;
        let digest = approved.save_work(state.path(), &[]).unwrap();
        assert!(approved.read_work(state.path(), digest).unwrap().is_empty());
        approved.checkpoint_digest = "b".repeat(64);
        assert!(approved.read_work(state.path(), digest).is_err());
        approved.checkpoint_digest = "a".repeat(64);
        fs::write(state.path().join(work_artifact(&approved.job)), b"changed").unwrap();
        assert!(approved.read_work(state.path(), digest).is_err());
    }

    #[test]
    fn a_dead_finisher_does_not_keep_an_accepted_job_pending() {
        let state = tempfile::tempdir().unwrap();
        let worker = Process::read(std::process::id() as i32).unwrap();
        let (job, mut handoff) = saved_handoff(state.path(), worker);
        handoff.finisher.as_mut().unwrap().start += 1;
        write_state_file(state.path(), &artifact(&job.id), &handoff).unwrap();
        assert!(!pending(state.path(), &job).unwrap());
    }
}
