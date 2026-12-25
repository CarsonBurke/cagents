use super::*;

/// The acknowledged Ready checkpoint and the exact worker, launch, legacy,
/// and runtime descriptions that protect its one installed cutover. This
/// authority never enters the global Prepared adoption slot.
#[cfg(all(target_os = "macos", feature = "host"))]
pub struct ReadyAdmission {
    pub(super) return_capture: Option<String>,
    pub(super) authority: Authority,
    pub(super) custody: Inherited,
    pub(super) successor: HostSessionProof,
    pub(super) saved_predecessor: ReadyStatePredecessor,
    pub(super) runtime_claim: Option<String>,
    pub(super) requires_durable_workspace: bool,
    pub(super) retry_predecessor:
        Option<(HostSessionProof, crate::daemon::holder_registry::Process)>,
}

#[cfg(all(target_os = "macos", feature = "host"))]
impl ReadyAdmission {
    pub fn acquire_runtime(
        &self,
        paths: &crate::daemon::RuntimePaths,
        inherited: Option<File>,
    ) -> Result<crate::daemon::HostLease, crate::daemon::PlatformError> {
        let lease =
            inherited.ok_or_else(|| io::Error::other("Ready admission has no runtime lease"))?;
        crate::daemon::HostLease::acquire_before_owner_write(
            paths,
            &self.successor,
            Some(lease),
            |lock, record| match &self.runtime_claim {
                Some(claim) => runtime_journal::record(&self.authority, claim, lock, record),
                None => Ok(()),
            },
        )
    }

    pub fn claim_saved_state(
        &self,
        lock: &Path,
    ) -> io::Result<crate::instance::state_claim::StateClaim> {
        let (proof, pid) = &self.saved_predecessor;
        crate::instance::state_claim::claim_daemon_state_from(
            lock,
            self.successor.host_session_id.as_str(),
            proof,
            *pid,
        )
    }

    pub fn successor(&self) -> &HostSessionProof {
        &self.successor
    }

    /// The runtime and saved-data leases are installed. Every action on the
    /// store, provider, or matching CLI now belongs to this exact proof.
    pub fn is_held_return(&self) -> bool {
        self.return_capture.is_some()
    }

    pub fn finish_held_return(&self, expected_checkpoint: &str) -> Result<(), String> {
        let capture = self
            .return_capture
            .as_ref()
            .ok_or("This startup is not a held source return")?;
        let store = super::super::handoff::Store::observe_existing()?
            .ok_or("The held checkpoint is missing")?;
        let checkpoint = store
            .checkpoint_status()?
            .ok_or("The held checkpoint is missing")?;
        if checkpoint.proof != self.authority.source
            || checkpoint.phase != Phase::Restoring
            || checkpoint.digest != expected_checkpoint
        {
            return Err("The held return changed its restoring checkpoint".into());
        }
        let process = crate::daemon::holder_registry::Process::read(std::process::id() as i32)
            .map_err(|error| error.to_string())?;
        record_held_return_actor(
            &self.authority,
            capture,
            "return-ready",
            &self.successor,
            process,
        )?;
        store.archive_claimed_update(&self.authority.job, &self.authority.source)?;
        Ok(())
    }

    pub fn begin_workspace_effects(&self) -> io::Result<()> {
        let stage = if self.is_held_return() {
            "return-effects"
        } else if self.retry_predecessor.is_some() {
            "retry-effects"
        } else {
            "effects"
        };
        self.record_workspace_stage(stage)
    }

    pub fn begin_workspace_initialization(&self) -> io::Result<()> {
        self.record_workspace_stage(if self.is_held_return() {
            "return-init-start"
        } else if self.retry_predecessor.is_some() {
            "retry-init-start"
        } else {
            "init-start"
        })
    }

    pub fn finish_workspace_initialization(&self) -> io::Result<()> {
        self.record_workspace_stage(if self.is_held_return() {
            "return-init-complete"
        } else if self.retry_predecessor.is_some() {
            "retry-init-complete"
        } else {
            "init-complete"
        })
    }

    pub fn begin_workspace_restore(&self) -> io::Result<()> {
        self.record_workspace_stage(if self.is_held_return() {
            "return-restore"
        } else {
            "restore"
        })
    }

    pub fn requires_durable_workspace(&self) -> bool {
        self.requires_durable_workspace
    }

