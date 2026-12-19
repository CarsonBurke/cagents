use super::*;

pub(super) const ACTIVE_RECOVERY: &str = "daemon-upgrade.retirement-active.json";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct ActiveRecovery {
    pub(super) version: u16,
    pub(super) checkpoint_hash: String,
    pub(super) retirement_hash: String,
    #[serde(default)]
    pub(super) target: Option<PathBuf>,
    #[serde(default)]
    pub(super) source: Option<HostSessionProof>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Retirement {
    pub(super) version: u16,
    pub(super) checkpoint_hash: String,
    pub(super) outcome_hash: String,
    pub(super) source: HostSessionProof,
    pub(super) job: String,
    pub(super) request_identity: String,
    pub(super) archive_path: PathBuf,
    pub(super) adopted_chat_descriptors: Vec<Session>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) chat_history: Option<String>,
    pub(super) previous: Option<String>,
}

/// Read-only evidence for an independent verifier. Neither the retirement nor
/// the archived checkpoint grants replay, lease transfer, or adoption authority.
#[derive(Clone, Debug)]
pub struct ArchiveProof {
    pub archive_path: PathBuf,
    pub checkpoint_sha256: String,
    pub outcome_path: PathBuf,
    pub outcome_sha256: String,
    pub retirement_path: PathBuf,
    pub retirement_sha256: String,
}

pub(super) fn archive_path(checkpoint: &Path, hash: &str) -> PathBuf {
    checkpoint.with_file_name(format!("daemon-upgrade.prepared.{hash}.json"))
}
pub(super) fn retirement_path(checkpoint: &Path, hash: &str) -> PathBuf {
    checkpoint.with_file_name(format!("daemon-upgrade.retirement.{hash}.json"))
}

pub(super) fn load_retirement(
    checkpoint: &Path,
    expected: Option<&str>,
) -> Result<Option<(Retirement, ArchiveProof, RecoveryRecord)>, String> {
    let Some(bytes) = read_checkpoint(&checkpoint.with_file_name(ACTIVE_RECOVERY))? else {
        return Ok(None);
    };
    validate_private_directory(
        checkpoint
            .parent()
            .ok_or("Recovery storage has no directory")?,
    )?;
    #[derive(Deserialize)]
    struct Scope {
        checkpoint_hash: String,
    }
    let scope: Scope = match serde_json::from_slice(&bytes) {
        Ok(scope) => scope,
        Err(_) if expected.is_some() => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if expected.is_some_and(|hash| hash != scope.checkpoint_hash) {
        return Ok(None);
    }
    let active: ActiveRecovery = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if active.version != 2
        || !valid_hash(&active.checkpoint_hash)
        || !valid_hash(&active.retirement_hash)
    {
        return Err("Active retirement pointer has an invalid identity".into());
    }
    let path = retirement_path(checkpoint, &active.retirement_hash);
    let bytes = read_checkpoint(&path)?.ok_or("Active immutable retirement record disappeared")?;
    if digest(&bytes) != active.retirement_hash {
        return Err("Immutable retirement record changed".into());
    }
    let mut retired: Retirement = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if let Some(history) = retired.chat_history.take() {
        if !retired.adopted_chat_descriptors.is_empty() {
            return Err("Retirement is inconsistent about its historical owners".into());
        }
        let directory = checkpoint
            .parent()
            .ok_or("Recovery storage has no directory")?;
        let store = super::super::handoff::Store::observe_directory(directory)?
            .ok_or("Recovery lineage store disappeared")?;
        retired.adopted_chat_descriptors = store.read_recovery_chats(history)?;
    }
    if retired.version != 1
        || retired.checkpoint_hash != active.checkpoint_hash
        || !valid_hash(&retired.outcome_hash)
        || retired
            .previous
            .as_ref()
            .is_some_and(|hash| !valid_hash(hash))
        || retired.archive_path != archive_path(checkpoint, &active.checkpoint_hash)
    {
        return Err("Active retirement has a mismatched archive identity".into());
    }
    let outcome_path = checkpoint.with_file_name(recovery_name(&active.checkpoint_hash));
    let bytes =
        read_checkpoint(&outcome_path)?.ok_or("Retirement's original outcome disappeared")?;
    if digest(&bytes) != retired.outcome_hash {
        return Err("Retirement's immutable original outcome changed".into());
    }
    let record = decode_recovery_record(checkpoint, &bytes)?;
    if active
        .target
        .as_ref()
        .is_some_and(|target| record.target.as_ref() != Some(target))
        || active
            .source
            .as_ref()
            .is_some_and(|source| &record.source != source)
        || record.checkpoint_hash != retired.checkpoint_hash
        || record.source != retired.source
        || record.job != retired.job
        || record.request_identity != retired.request_identity
    {
        return Err("Retirement names a different original recovery outcome".into());
    }
    record.validate_additional_issued_chats(&retired.adopted_chat_descriptors)?;
    let proof = ArchiveProof {
        archive_path: retired.archive_path.clone(),
        checkpoint_sha256: retired.checkpoint_hash.clone(),
        outcome_path,
        outcome_sha256: retired.outcome_hash.clone(),
        retirement_path: path,
        retirement_sha256: active.retirement_hash,
    };
    Ok(Some((retired, proof, record)))
}

/// Inspect only the routing envelope first. It can reject unrelated history,
/// never establish continuity; matching candidates still undergo strict reads.
pub(super) fn scoped_retirement(
    checkpoint: &Path,
    target: &Path,
    source: Option<&HostSessionProof>,
    expected: Option<&str>,
) -> Result<Option<(Retirement, ArchiveProof, RecoveryRecord)>, String> {
    #[derive(Deserialize)]
    struct Route {
        #[serde(default)]
        target: Option<PathBuf>,
        #[serde(default)]
        source: Option<HostSessionProof>,
        #[serde(default)]
        checkpoint_hash: Option<String>,
        #[serde(default)]
        retirement_hash: Option<String>,
    }
    let route = (|| {
        let bytes = read_checkpoint(&checkpoint.with_file_name(ACTIVE_RECOVERY))?;
        bytes
            .map(|bytes| serde_json::from_slice::<Route>(&bytes).map_err(|e| e.to_string()))
            .transpose()
    })();
    let Some(mut route) = (match route {
        Ok(route) => route,
        Err(_) => return Ok(None),
    }) else {
        return Ok(None);
    };
    if expected.is_some_and(|expected| route.checkpoint_hash.as_deref() != Some(expected)) {
        return Ok(None);
    }
    if route.target.as_deref().is_some_and(|known| known != target)
        || source.is_some_and(|source| route.source.as_ref().is_some_and(|known| known != source))
    {
        return Ok(None);
    }
    // Old v2 pointers lacked routing. A bounded projection of their outcome is
    // still only a routing hint; missing or unparseable history is unrelated.
    if route.target.is_none() || (source.is_some() && route.source.is_none()) {
        let Some(hash) = route
            .checkpoint_hash
            .as_deref()
            .filter(|hash| valid_hash(hash))
        else {
            return Ok(None);
        };
        let projection = read_checkpoint(&checkpoint.with_file_name(recovery_name(hash)))
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Route>(&bytes).ok());
        let Some(projection) = projection else {
            return Ok(None);
        };
        if route.target.is_none() {
            route.target = projection.target;
        }
        if route.source.is_none() {
            route.source = projection.source;
        }
    }
    if route.target.as_deref() != Some(target)
        || source.is_some_and(|source| route.source.as_ref() != Some(source))
    {
        return Ok(None);
    }
    // Do not infer validity from the routing hash fields or caller identity.
    let _ = route.retirement_hash;
    load_retirement(checkpoint, route.checkpoint_hash.as_deref())
}

