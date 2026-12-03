//! Publish the worker's continuation before handing startup to the successor.

use super::*;
use crate::descriptor_frame::send_json_with_fds_until;
use std::os::fd::BorrowedFd;

/// Persist the continuation before giving the target any startup authority.
pub(in crate::update) fn arm(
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
        eprintln!("Could not save the update conversation report: {error}");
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