    pub(super) fn record_workspace_stage(&self, stage: &str) -> io::Result<()> {
        let path = ready_evidence_path(&self.authority, stage).map_err(io::Error::other)?;
        let evidence = serde_json::to_vec(&ReadyWorkspaceStage::new(stage, &self.successor))?;
        crate::update::persist_ready_evidence(&path, &evidence).map_err(io::Error::other)
    }

    pub fn checkpoint_digest(&self) -> &str {
        &self.authority.checkpoint_hash
    }

    /// Persist the work and window scope just verified by the startup publisher.
    pub fn remember_cutover(
        &self,
        successor: &HostSessionProof,
        restored_checkpoint_digest: Option<&str>,
        parked_ready: bool,
    ) -> Result<(), String> {
        let authority = &self.authority;
        let retry_of = self
            .retry_predecessor
            .as_ref()
            .map(|(proof, process)| (proof, process));
        crate::update::record_ready_cutover(
            &authority.job,
            &authority.job_request_hash,
            &authority.checkpoint_hash,
            &authority.target,
            crate::update::ReadyCutoverOriginal {
                source: &authority.source,
                inventory: &authority.census,
                restored_checkpoint_digest,
                parked_ready,
                retry_of,
            },
            successor,
            &authority.windows,
        )
        .map_err(|error| error.to_string())
    }

    pub fn verify_live_inventory(
        &self,
        serving: &HostSessionProof,
        terminals: &[crate::terminal_ipc::TerminalDescriptor],
        chats: &[Session],
        completed: &std::collections::BTreeSet<TerminalId>,
    ) -> Result<(), String> {
        self.verify_custody()?;
        let store = super::super::handoff::Store::discover()?;
        let lineage = store.recovered_chats()?;
        crate::update::recovery::verify_ready_inventory(
            &self.authority.job,
            &self.authority.source,
            &self.authority.census,
            serving,
            terminals,
            chats,
            &lineage,
            completed,
        )
    }

    /// Verify the exact terminal portion of the acknowledged census before
    /// selection. The native holders are still detached and checked separately.
    pub fn verify_parked_terminals(
        &self,
        terminals: &[crate::terminal_ipc::TerminalDescriptor],
    ) -> Result<(), String> {
        if !self.has_carried_work() {
            return Err(
                "Parked admission requires carried terminals and retained providers".into(),
            );
        }
        self.verify_custody()?;
        crate::update::recovery::verify_ready_inventory(
            &self.authority.job,
            &self.authority.source,
            &Census {
                terminals: self.authority.census.terminals.clone(),
                ..Default::default()
            },
            &self.successor,
            terminals,
            &[],
            &Default::default(),
            &Default::default(),
        )
    }

    pub fn can_park_checkpoint(&self) -> Result<bool, String> {
        crate::update::admits_parked(&self.authority).map_err(|error| error.to_string())
    }

    pub fn has_carried_work(&self) -> bool {
        self.authority.census.can_park_carried_work()
    }

    pub(super) fn verify_custody(&self) -> Result<(), String> {
        for (file, path) in [
            (&self.custody.worker, &self.authority.worker_path),
            (&self.custody.fence, &self.authority.fence_path),
            (&self.custody.daemon, &self.authority.daemon_path),
        ] {
            validate_lock(file, path).map_err(|error| error.to_string())?;
        }
        validate_lock_mode(&self.custody.legacy, &self.authority.legacy_path, "READ")
            .map_err(|error| error.to_string())
    }
}