pub(super) fn archived_discovery_strict(
    checkpoint: &Path,
    daemon: &Path,
    source: Option<&HostSessionProof>,
) -> Result<Option<AlreadyRecovered>, String> {
    match fs::symlink_metadata(checkpoint) {
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let target = fs::canonicalize(daemon).map_err(|e| e.to_string())?;
    let Some((retired, proof, record)) = scoped_retirement(checkpoint, &target, source, None)?
    else {
        return Ok(None);
    };
    validate_settled_identity(&record, checkpoint, &target)?;
    Ok(Some(recovered_data(
        record,
        checkpoint,
        target,
        retired.adopted_chat_descriptors,
        proof.outcome_sha256,
    )))
}

/// Optional proof metadata, consulted only after ordinary holder adoption.
/// This never directs restoration, adoption, paused panes or provider starts.
/// Broken, unsupported or unrelated history must never prevent normal startup.
#[cfg(any(feature = "host", test))]
pub fn archived_discovery(
    checkpoint: &Path,
    daemon: &Path,
) -> Result<Option<AlreadyRecovered>, String> {
    Ok(
        archived_discovery_strict(checkpoint, daemon, None).unwrap_or_else(|error| {
            tracing::warn!(%error, "optional historical update evidence is unavailable");
            None
        }),
    )
}

/// Strict matching history, without ever converting archive data into startup
/// recipes, paused panes, preserve-ID exceptions or restoration authority.
pub(crate) fn pending_retirement(
    checkpoint: &Path,
    daemon: &Path,
) -> Result<Option<AlreadyRecovered>, String> {
    match classify_retained_prepared(checkpoint, daemon)? {
        Some(recovered) => Ok(Some(recovered)),
        None => archived_discovery_strict(checkpoint, daemon, None),
    }
}

/// Scope lookup to the caller's actual original census before strict history
/// decoding. A completed A update cannot block verification of unrelated B.
pub(crate) fn pending_retirement_for_source(
    checkpoint: &Path,
    daemon: &Path,
    source: &HostSessionProof,
) -> Result<Option<AlreadyRecovered>, String> {
    if let Some(bytes) = read_checkpoint(checkpoint)? {
        #[derive(Deserialize)]
        struct Header {
            phase: String,
            #[serde(default)]
            proof: Option<HostSessionProof>,
        }
        let header: Header = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if header.phase != "Prepared" {
            return Ok(None);
        }
        let proof = header
            .proof
            .ok_or("Prepared checkpoint has no source proof")?;
        if &proof != source {
            return Ok(None);
        }
        return classify_retained_prepared(checkpoint, daemon);
    }
    archived_discovery_strict(checkpoint, daemon, Some(source))
}

/// Strict actual archive evidence. A durable routing pointer may precede the
/// move, so its presence alone never establishes completed archival.
pub fn archived_proof(checkpoint: &Path, daemon: &Path) -> Result<Option<ArchiveProof>, String> {
    let target = fs::canonicalize(daemon).map_err(|e| e.to_string())?;
    let Some((_, proof, record)) = scoped_retirement(checkpoint, &target, None, None)? else {
        return Ok(None);
    };
    let bytes = read_checkpoint(&proof.archive_path)?
        .ok_or("The routed recovery has no actual checkpoint archive")?;
    if digest(&bytes) != proof.checkpoint_sha256 {
        return Err("The actual checkpoint archive differs from its routing evidence".into());
    }
    validate_settled_record(&record, &bytes, checkpoint, &target)?;
    Ok(Some(proof))
}

pub(super) fn recovered_data(
    record: RecoveryRecord,
    checkpoint: &Path,
    target: PathBuf,
    additional: Vec<Session>,
    outcome_hash: String,
) -> AlreadyRecovered {
    let witness = SettledWitness {
        checkpoint_hash: record.checkpoint_hash.clone(),
        record_hash: outcome_hash.clone(),
        target: target.clone(),
        target_hash: record.target_hash.clone(),
        successor: record
            .successor
            .clone()
            .expect("validated settled successor"),
        adopted_chats: record.adopted_chat_descriptors.clone(),
        adopted_terminals: record.adopted_terminal_descriptors.clone(),
    };
    let mut descriptors = record.adopted_chat_descriptors;
    descriptors.extend(additional);
    AlreadyRecovered {
        witness,
        job: record.job,
        windows: record.windows,
        source: record.source,
        census: record.census,
        paused_terminals: record.paused_terminals,
        paused_chats: record.paused_chats,
        adopted_chat_descriptors: descriptors,
        #[cfg(any(test, feature = "test-support"))]
        adopted_terminals: record.adopted_terminals,
        checkpoint_path: checkpoint.to_owned(),
        daemon_binary: target,
        checkpoint_hash: record.checkpoint_hash,
        outcome_hash,
    }
}

impl AlreadyRecovered {
    pub(super) fn normalized_chat(&self, chat: &Session) -> Session {
        let mut normalized = chat.clone();
        if let Some(after) = normalized.terminal.as_mut()
            && let Some(before) = self
                .census
                .chats
                .iter()
                .find(|known| known.id == chat.id)
                .and_then(|known| known.terminal.as_ref())
            && self.witness.adopted_chats.iter().any(|issued| {
                issued.id == chat.id
                    && issued
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| recovered_terminal(terminal, after))
            })
            && self.witness.adopted_terminals.iter().any(|terminal| {
                recovered_terminal(&terminal.session, after)
                    && verified_console_terminal(
                        &self.census,
                        before,
                        terminal,
                        &self.daemon_binary,
                    )
            })
        {
            after.launch.program.clone_from(&before.launch.program);
        }
        normalized
    }
    pub(crate) fn checkpoint_hash(&self) -> &str {
        &self.checkpoint_hash
    }

    /// Validate fresh authenticated owners and the complete current live/paused
    /// partition without changing the checkpoint, original outcome or metadata.
    /// This mechanical check does not establish RootCensus Usable.
    pub(crate) fn validate_current_inventory(
        &self,
        serving: &HostSessionProof,
        live_terminals: &[crate::terminal_ipc::TerminalDescriptor],
        live_chats: &[Session],
        paused_terminals: &[TerminalId],
        paused_chats: &[TerminalId],
    ) -> Result<(), String> {
        if !serving.is_complete() {
            return Err("Recovery archival requires the serving daemon proof".into());
        }
        let current = match classify_retained_prepared(&self.checkpoint_path, &self.daemon_binary)?
        {
            Some(current) => current,
            None => archived_discovery_strict(&self.checkpoint_path, &self.daemon_binary, None)?
                .ok_or("Recovery archival no longer has its exact settled record")?,
        };
        if current.checkpoint_hash != self.checkpoint_hash
            || current.source != self.source
            || current.census != self.census
            || current.outcome_hash != self.outcome_hash
        {
            return Err("The settled recovery changed before archival".into());
        }
        let terminal_ids = self.census.terminal_ids();
        let chat_ids: BTreeSet<_> = self.census.chats.iter().map(|chat| chat.id).collect();
        let mut terminals = BTreeSet::new();
        let mut chats = BTreeSet::new();
        for actual in live_terminals
            .iter()
            .filter(|item| terminal_ids.contains(&item.session.id))
        {
            if current.paused_terminals.contains(&actual.session.id)
                || !terminals.insert(actual.session.id)
                || !verified_terminal(&self.census, actual, serving, &self.daemon_binary)
            {
                return Err(
                    "Recovery archival found a changed or duplicate original terminal owner".into(),
                );
            }
        }
        for actual in live_chats.iter().filter(|item| chat_ids.contains(&item.id)) {
            if current.paused_chats.contains(&actual.id)
                || !chats.insert(actual.id)
                || !self.census.chats.iter().any(|known| {
                    current_recovered_chat(known, &self.normalized_chat(actual), serving)
                })
            {
                return Err(
                    "Recovery archival found a changed or duplicate original conversation owner"
                        .into(),
                );
            }
        }
        fn accounted(
            expected: &BTreeSet<TerminalId>,
            live: &BTreeSet<TerminalId>,
            paused: &[TerminalId],
        ) -> bool {
            let missing: BTreeSet<_> = paused.iter().copied().collect();
            missing.len() == paused.len()
                && live.is_disjoint(&missing)
                && live.union(&missing).copied().collect::<BTreeSet<_>>() == *expected
        }
        if !accounted(&terminal_ids, &terminals, paused_terminals)
            || !accounted(&chat_ids, &chats, paused_chats)
        {
            return Err("Recovery archival requires every original owner to be currently authenticated or durably paused, without overlap".into());
        }
        let sidecar = self
            .checkpoint_path
            .with_file_name(recovery_name(&self.checkpoint_hash));
        let bytes = read_checkpoint(&sidecar)?
            .ok_or("Settled recovery record disappeared before archival")?;
        if digest(&bytes) != self.outcome_hash {
            return Err("Original settled outcome changed before completion".into());
        }
        let record = decode_recovery_record(&self.checkpoint_path, &bytes)?;
        let checkpoint = read_settled_checkpoint(
            &self.checkpoint_path,
            &self.checkpoint_hash,
            &self.outcome_hash,
        )?;
        validate_settled_record(
            &record,
            &checkpoint,
            &self.checkpoint_path,
            &self.daemon_binary,
        )?;
        Ok(())
    }

    /// Complete archival only after the caller's fresh RootCensus reports
    /// Usable, following ordinary authenticated adoption, paused history
    /// restoration, and Ready. The live/paused counts below are mechanical
    /// safety checks; they do not establish that the user's recovery succeeded.
    /// Unrelated owners created since the original recovery are left alone.
    #[cfg(any(test, feature = "test-support"))]
    pub fn archive_completed(
        &self,
        serving: &HostSessionProof,
        live_terminals: &[crate::terminal_ipc::TerminalDescriptor],
        live_chats: &[Session],
        paused_terminals: &[TerminalId],
        paused_chats: &[TerminalId],
    ) -> Result<(), String> {
        let RetirementAcquisition::Acquired(guard) =
            RetirementGuard::acquire(&self.checkpoint_path)?
        else {
            return Err("Recovery evidence is busy; no completion was recorded".into());
        };
        self.archive_completed_with(
            &guard,
            serving,
            live_terminals,
            live_chats,
            paused_terminals,
            paused_chats,
        )
    }

    pub(crate) fn archive_completed_with(
        &self,
        guard: &RetirementGuard,
        serving: &HostSessionProof,
        live_terminals: &[crate::terminal_ipc::TerminalDescriptor],
        live_chats: &[Session],
        paused_terminals: &[TerminalId],
        paused_chats: &[TerminalId],
    ) -> Result<(), String> {
        guard.matches(&self.checkpoint_path)?;
        self.validate_current_inventory(
            serving,
            live_terminals,
            live_chats,
            paused_terminals,
            paused_chats,
        )?;
        let current = pending_retirement(&self.checkpoint_path, &self.daemon_binary)?
            .ok_or("Recovery completion no longer has its exact settled record")?;
        if current.checkpoint_hash != self.checkpoint_hash
            || current.outcome_hash != self.outcome_hash
        {
            return Err("The settled recovery changed before archival".into());
        }
        let sidecar = self
            .checkpoint_path
            .with_file_name(recovery_name(&self.checkpoint_hash));
        let bytes = read_checkpoint(&sidecar)?
            .ok_or("Settled recovery record disappeared before archival")?;
        if digest(&bytes) != self.outcome_hash {
            return Err("Original settled outcome changed before completion".into());
        }
        let record = decode_recovery_record(&self.checkpoint_path, &bytes)?;
        let checkpoint = read_settled_checkpoint(
            &self.checkpoint_path,
            &self.checkpoint_hash,
            &self.outcome_hash,
        )?;
        validate_settled_record(
            &record,
            &checkpoint,
            &self.checkpoint_path,
            &self.daemon_binary,
        )?;
        let chats: BTreeSet<_> = live_chats.iter().map(|chat| chat.id).collect();
        let mut additional = current.adopted_chat_descriptors;
        additional.retain(|chat| !record.adopted_chat_descriptors.contains(chat));
        for chat in live_chats.iter().filter(|chat| {
            chats.contains(&chat.id)
                && record.census.chats.iter().any(|known| {
                    captured_chat_alias(
                        &record.census,
                        known,
                        &record.normalized_issued_chat(chat),
                        serving,
                    )
                })
        }) {
            if !record.adopted_chat_descriptors.contains(chat) && !additional.contains(chat) {
                additional.push(chat.clone());
            }
        }
        record.validate_additional_issued_chats(&additional)?;
        commit_archive(guard, &self.checkpoint_path, &record, &bytes, additional)
    }
}