#[cfg(all(target_os = "macos", feature = "host"))]
pub(super) fn record_held_return_actor(
    authority: &Authority,
    capture: &str,
    stage: &str,
    proof: &HostSessionProof,
    process: crate::daemon::holder_registry::Process,
) -> Result<(), String> {
    let path = ready_evidence_path(authority, stage)?;
    let claim = ready_claim_record(authority, capture, proof, process, None);
    let bytes = serde_json::to_vec(&claim).map_err(|error| error.to_string())?;
    crate::update::persist_ready_evidence(&path, &bytes).map_err(|error| error.to_string())
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn ready_evidence_path(authority: &Authority, name: &str) -> Result<PathBuf, String> {
    let job = uuid::Uuid::parse_str(&authority.job).map_err(|error| error.to_string())?;
    if job.to_string() != authority.job {
        return Err("Invalid installed Ready activation job".into());
    }
    let state = authority
        .worker_path
        .parent()
        .ok_or("Installed Ready activation has no update directory")?;
    Ok(state.join(format!("{job}.ready-{name}.json")))
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn ready_evidence_exists(authority: &Authority, name: &str) -> Result<bool, String> {
    match fs::symlink_metadata(ready_evidence_path(authority, name)?) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn require_no_ready_effects_or_retry(authority: &Authority) -> Result<(), String> {
    for marker in [
        "effects",
        "retry-claim",
        "retry-effects",
        "init-start",
        "init-complete",
        "retry-init-start",
        "retry-init-complete",
        "restore",
    ] {
        if ready_evidence_exists(authority, marker)? {
            return Err(
                "The installed update began changing saved work or already used its retry".into(),
            );
        }
    }
    Ok(())
}

/// Versioned receipts distinguish startup with a fenced restoration boundary
/// from older successors that could enter restoration at any point after effects.
#[cfg(any(target_os = "macos", test))]
#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadyWorkspaceStage {
    pub(super) version: u16,
    pub(super) stage: String,
    pub(super) claimant: HostSessionProof,
}

#[cfg(any(target_os = "macos", test))]
impl ReadyWorkspaceStage {
    pub(super) fn new(stage: &str, claimant: &HostSessionProof) -> Self {
        Self {
            version: 1,
            stage: stage.into(),
            claimant: claimant.clone(),
        }
    }
}

/// What one claimant's receipts prove about its workspace initialization.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadyInitialization {
    /// It never started, or finished.
    Settled,
    /// It started and left no proof that it finished.
    Interrupted,
}

/// An unselected retry may still hand the work back to its source, so its
/// predecessor must have settled the workspace and restored nothing.
#[cfg(any(target_os = "macos", test))]
pub(super) fn verify_ready_workspace_retry(
    authority: &Authority,
    claimant: &HostSessionProof,
) -> Result<(), String> {
    if ready_evidence_exists(authority, "retry-claim")?
        || ready_evidence_exists(authority, "retry-effects")?
        || ready_evidence_exists(authority, "restore")?
    {
        return Err("The installed successor began restoring or already used its retry".into());
    }
    match ready_initialization(authority, claimant, false)? {
        ReadyInitialization::Settled => Ok(()),
        ReadyInitialization::Interrupted => {
            Err("The installed successor did not finish workspace initialization".into())
        }
    }
}

/// Whether the selected version may initialize the workspace after `first`,
/// and the `retry` that followed it, exited with the originals still parked.
///
/// Initialization commits idempotent steps and grants no original, so the
/// selected version finishes an interrupted one by repeating it under strict
/// durability. A claimant records `restore` only after `init-complete` and
/// before its first grant: `restore` beside an interrupted initialization
/// contradicts that order, and nothing then proves what was granted.
///
/// A selected daemon grants originals without a receipt of its own, so a later
/// start may follow such grants. The holders cover that: each accepts only the
/// lease's owner, and only once its previous owner is gone.
///
/// The caller first proves the claimant exited, so no receipt can still appear.
#[cfg(any(all(target_os = "macos", feature = "host"), test))]
pub(super) fn verify_selected_initialization(
    authority: &Authority,
    first: &HostSessionProof,
    retry: Option<&HostSessionProof>,
) -> Result<(), String> {
    let mut latest = ready_initialization(authority, first, false)?;
    if let Some(retry) = retry {
        // Only a settled first claimant could have admitted a retry.
        if latest != ReadyInitialization::Settled {
            return Err("The installed update retried an unfinished initialization".into());
        }
        latest = ready_initialization(authority, retry, true)?;
    }
    if latest == ReadyInitialization::Interrupted && ready_evidence_exists(authority, "restore")? {
        return Err(
            "The installed successor began restoring without finishing workspace initialization"
                .into(),
        );
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn ready_initialization(
    authority: &Authority,
    claimant: &HostSessionProof,
    retry: bool,
) -> Result<ReadyInitialization, String> {
    let read = |name| {
        let Some(bytes) = read_checkpoint(&ready_evidence_path(authority, name)?)? else {
            return Ok::<_, String>(false);
        };
        let expected = ReadyWorkspaceStage::new(name, claimant);
        if serde_json::from_slice::<ReadyWorkspaceStage>(&bytes)
            .ok()
            .as_ref()
            != Some(&expected)
        {
            return Err("The installed successor has unverifiable workspace changes".into());
        }
        Ok(true)
    };
    let (effects, start, complete) = if retry {
        ("retry-effects", "retry-init-start", "retry-init-complete")
    } else {
        ("effects", "init-start", "init-complete")
    };
    match (read(effects)?, read(start)?, read(complete)?) {
        (_, false, false) | (true, true, true) => Ok(ReadyInitialization::Settled),
        (true, true, false) => Ok(ReadyInitialization::Interrupted),
        (false, true, _) | (_, false, true) => {
            Err("The installed successor's workspace receipts are out of order".into())
        }
    }
}

/// Both attempts leave an immutable record before taking workspace ownership.
#[cfg(target_os = "macos")]
#[derive(Serialize, Deserialize)]
pub(super) struct ReadyClaim {
    pub(super) version: u16,
    pub(super) job: String,
    pub(super) request_digest: String,
    pub(super) reviewed_digest: String,
    pub(super) checkpoint_digest: String,
    pub(super) capture_digest: String,
    pub(super) source: HostSessionProof,
    pub(super) target: PathBuf,
    pub(super) target_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) successor_proof: Option<HostSessionProof>,
    pub(super) successor: crate::daemon::holder_registry::Process,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) retry_of: Option<String>,
}

#[cfg(target_os = "macos")]
impl ReadyClaim {
    pub(super) fn exited(&self) -> Result<bool, String> {
        crate::pinned_process::exited_since(self.successor.pid as u32, self.successor.start)
            .map_err(|error| error.to_string())
    }
}

#[cfg(target_os = "macos")]
pub(super) type ReadyStatePredecessor = (HostSessionProof, Option<u32>);

/// HostLease publishes runtime ownership before the saved-data CAS. A crash
/// may split the pair in that direction only. Keep the exact saved predecessor
/// for a second comparison inside the saved-data lock.
#[cfg(target_os = "macos")]
pub(super) fn ready_state_predecessor(
    authority: &Authority,
    daemon: &File,
    prior: Option<&ReadyClaim>,
) -> Result<ReadyStatePredecessor, String> {
    let (runtime, runtime_pid) =
        crate::daemon::lease_handoff::recorded_owner(daemon).map_err(|error| error.to_string())?;
    select_ready_state_predecessor(&authority.source, runtime, runtime_pid, prior, |proof| {
        crate::instance::state_claim::last_daemon_pid(&authority.daemon_path, proof)
            .map_err(|error| error.to_string())
    })
}

#[cfg(target_os = "macos")]
pub(super) fn select_ready_state_predecessor(
    source: &HostSessionProof,
    runtime: HostSessionProof,
    runtime_pid: u32,
    prior: Option<&ReadyClaim>,
    saved_pid: impl Fn(&HostSessionProof) -> Result<Option<u32>, String>,
) -> Result<ReadyStatePredecessor, String> {
    if &runtime == source && runtime_pid > 1 {
        if saved_pid(source)? == Some(runtime_pid) {
            return Ok((runtime, Some(runtime_pid)));
        }
    } else if let Some(prior) = prior
        && prior.successor_proof.as_ref() == Some(&runtime)
        && prior.successor.pid as u32 == runtime_pid
    {
        if saved_pid(&runtime)? == Some(runtime_pid) {
            return Ok((runtime, Some(runtime_pid)));
        }
        if let Some(pid) = saved_pid(source)?.filter(|pid| *pid > 1) {
            return Ok((source.clone(), Some(pid)));
        }
    }
    Err(
        "Another background service has used the saved work since this update stopped its source"
            .into(),
    )
}

#[cfg(target_os = "macos")]
pub(super) fn select_held_return_predecessor(
    owners: [(&HostSessionProof, u32); 3],
    runtime: &HostSessionProof,
    runtime_pid: u32,
    saved_pid: impl Fn(&HostSessionProof) -> Result<Option<u32>, String>,
) -> Result<ReadyStatePredecessor, String> {
    let runtime_index = owners
        .iter()
        .position(|(proof, pid)| *proof == runtime && *pid > 1 && *pid == runtime_pid);
    let mut saved = None;
    for (index, (proof, expected)) in owners.into_iter().enumerate() {
        if let Some(pid) = saved_pid(proof)? {
            if pid <= 1
                || pid != expected
                || saved.is_some()
                || runtime_index.is_none_or(|runtime| index > runtime)
            {
                return Err("The saved-data owner does not follow the held return chain".into());
            }
            saved = Some((proof.clone(), Some(pid)));
        }
    }
    saved.ok_or_else(|| "The exact saved-data predecessor is unavailable for source return".into())
}

#[cfg(all(target_os = "macos", feature = "host"))]
pub(super) fn claim_ready_activation(
    authority: &Authority,
    capture_digest: &str,
    successor: &HostSessionProof,
    retry_of: Option<String>,
) -> io::Result<String> {
    let name = if retry_of.is_some() {
        "retry-claim"
    } else {
        "claim"
    };
    let path = ready_evidence_path(authority, name).map_err(io::Error::other)?;
    let process = crate::daemon::holder_registry::Process::read(std::process::id() as i32)?;
    let claim = ready_claim_record(authority, capture_digest, successor, process, retry_of);
    let bytes = serde_json::to_vec(&claim)?;
    crate::update::persist_ready_evidence(&path, &bytes).map_err(io::Error::other)?;
    Ok(digest(&bytes))
}

#[cfg(all(target_os = "macos", any(feature = "host", test)))]
pub(super) fn ready_claim_record(
    authority: &Authority,
    capture_digest: &str,
    successor_proof: &HostSessionProof,
    successor: crate::daemon::holder_registry::Process,
    retry_of: Option<String>,
) -> ReadyClaim {
    ReadyClaim {
        version: 1,
        job: authority.job.clone(),
        request_digest: authority.job_request_hash.clone(),
        reviewed_digest: authority.request_identity.clone(),
        checkpoint_digest: authority.checkpoint_hash.clone(),
        capture_digest: capture_digest.into(),
        source: authority.source.clone(),
        target: authority.target.clone(),
        target_digest: authority.target_hash.clone(),
        successor_proof: Some(successor_proof.clone()),
        successor,
        retry_of,
    }
}

#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) fn accept_ready_authority(
    authority: Authority,
    [worker, fence, legacy]: [File; STANDBY_RECEIPT_DESCRIPTORS],
    daemon: File,
) -> io::Result<ReadyAdmission> {
    if !matches!(authority.origin, Origin::AcknowledgedPrepare) || std::env::var_os(ENV).is_some() {
        return Err(io::Error::other(
            "Ready activation requires this update's original acknowledgement",
        ));
    }
    let custody = Inherited {
        authority: None,
        worker,
        fence,
        legacy,
        daemon,
    };
    custody
        .validate_received(&authority, Phase::Ready)
        .map_err(io::Error::other)?;
    let capture_digest = validate_acknowledged_capture(&authority)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("Installed Ready activation has no original capture"))?;
    // This precedes runtime publication, saved-state admission and every
    // startup path that can act on the original provider or its database.
    let reserved = crate::update::admit_shared_ready(&authority).map_err(io::Error::other)?;
    let record_runtime = reserved.is_some();
    let (saved_predecessor, retry) =
        if ready_evidence_exists(&authority, "claim").map_err(io::Error::other)? {
            let original = reserved
                .ok_or_else(|| io::Error::other("The Ready claim has no shared reservation"))?;
            if original.capture_digest != capture_digest {
                return Err(io::Error::other(
                    "The original Ready inventory capture changed",
                ));
            }
            original.exact_checkpoint().map_err(io::Error::other)?;
            let (claim, fingerprint) = original.retry_predecessor().map_err(io::Error::other)?;
            let predecessor = ready_state_predecessor(&authority, &custody.daemon, Some(&claim))
                .map_err(io::Error::other)?;
            let proof = claim.successor_proof.ok_or_else(|| {
                io::Error::other("The Ready retry predecessor has no successor proof")
            })?;
            (predecessor, Some(((proof, claim.successor), fingerprint)))
        } else {
            require_no_ready_effects_or_retry(&authority).map_err(io::Error::other)?;
            ((authority.source.clone(), None), None)
        };
    let successor = crate::daemon::new_host_session_proof()?;
    if successor.boot_id != authority.source.boot_id {
        return Err(io::Error::other(
            "Ready activation belongs to a previous boot",
        ));
    }
    let (retry_predecessor, retry_of) = retry.unzip();
    let requires_durable_workspace = retry_of.is_some()
        && ready_evidence_exists(&authority, "effects").map_err(io::Error::other)?;
    let record_runtime = record_runtime && retry_of.is_none();
    let claim = claim_ready_activation(&authority, &capture_digest, &successor, retry_of)?;
    Ok(ReadyAdmission {
        authority,
        custody,
        successor,
        saved_predecessor,
        runtime_claim: record_runtime.then_some(claim),
        return_capture: None,
        requires_durable_workspace,
        retry_predecessor,
    })
}