/// Serializes retirement helpers only. Daemon checkpoint writers never take
/// this guard, so callers may hold it across read-only socket proofs without
/// introducing a daemon/control-lock cycle. It conveys no restore authority.
#[derive(Debug)]
pub(crate) struct RetirementGuard {
    pub(super) lock: File,
    pub(super) checkpoint: PathBuf,
}
#[derive(Debug)]
pub(crate) enum RetirementAcquisition {
    Acquired(RetirementGuard),
    Busy,
}

pub(crate) enum RetirementClaimScope<'a> {
    Any,
    Source(&'a HostSessionProof),
    #[cfg(feature = "host")]
    Target(&'a Path),
}

/// Finish an interrupted move or find the archive a concurrent verifier placed.
/// An available archive permits a fresh verification of the serving inventory.
pub(crate) fn retirement_archive_available_for_source(
    checkpoint: &Path,
    source: &HostSessionProof,
) -> Result<bool, String> {
    if checkpoint_custody(checkpoint)?
        .next()
        .transpose()?
        .is_some()
        && let RetirementAcquisition::Acquired(guard) = RetirementGuard::acquire(checkpoint)?
        && guard.replay_checkpoint_claims(checkpoint, RetirementClaimScope::Source(source))?
    {
        return Ok(true);
    }

    // The other verifier may have finished before we scanned custody, or
    // while we waited on its lock. The retry will read and verify the archive.
    let Some((_, proof, record)) = load_retirement(checkpoint, None)? else {
        return Ok(false);
    };
    Ok(&record.source == source && open_checkpoint(&proof.archive_path)?.is_some())
}

// A child that another thread forks while the guard is held shares the
// lock's open file description until it reaches exec. Closing only this
// descriptor would leave the retirement lock held for that long.
impl Drop for RetirementGuard {
    fn drop(&mut self) {
        // SAFETY: the guard owns this open descriptor.
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl RetirementGuard {
    /// Complete the filesystem move after a verifier held custody of the
    /// exact settled checkpoint. This only completes archival.
    pub(crate) fn replay_checkpoint_claims(
        &self,
        checkpoint: &Path,
        scope: RetirementClaimScope<'_>,
    ) -> Result<bool, String> {
        let mut replayed = false;
        for custody in checkpoint_custody(checkpoint)? {
            let custody = custody?;
            let Some(hash) = checkpoint_claim_hash(&custody) else {
                continue;
            };
            let Some((_, proof, record)) = load_retirement(checkpoint, Some(hash))? else {
                continue;
            };
            let target = record
                .target
                .as_deref()
                .ok_or("Settled target is missing")?;
            match scope {
                RetirementClaimScope::Source(source) if &record.source != source => continue,
                #[cfg(feature = "host")]
                RetirementClaimScope::Target(expected) if target != expected => continue,
                _ => (),
            }
            let Some(bytes) = read_checkpoint(&custody)? else {
                continue;
            };
            if digest(&bytes) != proof.checkpoint_sha256 {
                continue;
            }
            self.matches(checkpoint)?;
            validate_settled_record(&record, &bytes, checkpoint, target)?;
            place_checkpoint_claim(&custody, &proof.archive_path, &bytes)?;
            sync_directory(
                checkpoint
                    .parent()
                    .ok_or("Checkpoint custody has no directory")?,
            )?;
            replayed = true;
        }
        Ok(replayed)
    }

    pub(crate) fn acquire(checkpoint: &Path) -> Result<RetirementAcquisition, String> {
        Self::acquire_for(checkpoint, std::time::Duration::from_secs(2))
    }

    pub(super) fn acquire_for(
        checkpoint: &Path,
        timeout: std::time::Duration,
    ) -> Result<RetirementAcquisition, String> {
        let directory = checkpoint
            .parent()
            .ok_or("Recovery storage has no directory")?;
        validate_private_directory(directory)?;
        let directory = fs::canonicalize(directory).map_err(|e| e.to_string())?;
        let name = checkpoint
            .file_name()
            .ok_or("Recovery checkpoint has no name")?;
        let path = directory.join(".daemon-upgrade.retirement.lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|e| e.to_string())?;
        let metadata = lock.metadata().map_err(|e| e.to_string())?;
        if !private_single_file(&metadata) {
            return Err("Retirement lock is not a private regular file".into());
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if !matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) {
                return Err(error.to_string());
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Ok(RetirementAcquisition::Busy);
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(20)));
        }
        let current = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
            return Err("Retirement lock changed while it was acquired".into());
        }
        sweep_archive_temporaries(&directory);
        Ok(RetirementAcquisition::Acquired(Self {
            lock,
            checkpoint: directory.join(name),
        }))
    }
    pub(super) fn matches(&self, checkpoint: &Path) -> Result<(), String> {
        let directory = fs::canonicalize(
            checkpoint
                .parent()
                .ok_or("Recovery storage has no directory")?,
        )
        .map_err(|e| e.to_string())?;
        if directory.join(
            checkpoint
                .file_name()
                .ok_or("Recovery checkpoint has no name")?,
        ) != self.checkpoint
        {
            return Err("Retirement guard belongs to different recovery storage".into());
        }
        let held = self.lock.metadata().map_err(|e| e.to_string())?;
        let current = fs::symlink_metadata(directory.join(".daemon-upgrade.retirement.lock"))
            .map_err(|e| e.to_string())?;
        if !private_single_file(&held) || current.dev() != held.dev() || current.ino() != held.ino()
        {
            return Err("Retirement lock changed during verification".into());
        }
        Ok(())
    }
}

pub(super) fn private_single_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == crate::daemon::current_uid()
        && metadata.mode() & 0o077 == 0
        && metadata.nlink() == 1
}

// Legacy writers did not lock temporary OFDs. Prove no same-UID process has
// the inode open before unlinking, rather than guessing from age or a lock.
#[cfg(test)]
pub(super) fn unopened_temporary(metadata: &fs::Metadata, own_fd: i32) -> bool {
    unopened_temporary_at(metadata, own_fd, Path::new("/proc"))
}

pub(super) fn unopened_temporary_at(
    metadata: &fs::Metadata,
    own_fd: i32,
    proc_root: &Path,
) -> bool {
    let Ok(processes) = fs::read_dir(proc_root) else {
        return false;
    };
    for entry in processes {
        let Ok(entry) = entry else {
            return false;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let process = entry.path();
        // /proc/PID ownership changes for nondumpable processes. Only the
        // kernel status Uid fields route same-user processes; uncertainty
        // means potentially open, so old temporary evidence is retained.
        let status = match File::open(process.join("status")) {
            Ok(file) => {
                let mut bytes = Vec::new();
                if file.take(64 * 1024 + 1).read_to_end(&mut bytes).is_err()
                    || bytes.len() > 64 * 1024
                {
                    return false;
                }
                bytes
            }
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
                continue;
            }
            Err(_) => return false,
        };
        let Some(uids) = status_uids(&status) else {
            return false;
        };
        if !uids.contains(&crate::daemon::current_uid()) {
            continue;
        }
        let descriptors = match fs::read_dir(process.join("fd")) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        for descriptor in descriptors {
            let Ok(descriptor) = descriptor else {
                return false;
            };
            if pid == std::process::id()
                && descriptor
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<i32>().ok())
                    == Some(own_fd)
            {
                continue;
            }
            match fs::metadata(descriptor.path()) {
                Ok(m) if m.dev() == metadata.dev() && m.ino() == metadata.ino() => return false,
                Ok(_) => {}
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {}
                Err(_) => return false,
            }
        }
    }
    true
}