#[cfg(any(feature = "host", target_os = "macos"))]
pub(super) fn validate_received_checkpoint(
    authority: &Authority,
    phase: Phase,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let checkpoint = {
        let store = super::super::handoff::Store::observe_existing()?
            .ok_or("Recovery checkpoint disappeared")?;
        if store.path != authority.checkpoint_path {
            return Err("Recovery checkpoint belongs to another application".into());
        }
        store
            .read_bytes()?
            .ok_or("Recovery checkpoint disappeared")?
    };
    #[cfg(not(target_os = "macos"))]
    let checkpoint =
        read_checkpoint(&authority.checkpoint_path)?.ok_or("Recovery checkpoint disappeared")?;
    super::super::handoff::validate_checkpoint_at(&authority.checkpoint_path, &checkpoint)?;
    if validate_checkpoint(authority, &checkpoint)? != phase
        || digest(&checkpoint) != authority.checkpoint_hash
    {
        return Err(format!(
            "Recovery receipt does not identify these exact {phase:?} checkpoint bytes"
        ));
    }
    #[cfg(not(target_os = "macos"))]
    if super::super::handoff::Store::discover()?.path != authority.checkpoint_path {
        return Err("Recovery checkpoint belongs to another application".into());
    }
    Ok(())
}

#[cfg(any(feature = "host", target_os = "macos"))]
pub(super) fn validate_host_context(authority: &Authority) -> Result<(), String> {
    let layout =
        crate::update::locate(&crate::process::current_executable().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let state = layout.prefix.join(".update");
    let metadata = fs::symlink_metadata(&state).map_err(|e| e.to_string())?;
    if !metadata.is_dir()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
    {
        return Err("Recovery updater state is not privately owned".into());
    }
    let (fence, legacy) = crate::instance::update_recovery_fences().map_err(|e| e.to_string())?;
    if !same_authority_path(&authority.worker_path, &state.join("lock"))
        || !same_authority_path(&authority.fence_path, &fence)
        || !same_authority_path(&authority.legacy_path, &legacy)
    {
        return Err(
            "Recovery receipt does not hold this installation's actual update leases".into(),
        );
    }
    let job_bytes =
        read_checkpoint(&state.join("status.json"))?.ok_or("Recovery has no current update job")?;
    let job: crate::update::UpdateJob =
        serde_json::from_slice(&job_bytes).map_err(|e| e.to_string())?;
    if job.id != authority.job
        || job.version != crate::version()
        || !matches!(
            job.phase,
            crate::update::UpdatePhase::ClosingWindows
                | crate::update::UpdatePhase::Installing
                | crate::update::UpdatePhase::Failed
        )
    {
        return Err("Recovery receipt does not belong to this active update's preparation".into());
    }
    let request = read_checkpoint(&state.join(format!("{}.request", authority.job)))?
        .ok_or("Recovery update request disappeared")?;
    if digest(&request) != authority.job_request_hash {
        return Err("The recovery update request changed after preparation".into());
    }
    validate_request_origin(authority, &request)?;
    Ok(())
}

pub(super) fn validate_request_origin(authority: &Authority, request: &[u8]) -> Result<(), String> {
    match (&authority.origin, &authority.reviewed) {
        (Origin::AcknowledgedPrepare, Some(reviewed)) => {
            validate_reviewed(reviewed, &authority.source, &authority.request_identity)?;
        }
        (Origin::ExplicitRecovery { checkpoint }, None) => {
            let request_hash = digest(request);
            let request: ManualRequest =
                serde_json::from_slice(request).map_err(|e| e.to_string())?;
            if request.version != 1
                || request.job != authority.job
                || request.checkpoint != *checkpoint
                || request.checkpoint != authority.checkpoint_hash
                || request.source != authority.source
                || request.target != authority.target
                || request.target_hash != authority.target_hash
                || request.census_hash != authority.census.hash().map_err(|e| e.to_string())?
                || request.windows != authority.windows
                || request_hash != authority.request_identity
            {
                return Err("Explicit recovery does not match its exact authorized checkpoint, request and target".into());
            }
        }
        _ => {
            return Err(
                "Recovery origin does not match its acknowledged or explicit authority".into(),
            );
        }
    }
    Ok(())
}