pub(super) fn status_uids(bytes: &[u8]) -> Option<[u32; 4]> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut fields = text
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_ascii_whitespace();
    let uids = [
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ];
    fields.next().is_none().then_some(uids)
}

pub(super) fn sweep_archive_temporaries(directory: &Path) {
    sweep_archive_temporaries_at(directory, Path::new("/proc"));
}

pub(super) fn sweep_archive_temporaries_at(directory: &Path, proc_root: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut candidates = 0;
    let mut removed = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // tempfile's six random ASCII characters only. In particular this
        // excludes .recovery-capture-*, every checkpoint custody path, and all
        // content-addressed permanent evidence.
        let suffix = name
            .strip_prefix(".recovery-")
            .or_else(|| name.strip_prefix(".retirement-"));
        if !suffix.is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric())) {
            continue;
        }
        candidates += 1;
        if candidates > 64 {
            break;
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(entry.path())
        {
            Ok(f) => f,
            Err(_) => continue,
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        if !private_single_file(&metadata)
            || metadata.len() > LIMIT
            || !unopened_temporary_at(&metadata, file.as_raw_fd(), proc_root)
        {
            continue;
        }
        let Ok(current) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if current.dev() == metadata.dev()
            && current.ino() == metadata.ino()
            && private_single_file(&current)
        {
            match fs::remove_file(entry.path()) {
                Ok(()) => removed = true,
                Err(error) => {
                    tracing::warn!(%error,"orphan retirement temporary could not be removed")
                }
            }
        }
    }
    if removed && let Err(error) = sync_directory(directory) {
        tracing::warn!(%error,"orphan retirement cleanup could not be synced");
    }
}

pub(super) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and outlive the call.
    #[cfg(target_os = "linux")]
    let renamed = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: as above; RENAME_EXCL is Darwin's no-replace rename.
    #[cfg(target_os = "macos")]
    let renamed = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if renamed == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! { pub(super) static ARCHIVE_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> = const { std::cell::RefCell::new(None) }; }
#[cfg(any(test, feature = "test-support"))]
pub fn archive_test_hook(stage: &str) {
    ARCHIVE_TEST_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(stage);
        }
    });
}

/// Once renamed, this is checkpoint custody, never orphan scratch space.
/// Any failed restore leaves the exact path available for inspection.
pub(super) fn archive_claimed_checkpoint(
    checkpoint: &Path,
    archive: &Path,
    expected: &[u8],
) -> Result<(), String> {
    let custody = checkpoint.with_file_name(format!(
        "{CHECKPOINT_CUSTODY_PREFIX}{}.{}.json",
        digest(expected),
        uuid::Uuid::new_v4()
    ));
    #[cfg(any(test, feature = "test-support"))]
    archive_test_hook("before-claim");
    match rename_noreplace(checkpoint, &custody) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return if read_checkpoint(archive)?.as_deref() == Some(expected) {
                Ok(())
            } else {
                Err("Checkpoint disappeared without its exact verified archive".into())
            };
        }
        Err(error) => return Err(error.to_string()),
    }
    let directory = checkpoint
        .parent()
        .ok_or("Checkpoint custody has no directory")?;
    // Make custody durable before removing its name. Replay requires the
    // exact original bytes and the already-published retirement proof.
    let result = (|| {
        sync_directory(directory)?;
        #[cfg(any(test, feature = "test-support"))]
        archive_test_hook("after-claim");
        place_checkpoint_claim(&custody, archive, expected)?;
        sync_directory(directory)
    })();
    if let Err(error) = result {
        if fs::symlink_metadata(&custody).is_ok() {
            match rename_noreplace(&custody, checkpoint) {
                Ok(()) => {
                    sync_directory(directory)?;
                    return Err(format!(
                        "{error}; claimed bytes were safely restored to {}",
                        checkpoint.display()
                    ));
                }
                Err(restore) => {
                    return Err(format!(
                        "{error}; current checkpoint was kept and claimed evidence remains at {} (restore refused: {restore})",
                        custody.display()
                    ));
                }
            }
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn checkpoint_claim_hash(custody: &Path) -> Option<&str> {
    let (hash, nonce) = custody
        .file_name()?
        .to_str()?
        .strip_prefix(CHECKPOINT_CUSTODY_PREFIX)?
        .strip_suffix(".json")?
        .split_once('.')?;
    (valid_hash(hash) && uuid::Uuid::parse_str(nonce).is_ok_and(|id| id.to_string() == nonce))
        .then_some(hash)
}

pub(super) fn place_checkpoint_claim(
    custody: &Path,
    archive: &Path,
    expected: &[u8],
) -> Result<(), String> {
    let bytes = read_checkpoint(custody)?.ok_or("Claimed checkpoint disappeared")?;
    if bytes != expected {
        return Err("Canonical checkpoint changed before the archive claim".into());
    }
    super::super::handoff::validate_checkpoint_at(custody, &bytes)?;
    match rename_noreplace(custody, archive) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if read_checkpoint(archive)?.as_deref() != Some(expected) {
                return Err("Archive destination contains different evidence".into());
            }
            // Both copies are fully verified and identical.
            fs::remove_file(custody).map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn atomic_metadata(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let directory = path.parent().ok_or("Recovery metadata has no directory")?;
    validate_private_directory(directory)?;
    // Refuse unsafe existing entries rather than replacing a symlink or a
    // multiply linked file, even though rename itself would not follow it.
    read_checkpoint(path)?;
    encoded_size(value, LIMIT as usize)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".recovery-")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(directory)
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(temporary.as_file_mut(), value).map_err(|e| e.to_string())?;
    temporary.as_file().sync_all().map_err(|e| e.to_string())?;
    temporary.persist(path).map_err(|e| e.to_string())?;
    sync_directory(directory)
}

pub(super) fn sync_directory(directory: &Path) -> Result<(), String> {
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|e| e.to_string())
}

pub(super) fn publish_active_retirement(
    checkpoint: &Path,
    active: &ActiveRecovery,
) -> Result<(), String> {
    let path = checkpoint.with_file_name(ACTIVE_RECOVERY);
    let usable = match read_checkpoint(&path) {
        Ok(None) => true,
        Ok(Some(bytes)) => serde_json::from_slice::<ActiveRecovery>(&bytes).is_ok_and(|pointer| {
            pointer.version == 2
                && valid_hash(&pointer.checkpoint_hash)
                && valid_hash(&pointer.retirement_hash)
        }),
        Err(_) => false,
    };
    let quarantine = if usable {
        None
    } else {
        let retained =
            checkpoint.with_file_name(format!(".retirement-pointer.{}.json", uuid::Uuid::new_v4()));
        match rename_noreplace(&path, &retained) {
            Ok(()) => {
                sync_directory(
                    checkpoint
                        .parent()
                        .ok_or("Retirement pointer has no directory")?,
                )?;
                Some(retained)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        }
    };
    atomic_metadata(&path, active).map_err(|error| match quarantine {
        Some(ref path) => format!(
            "{error}; previous pointer evidence was retained at {}",
            path.display()
        ),
        None => error,
    })
}

pub(super) fn commit_archive(
    guard: &RetirementGuard,
    checkpoint: &Path,
    record: &RecoveryRecord,
    outcome: &[u8],
    additional: Vec<Session>,
) -> Result<(), String> {
    guard.matches(checkpoint)?;
    let archive = archive_path(checkpoint, &record.checkpoint_hash);
    let current = read_checkpoint(checkpoint)?;
    let prior = if current.is_some() {
        scoped_retirement(checkpoint,record.target.as_deref().ok_or("Settled target is missing")?,Some(&record.source),Some(&record.checkpoint_hash)).unwrap_or_else(|error| {tracing::warn!(%error,"unusable prior retirement pointer was ignored for an independently verified canonical checkpoint");None})
    } else {
        load_retirement(checkpoint, Some(&record.checkpoint_hash))?
    };
    if let Some(bytes) = &current {
        if digest(bytes) != record.checkpoint_hash {
            return Err(
                "Prepared checkpoint changed before archival; all evidence was preserved".into(),
            );
        }
        if fs::symlink_metadata(&archive).is_ok()
            && read_checkpoint(&archive)?.as_ref() != Some(bytes)
        {
            return Err("Prepared archive destination contains different evidence; canonical bytes were kept".into());
        }
    } else {
        let (_, proof, _) = prior
            .as_ref()
            .ok_or("Prepared checkpoint has no matching immutable retirement")?;
        let bytes = read_checkpoint(&archive)?
            .ok_or("Prepared checkpoint and its archive are both missing")?;
        if proof.outcome_sha256 != digest(outcome) || digest(&bytes) != record.checkpoint_hash {
            return Err("Prepared archive does not match its immutable original outcome".into());
        }
    }
    let previous = prior
        .as_ref()
        .map(|(_, proof, _)| proof.retirement_sha256.clone());
    let same = prior
        .as_ref()
        .is_some_and(|(retired, _, _)| retired.adopted_chat_descriptors == additional);
    let retirement_hash = if same {
        previous.unwrap()
    } else {
        let directory = checkpoint
            .parent()
            .ok_or("Recovery storage has no directory")?;
        let store = super::super::handoff::Store::observe_directory(directory)?
            .ok_or("Recovery lineage store disappeared")?;
        let chat_history = if additional.is_empty() {
            None
        } else {
            store.archive_recovery_chats(&additional)?
        };
        let retired = Retirement {
            version: 1,
            checkpoint_hash: record.checkpoint_hash.clone(),
            outcome_hash: digest(outcome),
            source: record.source.clone(),
            job: record.job.clone(),
            request_identity: record.request_identity.clone(),
            archive_path: archive.clone(),
            adopted_chat_descriptors: Vec::new(),
            chat_history,
            previous,
        };
        encoded_size(&retired, LIMIT as usize)?;
        let bytes = serde_json::to_vec(&retired).map_err(|e| e.to_string())?;
        let hash = digest(&bytes);
        let path = retirement_path(checkpoint, &hash);
        match read_checkpoint(&path)? {
            Some(existing) if existing == bytes => {}
            Some(_) => {
                return Err("Immutable retirement destination contains different bytes".into());
            }
            None => {
                let directory = path.parent().ok_or("Retirement has no directory")?;
                let mut file = tempfile::Builder::new()
                    .prefix(".retirement-")
                    .permissions(fs::Permissions::from_mode(0o600))
                    .tempfile_in(directory)
                    .map_err(|e| e.to_string())?;
                file.write_all(&bytes)
                    .and_then(|()| file.as_file().sync_all())
                    .map_err(|e| e.to_string())?;
                if let Err(error) = file.persist_noclobber(&path)
                    && read_checkpoint(&path)?.as_deref() != Some(&bytes)
                {
                    return Err(error.to_string());
                }
                sync_directory(directory)?;
            }
        }
        hash
    };
    // This mutable pointer is durable routing intent, not completion proof.
    // Keeping it before the claim makes a crash discoverable; archived_proof
    // independently requires the actual exact archive before proving a move.
    // Original outcomes and content-addressed generations remain immutable.
    if read_checkpoint(&checkpoint.with_file_name(recovery_name(&record.checkpoint_hash)))?
        .as_deref()
        != Some(outcome)
    {
        return Err("Original settled outcome changed before archival".into());
    }
    publish_active_retirement(
        checkpoint,
        &ActiveRecovery {
            version: 2,
            checkpoint_hash: record.checkpoint_hash.clone(),
            retirement_hash,
            target: record.target.clone(),
            source: Some(record.source.clone()),
        },
    )?;
    if let Some(bytes) = current {
        archive_claimed_checkpoint(checkpoint, &archive, &bytes)?;
    }
    sync_directory(
        checkpoint
            .parent()
            .ok_or("Recovery storage has no directory")?,
    )
}

pub(super) fn validate_private_directory(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_dir()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
    {
        return Err("Recovery evidence directory is not privately owned".into());
    }
    Ok(())
}
