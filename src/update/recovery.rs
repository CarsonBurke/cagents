//! Transaction-bound proof that an update left a usable service.
//! Ordinary verification reads evidence. Retiring verification can finish
//! archiving the exact settled checkpoint.
use super::*;
use crate::digest::sha256_hex;
use crate::{
    model::{HostSessionProof, TerminalContinuity, TerminalSession},
    terminal_ipc::{StartupState, TerminalDescriptor},
};
use source::BusyPatience;
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;

const VERSION: u8 = 1;
/// How long the update lets `verify-update-census` run before stopping it.
pub(super) const VERIFIER_LIMIT: Duration = Duration::from_secs(20);
/// The detail of the receipt a coordinator saves before it runs the target's
/// verifier, so a stale usable receipt cannot stand in for that run. Every
/// release since 0.2.3 writes exactly this text; a window that reads it knows
/// a verifier is, or was, running.
const PENDING_VERIFICATION: &str = "Fresh readiness verification is pending";
/// The deadline, from the start of one verifier run, that every inventory
/// fence of that run shares. No fence is sent unless its admission wait and a
/// prompt reply fit before this deadline, so a daemon that is busy, steadily
/// or on and off, is reported in the run's own receipt. The rest of
/// [`VERIFIER_LIMIT`] covers starting, connecting and the ordinary reads, which
/// need no exclusive admission.
const VERIFIER_BUSY_PATIENCE: Duration = Duration::from_secs(10);
pub(crate) const CENSUS_ENV: &str = "CAGENTS_INSTALL_CENSUS_PATH";
pub(crate) const OUTCOME_ENV: &str = "CAGENTS_INSTALL_OUTCOME_PATH";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Census {
    version: u8,
    pub transaction: String,
    pub source: Option<HostSessionProof>,
    terminals: Vec<TerminalSession>,
    chats: Vec<crate::chat::Session>,
    #[serde(default)]
    checkpoint_before: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Usable {
        serving: HostSessionProof,
        terminals: usize,
        chats: usize,
        #[serde(default)]
        paused_terminals: Vec<crate::model::TerminalId>,
        #[serde(default)]
        paused_chats: Vec<crate::model::TerminalId>,
    },
    /// A verified absence is useful for staging a fresh installation, but is
    /// deliberately not a usable daemon or a completed daemon replacement.
    NoSource,
    NeedsTargetRecovery {
        checkpoint_digest: String,
        source: HostSessionProof,
    },
    Unverified {
        serving: Option<HostSessionProof>,
        readiness: Option<StartupState>,
        surviving_terminals: usize,
        expected_terminals: usize,
        missing: Vec<crate::model::TerminalId>,
        unexpected: Vec<crate::model::TerminalId>,
        changed: Vec<crate::model::TerminalId>,
        detail: String,
    },
    RestartPermitted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    version: u8,
    pub transaction: String,
    pub census_digest: String,
    pub outcome: Outcome,
    #[serde(default)]
    checkpoint_before: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetRecoveryRequired {
    pub transaction: String,
    pub census_digest: String,
    pub checkpoint_digest: String,
    pub source: HostSessionProof,
    pub checkpoint_before: Option<String>,
    #[serde(default)]
    pub recovery_command: Option<String>,
}
impl std::fmt::Display for TargetRecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(command) = &self.recovery_command {
            return write!(
                f,
                "The previous build cannot recover this Prepared checkpoint. Its saved panes and checkpoint are retained; background service readiness is unverified. Run this exact command to recover through the retained target without starting providers: {command}"
            );
        }
        write!(
            f,
            "The previous build cannot recover this Prepared checkpoint. Its saved panes and checkpoint are retained; terminal readiness is unverified. Keep the checkpoint for the staged build's recovery owner (transaction {}). Run `cagents --no-start daemon status` and `cagents --no-start terminal list` to inspect what is serving. Do not restart the previous build or delete the checkpoint.",
            self.transaction
        )
    }
}
impl std::error::Error for TargetRecoveryRequired {}

impl Census {
    pub(super) fn retirement_archive_available(&self) -> bool {
        let Some(source) = &self.source else {
            return false;
        };
        let find_archive = || {
            let Some(store) = crate::upgrade::handoff::Store::existing()? else {
                return Ok(false);
            };
            crate::upgrade::recovery::retirement_archive_available_for_source(&store.path, source)
        };
        find_archive().unwrap_or_else(|error| {
            tracing::warn!(%error, "checkpoint archival could not be confirmed or completed");
            false
        })
    }

    pub(super) fn has_recorded_chat(&self, id: crate::model::TerminalId) -> bool {
        self.chats.iter().any(|chat| {
            chat.id == id
                && chat
                    .launch
                    .session_id
                    .as_ref()
                    .is_some_and(|identity| !identity.trim().is_empty())
        })
    }

    fn from_recovered(
        transaction: String,
        recovered: &crate::upgrade::recovery::AlreadyRecovered,
    ) -> Result<Self, UpdateError> {
        // Only the shared exact checkpoint/request/partition classifier can
        // produce this value. Its complete original scope is distinct from a
        // fresh current roster or metadata-only discovery candidate.
        let census = Self {
            version: VERSION,
            transaction,
            source: Some(recovered.source.clone()),
            terminals: recovered.census.terminals.clone(),
            chats: recovered.census.chats.clone(),
            checkpoint_before: Some(recovered.checkpoint_hash().to_owned()),
        };
        census.validate()?;
        Ok(census)
    }

    pub(super) fn from_pending(
        transaction: String,
        pending: &crate::upgrade::recovery::PendingRecovery,
    ) -> Result<Self, UpdateError> {
        if !pending.original_census_complete {
            return Err(invalid(
                "The complete pre-update census is unavailable; an empty or checkpoint-only source cannot establish recovery",
            ));
        }
        let census = Self {
            version: VERSION,
            transaction,
            source: Some(pending.source.clone()),
            terminals: pending.census.terminals.clone(),
            chats: pending.census.chats.clone(),
            checkpoint_before: Some(pending.checkpoint_hash.clone()),
        };
        census.validate()?;
        Ok(census)
    }

    pub fn capture(transaction: String, busy: BusyPatience) -> Result<Self, UpdateError> {
        Self::capture_with_candidate(transaction, None, busy)
    }

    fn capture_with_candidate(
        transaction: String,
        candidate_cli: Option<&Path>,
        busy: BusyPatience,
    ) -> Result<Self, UpdateError> {
        if crate::device::is_remote() {
            return Err(invalid("Update census requires the local service"));
        }
        if uuid::Uuid::parse_str(&transaction).is_err() {
            return Err(invalid("Invalid update census transaction"));
        }
        // A retained checkpoint is a source, even after its process exits.
        // Never replace that inventory with an empty socket observation.
        let handled = inspect_capture_source(candidate_cli, busy)?;
        match observe(busy) {
            Ok((source, terminals, chats, readiness)) => {
                require_captured_owner(handled.as_ref(), Some(&source))?;
                if readiness != StartupState::Ready {
                    return Err(invalid(
                        "The background service is not ready. Run `cagents --no-start daemon status` and inspect retained recovery before updating.",
                    ));
                }
                let checkpoint = checkpoint_status()?;
                if handled.is_none()
                    && checkpoint.as_ref().is_some_and(|status| {
                        status.phase == crate::upgrade::handoff::Phase::Prepared
                    })
                {
                    // A preparation may have appeared during the socket read.
                    // Admit its serving replacement under the same strict
                    // rule before recording the current source inventory.
                    let now_handled = inspect_capture_source(candidate_cli, busy)?;
                    require_captured_owner(now_handled.as_ref(), Some(&source))?;
                    if now_handled.is_none() {
                        return Err(invalid(
                            "The Prepared checkpoint changed during census capture; its retained inventory was kept",
                        ));
                    }
                }
                let census = Self {
                    version: VERSION,
                    transaction,
                    source: Some(source),
                    terminals: terminals.into_iter().map(|t| t.session).collect(),
                    chats,
                    checkpoint_before: checkpoint.map(|s| s.digest),
                };
                census.validate()?;
                Ok(census)
            }
            Err(error) => {
                // A settled Prepared checkpoint never turns into an empty
                // source merely because its verified replacement exits here.
                require_captured_owner(handled.as_ref(), None)?;
                if checkpoint_status()?
                    .is_some_and(|status| status.phase == crate::upgrade::handoff::Phase::Prepared)
                {
                    inspect_capture_source(candidate_cli, busy)?;
                    return Err(invalid(
                        "The recovered background service changed or exited during census capture; its retained source inventory was kept, and no empty census was created",
                    ));
                }
                let paths =
                    crate::daemon::RuntimePaths::discover().map_err(|e| invalid(e.to_string()))?;
                if !crate::daemon::HostLease::is_held(&paths).map_err(|e| invalid(e.to_string()))?
                    && crate::descriptor::connect_settled(&paths.socket).is_err_and(|e| {
                        matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        )
                    })
                {
                    let checkpoint = checkpoint_status()?;
                    if checkpoint.as_ref().is_some_and(|status| {
                        status.phase == crate::upgrade::handoff::Phase::Prepared
                    }) {
                        inspect_capture_source(candidate_cli, busy)?;
                        return Err(invalid(
                            "A Prepared checkpoint appeared during census capture; its source inventory was kept, and no empty census was created",
                        ));
                    }
                    Ok(Self {
                        version: VERSION,
                        transaction,
                        source: None,
                        terminals: vec![],
                        chats: vec![],
                        checkpoint_before: checkpoint.map(|s| s.digest),
                    })
                } else {
                    Err(error)
                }
            }
        }
    }
    fn validate(&self) -> Result<(), UpdateError> {
        let terminals: BTreeSet<_> = self.terminals.iter().map(|t| t.id).collect();
        let chats: BTreeSet<_> = self.chats.iter().map(|t| t.id).collect();
        if self.version != VERSION
            || uuid::Uuid::parse_str(&self.transaction).is_err()
            || terminals.len() != self.terminals.len()
            || chats.len() != self.chats.len()
            || self.terminals.len() > crate::upgrade::handoff::MAX_TERMINALS
            || self.chats.len() > crate::upgrade::handoff::MAX_CHATS
            || self.source.as_ref().is_some_and(|p| !p.is_complete())
            || (self.source.is_none() && (!self.terminals.is_empty() || !self.chats.is_empty()))
        {
            return Err(invalid(
                "Invalid or duplicate update census; no recovery was authorized",
            ));
        }
        Ok(())
    }
    pub(crate) fn digest(&self) -> Result<String, UpdateError> {
        Ok(sha256_hex(serde_json::to_vec(self)?))
    }
    /// How conversation `id` was launched.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn chat_launch(&self, id: crate::model::TerminalId) -> Option<&crate::chat::Launch> {
        let chat = self.chats.iter().find(|chat| chat.id == id)?;
        Some(&chat.launch)
    }

    pub fn load(path: &Path) -> Result<Self, UpdateError> {
        let census: Self = serde_json::from_slice(&read_private(path, JOB_STATE_LIMIT)?)?;
        census.validate()?;
        Ok(census)
    }
    /// The census as its file holds it: the bytes [`Self::digest`] covers.
    fn encoded(&self) -> Result<Vec<u8>, UpdateError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() as u64 > JOB_STATE_LIMIT {
            return Err(invalid(
                "The terminal census exceeds its private size limit; keep the service running and close some terminals before retrying",
            ));
        }
        Ok(bytes)
    }
    pub fn save(&self, path: &Path) -> Result<(), UpdateError> {
        let bytes = self.encoded()?;
        let mut file = private_create(path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        File::open(
            path.parent()
                .ok_or_else(|| invalid("Census needs a private directory"))?,
        )?
        .sync_all()?;
        Ok(())
    }
    /// Saves this as `job`'s census, in place of one from an earlier
    /// confirmation: only the inventory the update last read is acted on.
    pub(super) fn save_for(&self, state: &Path, job: &str) -> Result<(), UpdateError> {
        write_state_bytes(state, &census_name(job), &self.encoded()?)
    }
    fn receipt(&self, outcome: Outcome) -> Result<Receipt, UpdateError> {
        Ok(Receipt {
            version: VERSION,
            transaction: self.transaction.clone(),
            census_digest: self.digest()?,
            outcome,
            checkpoint_before: self.checkpoint_before.clone(),
        })
    }
    /// The receipt for a verification that `error` ended before the inventory
    /// was read. A daemon that answered only that it was busy is recorded as
    /// serving, with no terminal verified; it was not observed to lose any.
    pub(crate) fn unobserved(&self, error: &UpdateError) -> Result<Receipt, UpdateError> {
        match error {
            UpdateError::SourceBusy { serving, message } => self.receipt(Outcome::Unverified {
                serving: Some(serving.as_ref().clone()),
                readiness: None,
                surviving_terminals: 0,
                expected_terminals: self.terminals.len(),
                missing: vec![],
                unexpected: vec![],
                changed: vec![],
                detail: message.clone(),
            }),
            error => self.unverified(error.to_string()),
        }
    }
    pub(crate) fn unverified(&self, detail: String) -> Result<Receipt, UpdateError> {
        self.receipt(Outcome::Unverified {
            serving: None,
            readiness: None,
            surviving_terminals: 0,
            expected_terminals: self.terminals.len(),
            missing: self.terminals.iter().map(|t| t.id).collect(),
            unexpected: vec![],
            changed: vec![],
            detail,
        })
    }
    fn terminal_sources(&self) -> impl Iterator<Item = &TerminalSession> {
        self.terminals.iter().chain(
            self.chats
                .iter()
                .filter_map(|chat| chat.terminal.as_deref()),
        )
    }

    /// `outcome`, saying first which of the agents this census lists run on
    /// without their consoles: those are what the serving daemon left out of
    /// its inventory, and the person can reconnect them.
    fn naming_consoles(
        &self,
        mut outcome: Outcome,
        mut disconnected: Vec<crate::chat::unfinished::Chat>,
    ) -> Outcome {
        use crate::chat::unfinished;
        /// Enough of a reason to act on; the pane shows all of it.
        const REASON_CHARS: usize = 300;
        disconnected.retain(|chat| {
            self.terminal_sources()
                .any(|terminal| terminal.id == chat.session)
                || self.chats.iter().any(|known| known.id == chat.session)
        });
        if let Outcome::Unverified { detail, .. } = &mut outcome
            && let Some(mut said) = unfinished::disconnected_consoles(&disconnected)
        {
            if let [chat] = disconnected.as_slice()
                && let Some(reason) = &chat.fact.detail
            {
                let reason = unfinished::one_line(reason, REASON_CHARS);
                said.push_str(&format!(" Why: {}.", reason.trim_end_matches('.')));
            }
            *detail = format!("{said} Press Try again in the pane to reconnect. {detail}");
        }
        outcome
    }

    /// Reads the serving inventory, asking a busy daemon again within `busy`.
    pub fn verify(&self, busy: BusyPatience) -> Result<Receipt, UpdateError> {
        self.verify_mode(busy, false)
    }

    pub(super) fn verify_completion(&self, busy: BusyPatience) -> Result<Receipt, UpdateError> {
        self.verify_mode(busy, true)
    }

    fn verify_mode(
        &self,
        busy: BusyPatience,
        completing_update: bool,
    ) -> Result<Receipt, UpdateError> {
        #[cfg(not(target_os = "linux"))]
        let _ = completing_update;
        match observe_with(busy, |client, proof, terminals, chats, target| {
            // Evidence failure must not discard the independently observed
            // serving owner or skip the closing readiness/inventory fences.
            let evidence = (|| -> Result<_, UpdateError> {
                #[cfg(target_os = "linux")]
                if completing_update && self.source.as_ref() != Some(proof) {
                    client.require_workspace_reopened()?;
                }
                client.read_terminal_lineage(terminals, self.terminal_sources())?;
                let lineage = crate::upgrade::handoff::Store::existing()
                    .and_then(|store| {
                        store
                            .map_or_else(|| Ok(Default::default()), |store| store.recovered_chats())
                    })
                    .map_err(invalid)?;
                let original_source = self.source.as_ref().filter(|source| *source != proof);
                let prepared = if let Some(original_source) = original_source {
                    crate::upgrade::recovery::verified::VerifiedView::load_for_source(
                        original_source,
                        proof,
                        target,
                        terminals,
                        chats,
                    )
                    .map_err(invalid)?
                } else {
                    None
                };
                let paused_ready =
                    if let Some(original_source) = original_source.filter(|_| prepared.is_none()) {
                        crate::upgrade::recovery::verified::ready::ReadyView::load_for_source(
                            original_source,
                            proof,
                            target,
                            terminals,
                            chats,
                        )
                        .map_err(invalid)?
                    } else {
                        None
                    };
                Ok((lineage, prepared, paused_ready))
            })();
            // A disconnected console is never listed, so a whole roster needs
            // no such question.
            let whole = self
                .terminal_sources()
                .all(|saved| terminals.iter().any(|listed| listed.session.id == saved.id));
            let disconnected = if whole {
                Vec::new()
            } else {
                client.disconnected_consoles()
            };
            Ok((evidence, disconnected))
        }) {
            Ok((
                (proof, terminals, chats, readiness),
                (Ok((lineage, prepared, paused_ready)), disconnected),
            )) => {
                let mut outcome = compare_with_recovery(
                    self,
                    &proof,
                    &terminals,
                    &chats,
                    &lineage,
                    prepared.as_ref(),
                    paused_ready.as_ref(),
                );
                if readiness != StartupState::Ready {
                    outcome=match outcome {
                        Outcome::Unverified {surviving_terminals,expected_terminals,missing,unexpected,changed,..}=>Outcome::Unverified {serving:Some(proof),readiness:Some(readiness),surviving_terminals,expected_terminals,missing,unexpected,changed,detail:"The daemon answered but is not Ready; retained or pending restoration is not usable recovery".into()},
                        _=>Outcome::Unverified {serving:Some(proof),readiness:Some(readiness),surviving_terminals:self.terminals.len(),expected_terminals:self.terminals.len(),missing:vec![],unexpected:vec![],changed:vec![],detail:"The listed inventory matches but the daemon is not Ready; recovery is unverified".into()},
                    };
                }
                self.receipt(self.naming_consoles(outcome, disconnected))
            }
            Ok((observation, (Err(error), disconnected))) => self.receipt(
                self.naming_consoles(unverified_evidence(self, observation, error), disconnected),
            ),
            Err(error) => self.unobserved(&error),
        }
    }
    /// A release worker may predate the replacement's wire protocol. Ask the
    /// confirmed target CLI for a fresh read-only proof instead of decoding a
    /// new wire through the old worker or treating protocol rejection as death.
    pub(crate) fn verify_with_target(
        &self,
        target: &Path,
        state: &Path,
        job: &str,
    ) -> Result<Receipt, UpdateError> {
        self.verify_with_target_mode(target, state, job, false)
    }

    pub(super) fn verify_with_target_retiring(
        &self,
        target: &Path,
        state: &Path,
        job: &str,
    ) -> Result<Receipt, UpdateError> {
        self.verify_with_target_mode(target, state, job, true)
    }

    /// Run the same authenticated verifier without depending on the update
    /// directory that could not record its receipt. The temporary result is
    /// scoped to this census and is never treated as a durable job receipt.
    #[cfg(target_os = "linux")]
    pub(super) fn verify_with_target_transient(
        &self,
        target: &Path,
    ) -> Result<Receipt, UpdateError> {
        let scratch = tempfile::Builder::new()
            .prefix("update-verifier-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(crate::instance::runtime_directory()?)?;
        self.verify_with_target(target, scratch.path(), &self.transaction)
    }

    fn verify_with_target_mode(
        &self,
        target: &Path,
        state: &Path,
        job: &str,
        retire: bool,
    ) -> Result<Receipt, UpdateError> {
        let executable = target.join("bin/cagents");
        let before = match fs::symlink_metadata(&executable) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound && target.exists() => {
                return self.unverified(
                    "The selected installation's recovery verifier is unavailable".into(),
                );
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let busy = BusyPatience::shared_for(VERIFIER_BUSY_PATIENCE);
                let mut receipt = self.verify_completion(busy)?;
                if retire && !receipt.usable() && self.retirement_archive_available() {
                    receipt = self.verify_completion(busy)?;
                }
                if retire && receipt.usable() {
                    retire_current_service(busy)?;
                    return self.verify_completion(busy);
                }
                return Ok(receipt);
            }
            Err(e) => return self.unverified(e.to_string()),
        };
        if !before.is_file()
            || !crate::install_guard::trusted_executable_owner(before.uid())
            || before.mode() & 0o022 != 0
        {
            return self
                .unverified("The recovery verifier executable is unsafe; it was not run".into());
        }
        let census_path = census_path(state, job);
        // Tests and direct integrations may supply a census before persistence.
        if !census_path.exists() {
            self.save(&census_path)?;
        }
        let expected = Census::load(&census_path)?;
        if expected.digest()? != self.digest()? {
            return self.unverified("The saved census changed before recovery verification".into());
        }
        let receipt_path = outcome_path(state, job);
        // A stale usable receipt must never substitute for this probe.
        let pending = self.unverified(PENDING_VERIFICATION.into())?;
        pending.save(&receipt_path)?;
        let mut command = Command::new(&executable);
        command
            .args(["--no-start", "daemon", "verify-update-census", "--census"])
            .arg(&census_path)
            .arg("--outcome")
            .arg(&receipt_path);
        if retire {
            command.arg("--retire");
        }
        crate::install_guard::sanitize_child_environment(&mut command);
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        let executed = bounded_command(
            &mut command,
            "Recovery readiness verification",
            SMALL_ASSET_LIMIT,
            VERIFIER_LIMIT,
            &CancellationToken::new(),
        );
        let after = fs::symlink_metadata(&executable)?;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return self.unverified("The recovery verifier changed during execution".into());
        }
        let receipt: Receipt =
            serde_json::from_slice(&read_private(&receipt_path, JOB_STATE_LIMIT)?)?;
        receipt.matches(self)?;
        match executed {
            Err(error) if receipt == pending => Err(error),
            Err(_) if receipt.usable() => self.unverified(
                "The verifier did not finish successfully; its partial receipt is not readiness proof".into(),
            ),
            _ => Ok(receipt),
        }
    }
    /// Inspection is read-only. A Prepared checkpoint never authorizes an old
    /// restart; the capable-target owner must prove job causality and custody.
    ///
    /// `installer` is the program an installer is installing. Its refusal says
    /// how to go on; an update worker's doesn't, as it is still at work.
    /// Nobody may start the previous version over either checkpoint, as that
    /// could start a second agent in a chat, so the steps set it aside first.
    pub(crate) fn inspect_restart(&self, installer: Option<&Path>) -> Result<Receipt, UpdateError> {
        let Some(status) = checkpoint_status()? else {
            return self.receipt(Outcome::RestartPermitted);
        };
        let explain = |installer: &Path, detail: &str| {
            stuck::explain(detail, status.phase, installer, Locks::Unknown)
        };
        if self.source.as_ref() != Some(&status.proof) {
            const DETAIL: &str = "a different source owns the checkpoint";
            // Nothing ran, and the checkpoint was there, before this
            // installation began. Any other can belong to a newer update.
            let was_stuck = self.source.is_none() && self.checkpoint_before.is_some();
            return Err(invalid(match installer.filter(|_| was_stuck) {
                Some(installer) => explain(installer, DETAIL),
                None => format!(
                    "Another update of Cagents saved your chats and hasn't reopened them yet, so this one can't go on. Your chats are kept. ({DETAIL})"
                ),
            }));
        }
        match status.phase {
            crate::upgrade::handoff::Phase::Prepared => {
                self.receipt(Outcome::NeedsTargetRecovery {
                    checkpoint_digest: status.digest,
                    source: status.proof,
                })
            }
            crate::upgrade::handoff::Phase::Ready => self.receipt(Outcome::RestartPermitted),
            crate::upgrade::handoff::Phase::Restoring => {
                const DETAIL: &str = "partial checkpoint restoration is unverified";
                Err(invalid(match installer {
                    Some(installer) => explain(installer, DETAIL),
                    None => format!(
                        "This update stopped while it was reopening your chats, so it can't go on. Your chats are kept. ({DETAIL})"
                    ),
                }))
            }
        }
    }
}

impl Receipt {
    /// The busy refusal a census recorded through [`Census::unobserved`]: the
    /// only receipt naming a serving daemon without its readiness. That shape,
    /// rather than a new field, marks it, because the coordinator that reads a
    /// verifier's receipt may be an older build that refuses unknown fields.
    pub(crate) fn still_busy(&self) -> Option<UpdateError> {
        match &self.outcome {
            Outcome::Unverified {
                serving: Some(serving),
                readiness: None,
                detail,
                ..
            } => Some(UpdateError::SourceBusy {
                serving: Box::new(serving.clone()),
                message: detail.clone(),
            }),
            _ => None,
        }
    }
    pub fn usable(&self) -> bool {
        matches!(self.outcome, Outcome::Usable { .. })
    }
    pub(super) fn verifies_replacement(
        &self,
        original: &HostSessionProof,
        observed: &HostSessionProof,
    ) -> bool {
        observed != original
            && observed.is_complete()
            && matches!(&self.outcome, Outcome::Usable { serving, .. } if serving == observed)
    }
    pub(crate) fn has_listener(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Usable { .. }
                | Outcome::Unverified {
                    serving: Some(_),
                    ..
                }
        )
    }
    pub(crate) fn matches(&self, census: &Census) -> Result<(), UpdateError> {
        if self.version != VERSION
            || self.transaction != census.transaction
            || self.census_digest != census.digest()?
            || self.checkpoint_before != census.checkpoint_before
        {
            return Err(invalid(
                "Recovery receipt belongs to a different update census",
            ));
        }
        Ok(())
    }
    pub(crate) fn target_required(&self) -> Option<TargetRecoveryRequired> {
        if let Outcome::NeedsTargetRecovery {
            checkpoint_digest,
            source,
        } = &self.outcome
        {
            Some(TargetRecoveryRequired {
                transaction: self.transaction.clone(),
                census_digest: self.census_digest.clone(),
                checkpoint_digest: checkpoint_digest.clone(),
                source: source.clone(),
                checkpoint_before: self.checkpoint_before.clone(),
                recovery_command: None,
            })
        } else {
            None
        }
    }
    pub(crate) fn save(&self, path: &Path) -> Result<(), UpdateError> {
        // Atomic replace: both the prior receipt and temporary are private.
        let parent = path
            .parent()
            .ok_or_else(|| invalid("Recovery receipt needs a private directory"))?;
        let temporary = parent.join(format!(".recovery-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut f = private_create(&temporary)?;
            serde_json::to_writer(&mut f, self)?;
            f.sync_all()?;
            fs::rename(&temporary, path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
    pub(crate) fn failure(&self) -> UpdateError {
        if let Some(required) = self.target_required() {
            return UpdateError::TargetRecoveryRequired(Box::new(required));
        }
        let description = match &self.outcome {
            Outcome::Unverified {
                surviving_terminals,
                expected_terminals,
                missing,
                unexpected,
                changed,
                detail,
                ..
            } => format!(
                "{surviving_terminals} of {expected_terminals} original terminals were verified; missing {}, unexpected {}, changed {}. {detail}",
                missing.len(),
                unexpected.len(),
                changed.len()
            ),
            Outcome::NoSource => {
                "No background service was serving; saved panes are retained".into()
            }
            _ => "Background service readiness and terminal restoration have not been verified"
                .into(),
        };
        invalid(format!(
            "Update recovery is unverified: {description}. Keep the checkpoint and saved panes. Run `cagents --no-start daemon status` and `cagents --no-start terminal list` before retrying the staged update; do not delete recovery state."
        ))
    }
}

type Observation = (
    HostSessionProof,
    Vec<TerminalDescriptor>,
    Vec<crate::chat::Session>,
    StartupState,
);

trait InventorySource {
    fn proof(&self) -> &HostSessionProof;
    fn inventory_generation(&mut self) -> Result<u64, UpdateError>;
    fn executable(&self) -> Result<PathBuf, UpdateError>;
    fn startup_state(&mut self) -> Result<StartupState, UpdateError>;
    fn list_terminals(&mut self) -> Result<Vec<TerminalDescriptor>, UpdateError>;
    fn list_chats(&mut self) -> Result<Vec<crate::chat::Session>, UpdateError>;
}

impl InventorySource for source::Client {
    fn proof(&self) -> &HostSessionProof {
        source::Client::proof(self)
    }
    fn executable(&self) -> Result<PathBuf, UpdateError> {
        self.serving_executable()
    }
    fn inventory_generation(&mut self) -> Result<u64, UpdateError> {
        source::Client::inventory_generation(self)
    }
    fn startup_state(&mut self) -> Result<StartupState, UpdateError> {
        source::Client::startup_state(self)
    }
    fn list_terminals(&mut self) -> Result<Vec<TerminalDescriptor>, UpdateError> {
        source::Client::list(self)
    }
    fn list_chats(&mut self) -> Result<Vec<crate::chat::Session>, UpdateError> {
        source::Client::list_chats(self)
    }
}

fn observe(busy: BusyPatience) -> Result<Observation, UpdateError> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let mut client = source::Client::connect(&socket)
        .map_err(|error| invalid(error.to_string()))?
        .with_busy_patience(busy);
    read_inventory_with(&mut client, |_, _, _, _, _| Ok(())).map(|(inventory, ())| inventory)
}

fn inventory_client(socket: &Path, busy: BusyPatience) -> Result<source::Client, UpdateError> {
    Ok(source::Client::connect_inventory(socket)
        .map_err(|error| invalid(error.to_string()))?
        .with_busy_patience(busy))
}

fn observe_with<E>(
    busy: BusyPatience,
    read_evidence: impl FnOnce(
        &mut source::Client,
        &HostSessionProof,
        &mut [TerminalDescriptor],
        &[crate::chat::Session],
        &Path,
    ) -> Result<E, UpdateError>,
) -> Result<(Observation, E), UpdateError> {
    read_inventory_with(&mut local_client(busy)?, read_evidence)
}

fn local_client(busy: BusyPatience) -> Result<source::Client, UpdateError> {
    if crate::device::is_remote() {
        return Err(invalid(
            "Update recovery requires the local background service",
        ));
    }
    inventory_client(&crate::terminal_ipc::daemon_socket_path()?, busy)
}

/// How far the serving daemon's startup got. One that can't be asked may still
/// be restoring.
///
/// It takes no inventory fence, which a daemon in recovery-only mode refuses
/// as it refuses to stop.
pub(super) fn serving_state() -> Option<StartupState> {
    #[cfg(all(test, target_os = "linux"))]
    if let Some((state, _)) = fake::service() {
        return Some(state);
    }
    local_client(BusyPatience::for_one_run())
        .and_then(|mut client| client.startup_state())
        .ok()
}

/// What a daemon in recovery-only mode says that it hosts.
#[derive(Clone, Debug)]
pub(crate) struct RecoveryOnly {
    /// The chats whose agent is Codex.
    pub(crate) codex: Vec<crate::model::TerminalId>,
    pub(crate) open_terminals: usize,
}

/// Asks the daemon that `proof` names, which has to be the process `pid`. An
/// error unless it is in recovery-only mode.
pub(crate) fn recovery_only(
    proof: &HostSessionProof,
    pid: u32,
) -> Result<RecoveryOnly, UpdateError> {
    let hosts = |state: StartupState, hosts: RecoveryOnly| match state {
        StartupState::Retained { .. } => Ok(hosts),
        StartupState::Ready | StartupState::Restoring { .. } => Err(invalid(
            "The background service isn't in recovery-only mode any more",
        )),
    };
    #[cfg(all(test, target_os = "linux"))]
    if let Some((state, answer)) = fake::service() {
        return hosts(state, answer);
    }
    let mut client = local_client(BusyPatience::for_one_run())?;
    if client.proof() != proof || client.peer_pid() != pid {
        return Err(invalid("Another background service answered"));
    }
    let codex = client
        .list_chats()?
        .into_iter()
        .filter(|chat| chat.launch.provider == crate::agent::Provider::Codex)
        .map(|chat| chat.id)
        .collect();
    let open_terminals = client
        .list()?
        .iter()
        .filter(|terminal| {
            matches!(
                terminal.session.continuity,
                TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. }
            )
        })
        .count();
    let state = client.startup_state()?;
    hosts(
        state,
        RecoveryOnly {
            codex,
            open_terminals,
        },
    )
}

/// The answers of a daemon in tests whose daemon is a process that only holds
/// the lease.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod fake {
    use super::{RecoveryOnly, StartupState};
    use std::cell::RefCell;

    thread_local! {
        static SERVICE: RefCell<Option<(StartupState, RecoveryOnly)>> = const { RefCell::new(None) };
    }

    pub(super) fn service() -> Option<(StartupState, RecoveryOnly)> {
        SERVICE.with_borrow(Clone::clone)
    }

    pub(crate) fn answer(state: StartupState, hosts: RecoveryOnly) {
        SERVICE.set(Some((state, hosts)));
    }
}

#[cfg(test)]
fn read_inventory(client: &mut impl InventorySource) -> Result<Observation, UpdateError> {
    read_inventory_with(client, |_, _, _, _, _| Ok(())).map(|(inventory, ())| inventory)
}

fn read_inventory_with<E, S: InventorySource>(
    client: &mut S,
    read_evidence: impl FnOnce(
        &mut S,
        &HostSessionProof,
        &mut [TerminalDescriptor],
        &[crate::chat::Session],
        &Path,
    ) -> Result<E, UpdateError>,
) -> Result<(Observation, E), UpdateError> {
    let proof = client.proof().clone();
    let generation = client.inventory_generation()?;
    let readiness = client.startup_state()?;
    let mut terminals = client.list_terminals()?;
    let chats = client.list_chats()?;
    let executable = client.executable()?;
    // Durable ancestry is read inside the same generation fence as its exact
    // listed replacement. Loading it never resolves, adopts or starts a chat.
    let evidence = read_evidence(client, &proof, &mut terminals, &chats, &executable)?;
    let after_readiness = client.startup_state()?;
    let after_generation = client.inventory_generation()?;
    // The source increments this generation for terminal/chat topology and
    // completion. Bracketing both lists rejects a hybrid roster even if counts
    // or readiness return to their original values between the separate RPCs.
    if after_generation != generation
        || after_readiness != readiness
        || client.proof() != &proof
        || client.executable()? != executable
    {
        return Err(invalid(
            "Background service ownership, readiness or inventory changed during census verification",
        ));
    }
    Ok(((proof, terminals, chats, readiness), evidence))
}

/// Report only the continuity directly present in the authenticated roster.
/// Failed durable evidence cannot promote this diagnostic into a usable proof.
fn unverified_evidence(census: &Census, observation: Observation, error: UpdateError) -> Outcome {
    let (proof, terminals, chats, readiness) = observation;
    let direct = compare_with_recovery(
        census,
        &proof,
        &terminals,
        &chats,
        &Default::default(),
        None,
        None,
    );
    let (surviving_terminals, missing, unexpected, changed) = match direct {
        Outcome::Unverified {
            surviving_terminals,
            missing,
            unexpected,
            changed,
            ..
        } => (surviving_terminals, missing, unexpected, changed),
        Outcome::Usable { terminals, .. } => (terminals, vec![], vec![], vec![]),
        _ => (
            0,
            census
                .terminals
                .iter()
                .map(|terminal| terminal.id)
                .collect(),
            vec![],
            vec![],
        ),
    };
    let service = match &readiness {
        StartupState::Ready => "Ready and answering".into(),
        StartupState::Restoring { awaiting } => {
            format!("answering while restoring {awaiting} owners")
        }
        StartupState::Retained { .. } => "answering in recovery-only mode".into(),
    };
    let detail = format!(
        "The background service is {service}; {surviving_terminals} of {} original terminals have verified continuity. Recovery lineage could not be verified: {error}. Inspect `cagents --no-start daemon status` and `cagents --no-start terminal list`; keep the checkpoint and saved panes.",
        census.terminals.len()
    );
    Outcome::Unverified {
        serving: Some(proof),
        readiness: Some(readiness),
        surviving_terminals,
        expected_terminals: census.terminals.len(),
        missing,
        unexpected,
        changed,
        detail,
    }
}

#[cfg(test)]
fn compare(
    census: &Census,
    proof: &HostSessionProof,
    terminals: &[TerminalDescriptor],
    chats: &[crate::chat::Session],
) -> Outcome {
    compare_with_lineage(census, proof, terminals, chats, &Default::default())
}

#[cfg(test)]
fn compare_with_lineage(
    census: &Census,
    proof: &HostSessionProof,
    terminals: &[TerminalDescriptor],
    chats: &[crate::chat::Session],
    lineage: &crate::upgrade::handoff::RecoveredChats,
) -> Outcome {
    compare_with_recovery(census, proof, terminals, chats, lineage, None, None)
}

pub(crate) fn compare_with_recovery(
    census: &Census,
    proof: &HostSessionProof,
    terminals: &[TerminalDescriptor],
    chats: &[crate::chat::Session],
    lineage: &crate::upgrade::handoff::RecoveredChats,
    prepared: Option<&crate::upgrade::recovery::verified::VerifiedView>,
    paused_ready: Option<&crate::upgrade::recovery::verified::ready::ReadyView>,
) -> Outcome {
    compare_with_retained_exits(
        census,
        proof,
        terminals,
        chats,
        lineage,
        prepared,
        paused_ready,
        exit_recorded,
    )
}

/// The daemon saw this terminal's program exit with a status. An exit without
/// one is a holder that was lost or a program a signal ended, either of which
/// the update itself could have caused.
fn exit_recorded(terminal: &TerminalSession) -> bool {
    let (TerminalContinuity::Exited { last_exit }
    | TerminalContinuity::RelaunchAvailable {
        last_exit: Some(last_exit),
        ..
    }) = &terminal.continuity
    else {
        return false;
    };
    last_exit.code.is_some()
}

fn compare_with_retained_exits(
    census: &Census,
    proof: &HostSessionProof,
    terminals: &[TerminalDescriptor],
    chats: &[crate::chat::Session],
    lineage: &crate::upgrade::handoff::RecoveredChats,
    prepared: Option<&crate::upgrade::recovery::verified::VerifiedView>,
    paused_ready: Option<&crate::upgrade::recovery::verified::ready::ReadyView>,
    completed: impl Fn(&TerminalSession) -> bool,
) -> Outcome {
    let mut paused_terminals = vec![];
    let mut paused_chats = vec![];
    let mut missing = vec![];
    let mut changed = vec![];
    let mut unexpected = vec![];
    let mut used = BTreeSet::new();
    let mut surviving = 0;
    for expected in &census.terminals {
        let matches: Vec<_> = terminals
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.session.id == expected.id
                    || t.upgrade_sources
                        .iter()
                        .any(|s| issued_terminal_matches(expected, s))
                    || t.upgrade_relaunches
                        .iter()
                        .any(|r| issued_terminal_matches(expected, &r.source))
            })
            .collect();
        if matches.is_empty() {
            if prepared.is_some_and(|view| view.paused_terminal(expected))
                || paused_ready.is_some_and(|view| view.paused_terminal(expected))
            {
                paused_terminals.push(expected.id);
            } else {
                missing.push(expected.id);
            }
            continue;
        }
        if matches.len() != 1 {
            changed.push(expected.id);
            continue;
        }
        let (index, current) = matches[0];
        let issued = current
            .upgrade_sources
            .iter()
            .any(|s| issued_terminal_matches(expected, s))
            || current
                .upgrade_relaunches
                .iter()
                .any(|r| issued_terminal_matches(expected, &r.source));
        let original_completed = completed(&current.session)
            && expected.id == current.session.id
            && expected.continuity.live_proof().is_some()
            && !matches!(&current.session.continuity, TerminalContinuity::RelaunchAvailable { recipe, .. }
                if recipe != &expected.launch);
        // An ended terminal carries no proof; its owner is the daemon listing it.
        let owner = if original_completed {
            Some(proof.clone())
        } else {
            current.session.continuity.live_proof()
        };
        let same_owner = expected.continuity.live_proof() == owner;
        if !used.insert(index)
            || (expected.continuity.live_proof().is_some() && !same_owner && !issued)
            || (current.session.launch != expected.launch
                && !current.upgrade_relaunches.iter().any(|r| {
                    issued_terminal_matches(expected, &r.source)
                        && r.recipe == current.session.launch
                }))
            || !(original_completed
                || continuity_matches(&expected.continuity, &current.session.continuity, proof))
        {
            changed.push(expected.id);
        } else {
            surviving += 1;
        }
    }
    for (i, t) in terminals.iter().enumerate() {
        if !used.contains(&i) {
            unexpected.push(t.session.id);
        }
    }
    let mut surviving_chats = 0;
    let mut retired_chats = 0;
    let mut missing_chats = vec![];
    let mut changed_chats = vec![];
    let mut new_chats = 0;
    for expected in &census.chats {
        let same: Vec<_> = chats.iter().filter(|c| c.id == expected.id).collect();
        if same.is_empty() {
            if prepared.is_some_and(|view| view.paused_chat(expected))
                || paused_ready.is_some_and(|view| view.paused_chat(expected))
            {
                paused_chats.push(expected.id);
            } else if lineage.proves_retired(expected, proof) {
                // The serving daemon received this exact chat and recorded
                // closing it on purpose before it did (idle, capacity,
                // automation, or legacy reviewer retirement).
                retired_chats += 1;
            } else {
                missing_chats.push(expected.id);
            }
        } else if same.len() != 1
            || !(same_owner_chat_matches(expected, same[0], proof)
                || lineage.proves(expected, same[0], proof)
                // Listed by a read taken just before its daemon closed it.
                || lineage.proves_retired_listed(expected, same[0], proof)
                || prepared.is_some_and(|view| view.proves_chat(expected, same[0])))
        {
            changed_chats.push(expected.id);
        } else {
            surviving_chats += 1;
        }
    }
    for current in chats {
        if !census.chats.iter().any(|c| c.id == current.id) {
            // Like a new terminal, a chat started after the replacement daemon
            // came up does not invalidate recovery. It is not `unexpected`,
            // which lists terminals only.
            new_chats += 1;
        }
    }
    if !proof.is_complete()
        || !missing.is_empty()
        || !changed.is_empty()
        || !missing_chats.is_empty()
        || !changed_chats.is_empty()
    {
        let mut chat_notes = Vec::new();
        if retired_chats > 0 {
            chat_notes.push(format!("deliberately closed {retired_chats}"));
        }
        if !missing_chats.is_empty() {
            chat_notes.push(format!("{} missing", missing_chats.len()));
        }
        if !changed_chats.is_empty() {
            chat_notes.push(format!("{} changed", changed_chats.len()));
        }
        if new_chats > 0 {
            chat_notes.push(format!("{new_chats} started after recovery"));
        }
        let chat_suffix = if chat_notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", chat_notes.join(", "))
        };
        Outcome::Unverified {
            serving: Some(proof.clone()),
            readiness: Some(StartupState::Ready),
            surviving_terminals: surviving,
            expected_terminals: census.terminals.len(),
            missing,
            unexpected,
            changed,
            detail: format!(
                "The ready daemon's identity or inventory differs from the pre-update census; {surviving_chats} of {} original chats have exact issued lineage to the serving owner{chat_suffix}",
                census.chats.len(),
            ),
        }
    } else {
        Outcome::Usable {
            serving: proof.clone(),
            terminals: terminals.len(),
            chats: chats.len(),
            paused_terminals,
            paused_chats,
        }
    }
}

#[cfg(any(test, all(target_os = "macos", feature = "host")))]
pub(crate) fn verify_ready_inventory(
    transaction: &str,
    source: &HostSessionProof,
    original: &crate::upgrade::recovery::Census,
    serving: &HostSessionProof,
    terminals: &[TerminalDescriptor],
    chats: &[crate::chat::Session],
    lineage: &crate::upgrade::handoff::RecoveredChats,
    completed: &BTreeSet<crate::model::TerminalId>,
) -> Result<(), String> {
    if source == serving || source.boot_id != serving.boot_id {
        return Err(
            "The replacement does not identify an exact new same-boot background service".into(),
        );
    }
    let census = Census {
        version: VERSION,
        transaction: transaction.to_owned(),
        source: Some(source.clone()),
        terminals: original.terminals.clone(),
        chats: original.chats.clone(),
        checkpoint_before: None,
    };
    census.validate().map_err(|error| error.to_string())?;
    let retained_exit = |terminal: &TerminalSession| {
        completed.contains(&terminal.id)
            && matches!(
                terminal.continuity,
                TerminalContinuity::RelaunchAvailable { .. }
            )
    };
    match compare_with_retained_exits(
        &census,
        serving,
        terminals,
        chats,
        lineage,
        None,
        None,
        retained_exit,
    ) {
        // This admits a replacement for exactly the original inventory, so
        // unlike a later check it also refuses one terminal more.
        Outcome::Usable { terminals, .. } if terminals == census.terminals.len() => Ok(()),
        Outcome::Unverified { detail, .. } => Err(detail),
        _ => Err("The Ready replacement did not verify its original inventory".into()),
    }
}
fn same_owner_chat_matches(
    expected: &crate::chat::Session,
    current: &crate::chat::Session,
    serving: &HostSessionProof,
) -> bool {
    // With the original serving owner, the exact issued descriptor is enough.
    // Changed owners additionally require the read-only durable lineage above.
    expected.proof.as_ref() == Some(serving)
        && current.proof.as_ref() == Some(serving)
        && current == expected
}

fn issued_terminal_matches(expected: &TerminalSession, issued: &TerminalSession) -> bool {
    let mut normalized = issued.clone();
    if expected.continuity.live_proof().is_some()
        && expected.continuity.live_proof() == issued.continuity.live_proof()
    {
        normalized.continuity = expected.continuity.clone();
    }
    expected == &normalized
}
fn continuity_matches(
    before: &TerminalContinuity,
    after: &TerminalContinuity,
    proof: &HostSessionProof,
) -> bool {
    if before.live_proof().is_some() {
        after.can_resume_live(proof)
    } else {
        before == after
    }
}

pub fn validate_file(path: &Path) -> Result<(), UpdateError> {
    Census::load(path).map(|_| ())
}
pub fn capture_file_with_candidate(
    output: &Path,
    candidate_cli: Option<&Path>,
) -> Result<(), UpdateError> {
    Census::capture_with_candidate(
        uuid::Uuid::new_v4().to_string(),
        candidate_cli,
        BusyPatience::for_one_run(),
    )?
    .save(output)
}

fn inspect_capture_source(
    candidate_cli: Option<&Path>,
    busy: BusyPatience,
) -> Result<Option<HostSessionProof>, UpdateError> {
    match candidate_cli {
        Some(candidate) => inspect_pending_source_inner(candidate, None, false, busy),
        None => {
            inspect_pending_source_inner(&crate::process::current_executable()?, None, true, busy)
        }
    }
}

pub(super) fn inspect_pending_current() -> Result<(), UpdateError> {
    inspect_pending_caller(&crate::process::current_executable()?)
}

pub(super) fn inspect_pending_caller(caller: &Path) -> Result<(), UpdateError> {
    inspect_pending_source_inner(caller, None, true, BusyPatience::for_one_run()).map(|_| ())
}

pub(super) struct PendingCommandScope<'a> {
    pub pending: crate::upgrade::recovery::PendingRecovery,
    pub original: Option<&'a Path>,
}

/// A completed immutable capture must never be rebound by a later census.
pub(super) fn pending_command_scope(
    original: &Path,
) -> Result<Option<PendingCommandScope<'_>>, UpdateError> {
    let Some(mut pending) =
        crate::upgrade::recovery::PendingRecovery::inspect().map_err(invalid)?
    else {
        return Ok(None);
    };
    let original = if pending.original_census_complete {
        None
    } else {
        let source = pending.source.clone();
        let hash = pending.checkpoint_hash.clone();
        pending = crate::upgrade::recovery::PendingRecovery::retain_installer_census(original)
            .map_err(invalid)?
            .ok_or_else(|| invalid("The Prepared checkpoint disappeared during inspection"))?;
        if pending.source != source || pending.checkpoint_hash != hash {
            return Err(invalid(
                "The Prepared checkpoint changed while binding its census; inspect retained recovery again before continuing",
            ));
        }
        Some(original)
    };
    Ok(Some(PendingCommandScope { pending, original }))
}

pub(super) fn inspect_pending(
    candidate_cli: &Path,
    census: Option<&Path>,
) -> Result<(), UpdateError> {
    inspect_pending_source_inner(candidate_cli, census, false, BusyPatience::for_one_run())
        .map(|_| ())
}

fn inspect_pending_source_inner(
    candidate_hint: &Path,
    census: Option<&Path>,
    require_retained_job: bool,
    busy: BusyPatience,
) -> Result<Option<HostSessionProof>, UpdateError> {
    if crate::device::is_remote() {
        return Err(invalid("Update recovery requires the local service"));
    }
    let inspected = crate::upgrade::recovery::PendingRecovery::inspect().map_err(|error| {
        invalid(stuck::explain(
            error,
            crate::upgrade::handoff::Phase::Restoring,
            candidate_hint,
            Locks::Unknown,
        ))
    })?;
    let Some(mut pending) = inspected else {
        return Ok(None);
    };
    match serving_prepared(&pending, busy) {
        PreparedService::HandledVerified { serving } => return Ok(Some(serving)),
        PreparedService::RetainedUnverified(detail) => {
            return Err(invalid(format!(
                "Current daemon readiness and the original inventory are unverified: {detail}. Keep all evidence and inspect the private update log before manual recovery. A partial claim without a settled record intentionally cannot be retried because custody may already have transferred; the claim never permits replay. Any serving background service was left running. Run `cagents --no-start daemon status` and `cagents --no-start terminal list` to inspect what survives"
            )));
        }
        PreparedService::Unresolved => {}
    }
    // An installed caller identifies the installation, not the replacement.
    // A retry from old UI/CLI must use the exact private retained job target.
    let retained =
        if require_retained_job || (!pending.original_census_complete && census.is_none()) {
            retained_job(candidate_hint, &pending)?
        } else {
            // Standalone installs explicitly name their retained target. Old job
            // history must not override it or gate an already bound capture.
            None
        };
    let candidate = match &retained {
        Some(job) => job.cli.as_path(),
        None if require_retained_job => return Err(missing_retained_job()),
        None => {
            // This is the standalone installer's explicit retained target.
            locate(candidate_hint)?;
            candidate_hint
        }
    };
    let bound_census = if !pending.original_census_complete {
        let path = census
            .or_else(|| retained.as_ref().map(|job| job.census.as_path()))
            .ok_or_else(missing_retained_job)?;
        let source = pending.source.clone();
        let checkpoint_hash = pending.checkpoint_hash.clone();
        pending = crate::upgrade::recovery::PendingRecovery::retain_installer_census(path)
            .map_err(invalid)?
            .ok_or_else(|| invalid("The Prepared checkpoint disappeared during inspection"))?;
        if pending.source != source || pending.checkpoint_hash != checkpoint_hash {
            return Err(invalid(
                "The Prepared checkpoint changed while binding its census; inspect retained recovery again before continuing",
            ));
        }
        Some(path)
    } else {
        // The immutable complete capture wins over a later, different census.
        // It already supplies manual scope, so do not pass an unrelated --census.
        None
    };
    Err(pending_required(&pending, candidate, bound_census)?)
}

enum PreparedService {
    Unresolved,
    HandledVerified { serving: HostSessionProof },
    RetainedUnverified(String),
}

/// Read settled history only through the actual kernel-authenticated serving
/// executable. The history classifier supplies no replay or adoption authority.
fn serving_prepared(
    pending: &crate::upgrade::recovery::PendingRecovery,
    busy: BusyPatience,
) -> PreparedService {
    let claim_before = match pending.has_recovery_claim() {
        Ok(present) => present,
        Err(error) => return PreparedService::RetainedUnverified(error),
    };
    let mut classified = false;
    let observed = observe_with(busy, |_, _, _, _, target| {
        let Some(store) = crate::upgrade::handoff::Store::existing().map_err(invalid)? else {
            return Ok(None);
        };
        let settled =
            match crate::upgrade::recovery::classify_retained_prepared(&store.path, target) {
                Ok(Some(settled)) => settled,
                Ok(None) | Err(_) => return Ok(None),
            };
        classified = true;
        require_prepared_scope(pending, &settled, target)?;
        Census::from_pending(uuid::Uuid::new_v4().to_string(), pending)?
            .verify(busy)
            .map(Some)
    });
    // A claim can appear while a daemon is settling. Recheck before offering
    // a manual entry point which deliberately refuses any existing claim.
    let claim_present = match pending.has_recovery_claim() {
        Ok(present) => claim_before || present,
        Err(error) => return PreparedService::RetainedUnverified(error),
    };
    match observed {
        Ok(((proof, _, _, readiness), receipt)) => {
            prepared_service_outcome(&pending.source, proof, readiness, receipt, claim_present)
        }
        Err(error) if classified || claim_present => {
            PreparedService::RetainedUnverified(error.to_string())
        }
        Err(_) => PreparedService::Unresolved,
    }
}

fn prepared_service_outcome(
    source: &HostSessionProof,
    observed: HostSessionProof,
    readiness: StartupState,
    classified_receipt: Option<Receipt>,
    claim_present: bool,
) -> PreparedService {
    let Some(receipt) = classified_receipt else {
        // Same-owner inventory equality cannot establish that a Prepared
        // checkpoint was ever handled by a replacement.
        return if claim_present {
            PreparedService::RetainedUnverified(
                "Retained recovery claim evidence exists, but an exact settled Ready service was not verified"
                    .into(),
            )
        } else {
            PreparedService::Unresolved
        };
    };
    if readiness == StartupState::Ready && receipt.verifies_replacement(source, &observed) {
        PreparedService::HandledVerified { serving: observed }
    } else {
        PreparedService::RetainedUnverified(if receipt.usable() {
            "The serving identity or readiness changed during verification".into()
        } else {
            receipt.failure().to_string()
        })
    }
}

pub(super) fn require_prepared_scope(
    pending: &crate::upgrade::recovery::PendingRecovery,
    settled: &crate::upgrade::recovery::AlreadyRecovered,
    target: &Path,
) -> Result<(), UpdateError> {
    if settled.source != pending.source
        || !settled
            .census
            .same_bytes(&pending.census)
            .map_err(|error| invalid(error.to_string()))?
        || settled.witness.checkpoint_hash != pending.checkpoint_hash
        || settled.witness.target != target
    {
        return Err(invalid(
            "The settled record differs from the retained checkpoint, inventory or target",
        ));
    }
    Ok(())
}

fn require_captured_owner(
    handled: Option<&HostSessionProof>,
    observed: Option<&HostSessionProof>,
) -> Result<(), UpdateError> {
    if handled.is_some() && handled != observed {
        return Err(invalid(
            "The recovered background service changed or exited during census capture; its retained source inventory was kept, and no empty census was created",
        ));
    }
    Ok(())
}

/// Complete immutable Prepared evidence only after the sole original-census
/// verifier proves a fresh Ready socket and its complete live/paused inventory.
/// This never starts, stops, attaches or replays any owner. A daemon busy
/// finishing another operation is asked again within `busy`.
pub fn retire_current_service(busy: BusyPatience) -> Result<RetirementStatus, UpdateError> {
    retire_service(RetirementTrigger::CurrentJob, busy)
}

/// Run by the daemon itself, through its own socket, once it serves. A busy
/// refusal means one of its own clients holds an operation; waiting for it
/// would only hold those clients back, and this optional completion is
/// attempted again by the next update, so it is asked once.
#[cfg(feature = "host")]
pub fn refresh_completed_service() -> Result<RetirementStatus, UpdateError> {
    retire_service(RetirementTrigger::ColdStart, BusyPatience::ONCE)
}

/// Mechanical evidence status, not another daemon usability outcome.
#[derive(Debug, PartialEq, Eq)]
pub enum RetirementStatus {
    /// Another helper owns the evidence transaction; no completion is claimed.
    Busy,
    NotRequired,
    AlreadyCompleted,
    Completed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetirementTrigger {
    CurrentJob,
    #[cfg(feature = "host")]
    ColdStart,
}

// Built once per retirement attempt and destructured at once, so boxing would only add allocations.
#[allow(clippy::large_enum_variant)]
enum RetirementWork {
    NotRequired,
    AlreadyCompleted,
    Pending {
        recovered: crate::upgrade::recovery::AlreadyRecovered,
        original: Census,
        target: PathBuf,
        receipt: Receipt,
    },
}

fn retire_service(
    trigger: RetirementTrigger,
    busy: BusyPatience,
) -> Result<RetirementStatus, UpdateError> {
    let result = (|| {
        let Some(store) = crate::upgrade::handoff::Store::existing().map_err(invalid)? else {
            return Ok(RetirementStatus::NotRequired);
        };
        // Serialize discovery, the root proof and the mechanical move as one
        // retirement attempt. A concurrent verifier cannot observe another
        // caller's canonical-byte custody window and report a false failure.
        let retirement_guard = match crate::upgrade::recovery::RetirementGuard::acquire(&store.path)
            .map_err(invalid)?
        {
            crate::upgrade::recovery::RetirementAcquisition::Acquired(guard) => guard,
            crate::upgrade::recovery::RetirementAcquisition::Busy => {
                return Ok(RetirementStatus::Busy);
            }
        };
        #[cfg(feature = "host")]
        if trigger == RetirementTrigger::ColdStart {
            // This is local mechanical evidence only. No socket self-query,
            // old census reconstruction, pause inspection or live-owner claim
            // is needed once the exact archive transaction has completed.
            let target = crate::process::current_executable()?;
            if let Some(status) =
                completed_cold_retirement(&store.path, &target, &retirement_guard)?
            {
                return Ok(status);
            }
        }
        let socket = crate::terminal_ipc::daemon_socket_path()?;
        let mut client = inventory_client(&socket, busy)?;
        let generation = client.inventory_generation()?;
        let ((proof, terminals, chats, readiness), retirement) = read_inventory_with(
            &mut client,
            |client, proof, terminals, chats, target| {
                let canonical_prepared = store
                    .checkpoint_status()
                    .map_err(invalid)?
                    .is_some_and(|status| status.phase == crate::upgrade::handoff::Phase::Prepared);
                let recovered = match crate::upgrade::recovery::pending_retirement(
                    &store.path,
                    target,
                ) {
                    Ok(recovered) => recovered,
                    Err(error)
                        if trigger == RetirementTrigger::CurrentJob && !canonical_prepared =>
                    {
                        tracing::warn!(%error, "unrelated historical recovery evidence was left untouched");
                        return Ok(RetirementWork::NotRequired);
                    }
                    Err(error) => return Err(invalid(error)),
                };
                let Some(recovered) = recovered else {
                    return Ok(RetirementWork::NotRequired);
                };
                if trigger == RetirementTrigger::CurrentJob && !canonical_prepared {
                    // This job has its own fresh RootCensus. Finished history
                    // must not gate it on owners the person later closed.
                    return match crate::upgrade::recovery::verified::completed_archive(
                        &store.path,
                        target,
                        &recovered,
                    ) {
                        Ok(true) => Ok(RetirementWork::AlreadyCompleted),
                        Ok(false) => {
                            tracing::warn!(
                                "historical recovery archival is unverified; its evidence was left untouched"
                            );
                            Ok(RetirementWork::NotRequired)
                        }
                        Err(error) => {
                            tracing::warn!(%error, "historical recovery archival is unverified; its evidence was left untouched");
                            Ok(RetirementWork::NotRequired)
                        }
                    };
                }
                if recovered.source == *proof {
                    return Err(invalid(
                        "The original source cannot prove its own replacement was completed",
                    ));
                }
                let original =
                    Census::from_recovered(uuid::Uuid::new_v4().to_string(), &recovered)?;
                client.read_terminal_lineage(terminals, original.terminal_sources())?;
                let receipt = original.verify(busy)?;
                let (paused_terminals, paused_chats) =
                    retirement_partition(&receipt, proof, &StartupState::Ready, terminals, chats)?;
                recovered
                    .validate_current_inventory(
                        proof,
                        terminals,
                        chats,
                        &paused_terminals,
                        &paused_chats,
                    )
                    .map_err(invalid)?;
                Ok(RetirementWork::Pending {
                    recovered,
                    original,
                    target: target.to_owned(),
                    receipt,
                })
            },
        )?;
        let (recovered, original, target, receipt) = match retirement {
            RetirementWork::NotRequired => return Ok(RetirementStatus::NotRequired),
            RetirementWork::AlreadyCompleted => {
                if readiness != StartupState::Ready {
                    return Err(invalid(
                        "The serving background service was not Ready while inspecting completed recovery evidence",
                    ));
                }
                return Ok(RetirementStatus::AlreadyCompleted);
            }
            RetirementWork::Pending {
                recovered,
                original,
                target,
                receipt,
            } => (recovered, original, target, receipt),
        };
        let (paused_terminals, paused_chats) =
            retirement_partition(&receipt, &proof, &readiness, &terminals, &chats)?;
        if client.inventory_generation()? != generation
            || client.startup_state()? != StartupState::Ready
            || client.serving_executable()? != target
        {
            return Err(invalid(
                "The Ready service or inventory changed before recovery completion",
            ));
        }
        // Mechanical archival cannot establish user success. It follows the
        // exact root receipt above while the authenticated client stays pinned.
        recovered
            .archive_completed_with(
                &retirement_guard,
                &proof,
                &terminals,
                &chats,
                &paused_terminals,
                &paused_chats,
            )
            .map_err(invalid)?;
        // Independently open the archived evidence through the same root
        // verifier. A planned pointer alone is not durable completion.
        let refreshed = original.verify(busy)?;
        retirement_partition(&refreshed, &proof, &StartupState::Ready, &terminals, &chats)?;
        if client.inventory_generation()? != generation
            || client.startup_state()? != StartupState::Ready
            || client.serving_executable()? != target
        {
            return Err(invalid(
                "The Ready service or inventory changed while completing recovery",
            ));
        }
        Ok(RetirementStatus::Completed)
    })();
    if matches!(&result, Ok(RetirementStatus::Busy)) {
        if trigger == RetirementTrigger::CurrentJob {
            eprintln!(
                "Recovery evidence is busy with another verifier; no archival completion was recorded. Any serving background service was kept running. Readiness and terminal preservation still require this update's independent census verification."
            );
        } else {
            tracing::debug!(
                "recovery evidence is busy; optional cold-start completion was deferred without querying the background service"
            );
        }
    }
    result.map_err(|error: UpdateError| {
        let message = format!("Recovery completion could not be durably verified: {error}. Any serving background service was kept running and its checkpoint/outcome evidence was preserved. Run `cagents --no-start daemon status` and `cagents --no-start terminal list` before another update");
        match error {
            // Still a busy daemon, so a receipt can say that it is serving.
            UpdateError::SourceBusy { serving, .. } => UpdateError::SourceBusy { serving, message },
            _ => invalid(message),
        }
    })
}

#[cfg(feature = "host")]
fn completed_cold_retirement(
    checkpoint: &Path,
    target: &Path,
    guard: &crate::upgrade::recovery::RetirementGuard,
) -> Result<Option<RetirementStatus>, UpdateError> {
    match std::fs::symlink_metadata(checkpoint) {
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Structural proof uses immutable record/archive bytes, never the current
    // or original live census. Later explicit owner/pane closes are irrelevant
    // to whether this historical filesystem transaction completed.
    let archived = || crate::upgrade::recovery::archived_proof(checkpoint, target);
    let proof = archived();
    let proof = if proof.is_err()
        && guard
            .replay_checkpoint_claims(
                checkpoint,
                crate::upgrade::recovery::RetirementClaimScope::Target(target),
            )
            .map_err(invalid)?
    {
        archived()
    } else {
        proof
    };
    let status = match proof {
        Ok(Some(_)) => RetirementStatus::AlreadyCompleted,
        Ok(None) => RetirementStatus::NotRequired,
        Err(error) => {
            tracing::warn!(%error,"historical recovery has no verified actual archive; evidence was kept");
            RetirementStatus::NotRequired
        }
    };
    // A new canonical transaction always takes precedence over old history.
    // Do not turn its appearance into an AlreadyCompleted claim.
    match std::fs::symlink_metadata(checkpoint) {
        Ok(_) => Ok(Some(RetirementStatus::NotRequired)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(status)),
        Err(error) => Err(error.into()),
    }
}

fn retirement_partition(
    receipt: &Receipt,
    proof: &HostSessionProof,
    readiness: &StartupState,
    live_terminals: &[TerminalDescriptor],
    live_chats: &[crate::chat::Session],
) -> Result<(Vec<crate::model::TerminalId>, Vec<crate::model::TerminalId>), UpdateError> {
    match &receipt.outcome {
        Outcome::Usable {
            serving,
            terminals,
            chats,
            paused_terminals,
            paused_chats,
        } if serving == proof
            && proof.is_complete()
            && *readiness == StartupState::Ready
            && *terminals == live_terminals.len()
            && *chats == live_chats.len() =>
        {
            Ok((paused_terminals.clone(), paused_chats.clone()))
        }
        Outcome::Usable { .. } => Err(invalid(
            "The root recovery receipt does not match this Ready serving proof and current inventory; completion was not authorized",
        )),
        // Keep a busy census busy, so its caller still records a serving daemon.
        _ => Err(receipt.still_busy().unwrap_or_else(|| receipt.failure())),
    }
}

struct RetainedJob {
    cli: PathBuf,
    census: PathBuf,
}

fn missing_retained_job() -> UpdateError {
    invalid(
        "A Prepared checkpoint is retained, but its exact target job or original census is unavailable. Nothing was restarted or recaptured. Keep the checkpoint and private update log; run the retained target's inspect-pending-update-recovery with --candidate-cli pointing to its installed bin/cagents and --census pointing to the failed install's original update-census.json",
    )
}

/// Resolve the target from one private request-bound job, independently of the
/// old caller's executable name/version and never by directory timestamps.
fn retained_job(
    caller: &Path,
    pending: &crate::upgrade::recovery::PendingRecovery,
) -> Result<Option<RetainedJob>, UpdateError> {
    let Ok(caller) = locate(caller) else {
        return Ok(None);
    };
    let state = caller.prefix.join(".update");
    let directory = match fs::symlink_metadata(&state) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(missing_retained_job()),
    };
    if !directory.is_dir()
        || directory.uid() != unsafe { libc::geteuid() }
        || directory.mode() & 0o077 != 0
    {
        return Err(missing_retained_job());
    }
    let status_path = state.join("status.json");
    if !status_path.try_exists()? {
        return Ok(None);
    }
    let status_bytes =
        read_private(&status_path, JOB_STATE_LIMIT).map_err(|_| missing_retained_job())?;
    let job: UpdateJob =
        serde_json::from_slice(&status_bytes).map_err(|_| missing_retained_job())?;
    if uuid::Uuid::parse_str(&job.id).is_err()
        || !matches!(
            Path::new(&job.version)
                .components()
                .collect::<Vec<_>>()
                .as_slice(),
            [std::path::Component::Normal(_)]
        )
    {
        return Err(missing_retained_job());
    }
    let request_bytes = read_private(&state.join(format!("{}.request", job.id)), JOB_STATE_LIMIT)
        .map_err(|_| missing_retained_job())?;
    let request: UpdateRequest =
        serde_json::from_slice(&request_bytes).map_err(|_| missing_retained_job())?;
    let (root, target_matches) = match request {
        UpdateRequest::Installed { root } | UpdateRequest::InstalledFromTerminal { root, .. } => {
            (root, true)
        }
        // The installer puts a release in a folder named after its version.
        UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release) => (
            caller.prefix.join("versions").join(&job.version),
            release.version == job.version,
        ),
    };
    let target = locate(&root.join("bin/cagents")).map_err(|_| missing_retained_job())?;
    if target.prefix != caller.prefix || target.version != job.version {
        return Err(missing_retained_job());
    }
    let cli = target.version_root.join("bin/cagents");
    let path = census_path(&state, &job.id);
    let census_bytes = read_private(&path, JOB_STATE_LIMIT).map_err(|_| missing_retained_job())?;
    let original: Census =
        serde_json::from_slice(&census_bytes).map_err(|_| missing_retained_job())?;
    original.validate().map_err(|_| missing_retained_job())?;
    if !target_matches
        || original.transaction != job.id
        || original.source.as_ref() != Some(&pending.source)
        || original.checkpoint_before.as_ref() == Some(&pending.checkpoint_hash)
        || !pending.matches_retained_job(&job.id, &request_bytes, &census_bytes)
        || read_private(&status_path, JOB_STATE_LIMIT)? != status_bytes
        || read_private(&path, JOB_STATE_LIMIT)? != census_bytes
    {
        return Err(missing_retained_job());
    }
    Ok(Some(RetainedJob { cli, census: path }))
}

fn pending_required(
    pending: &crate::upgrade::recovery::PendingRecovery,
    candidate_cli: &Path,
    original_census: Option<&Path>,
) -> Result<UpdateError, UpdateError> {
    if !pending.original_census_complete {
        return Err(invalid(
            "The complete original census is unavailable; no recovery command was issued from a checkpoint-only inventory. Keep the checkpoint and the original installer census; no source inventory was recaptured",
        ));
    }
    let census = Census {
        version: VERSION,
        transaction: uuid::Uuid::new_v4().to_string(),
        source: Some(pending.source.clone()),
        terminals: pending.census.terminals.clone(),
        chats: pending.census.chats.clone(),
        checkpoint_before: Some(pending.checkpoint_hash.clone()),
    };
    census.validate()?;
    Ok(UpdateError::TargetRecoveryRequired(Box::new(
        TargetRecoveryRequired {
            transaction: census.transaction.clone(),
            census_digest: census.digest()?,
            checkpoint_digest: pending.checkpoint_hash.clone(),
            source: pending.source.clone(),
            checkpoint_before: census.checkpoint_before.clone(),
            recovery_command: Some(pending.command(candidate_cli, original_census)),
        },
    )))
}

/// Preserve the original installer census before reporting a target-only
/// recovery. The command names the complete retained target, never a temporary
/// coordinator or the old `current` executable.
pub fn verify_file_with_candidate(
    census: &Path,
    outcome: &Path,
    candidate_cli: Option<&Path>,
) -> Result<Receipt, UpdateError> {
    let original = Census::load(census)?;
    let caller = crate::process::current_executable()?;
    let permission = original.inspect_restart(Some(candidate_cli.unwrap_or(&caller)))?;
    if let Some(mut required) = permission.target_required() {
        permission.save(outcome)?;
        if let Some(candidate_cli) = candidate_cli {
            let Some(PendingCommandScope {
                pending,
                original: original_path,
            }) = pending_command_scope(census)?
            else {
                return Err(invalid(
                    "The Prepared checkpoint disappeared during inspection",
                ));
            };
            if pending.checkpoint_hash != required.checkpoint_digest
                || pending.source != required.source
            {
                return Err(invalid(
                    "The Prepared checkpoint changed during inspection; its evidence was kept. Inspect the selected target again before recovering",
                ));
            }
            locate(candidate_cli)?;
            required.recovery_command = Some(pending.command(candidate_cli, original_path));
        }
        return Err(UpdateError::TargetRecoveryRequired(Box::new(required)));
    }
    verify_file(census, outcome, true, false, false, false)
}

/// One verifier run, as `verify-update-census` performs it. Every inventory
/// fence shares one [`VERIFIER_BUSY_PATIENCE`] deadline, so a busy daemon
/// cannot keep the run from writing its receipt within [`VERIFIER_LIMIT`].
pub fn verify_file(
    census: &Path,
    outcome: &Path,
    inspect: bool,
    allow_absent: bool,
    require_original: bool,
    require_absent: bool,
) -> Result<Receipt, UpdateError> {
    verify_file_within(
        census,
        outcome,
        inspect,
        allow_absent,
        require_original,
        require_absent,
        BusyPatience::shared_for(VERIFIER_BUSY_PATIENCE),
    )
}

fn verify_file_within(
    census: &Path,
    outcome: &Path,
    inspect: bool,
    allow_absent: bool,
    require_original: bool,
    require_absent: bool,
    busy: BusyPatience,
) -> Result<Receipt, UpdateError> {
    if crate::device::is_remote() {
        return Err(invalid("Update recovery requires the local service"));
    }
    let census = Census::load(census)?;
    let mut receipt = if require_absent || (allow_absent && census.source.is_none()) {
        match census.verify_absence() {
            Ok(receipt) => receipt,
            Err(error) => census.unobserved(&error)?,
        }
    } else if inspect {
        match census.inspect_restart(None) {
            Ok(r) => r,
            Err(e) => census.unverified(e.to_string())?,
        }
    } else {
        census.verify_completion(busy)?
    };
    if require_original {
        // A busy receipt naming the original daemon says it is still serving.
        let unchanged = matches!(&receipt.outcome,
            Outcome::Usable { serving, .. } | Outcome::Unverified { serving: Some(serving), readiness: None, .. }
                if census.source.as_ref() == Some(serving));
        if !unchanged
            && !((allow_absent || require_absent) && matches!(receipt.outcome, Outcome::NoSource))
        {
            receipt = census.unverified(
                "The original service identity is no longer serving; retain the current recovery background service and candidate installation."
                    .into(),
            )?;
        }
    }
    receipt.save(outcome)?;
    if inspect && matches!(receipt.outcome, Outcome::RestartPermitted) {
        return Ok(receipt);
    }
    if (!require_absent && receipt.usable())
        || ((allow_absent || require_absent) && matches!(receipt.outcome, Outcome::NoSource))
    {
        Ok(receipt)
    } else {
        Err(receipt.failure())
    }
}

/// Final post-window verification may complete archival through the target
/// CLI, including when the coordinator predates its wire protocol. Its census
/// reads, retirement fences and refreshed census share one busy patience, as
/// in [`verify_file`].
pub fn verify_file_retiring(
    census: &Path,
    outcome: &Path,
    allow_absent: bool,
    require_original: bool,
    require_absent: bool,
) -> Result<Receipt, UpdateError> {
    let busy = BusyPatience::shared_for(VERIFIER_BUSY_PATIENCE);
    let verify = || {
        verify_file_within(
            census,
            outcome,
            false,
            allow_absent,
            require_original,
            require_absent,
            busy,
        )
    };
    let receipt = match verify() {
        Err(_)
            if Census::load(census).is_ok_and(|census| census.retirement_archive_available()) =>
        {
            verify()?
        }
        result => result?,
    };
    if !receipt.usable() {
        // A file-only installation has no recovery to retire.
        return Ok(receipt);
    }
    let original = Census::load(census)?;
    if let Err(error) = retire_current_service(busy) {
        original.unobserved(&error)?.save(outcome)?;
        return Err(error);
    }
    let refreshed = original.verify_completion(busy)?;
    refreshed.save(outcome)?;
    if refreshed.usable() {
        Ok(refreshed)
    } else {
        Err(refreshed.failure())
    }
}

impl Census {
    pub(super) fn verify_absence(&self) -> Result<Receipt, UpdateError> {
        let paths = crate::daemon::RuntimePaths::discover().map_err(|e| invalid(e.to_string()))?;
        // An active listener or lease defeats absence without running a
        // source handshake against a daemon the installer may have started.
        if !self.had_no_source()
            || crate::daemon::HostLease::is_held(&paths).map_err(|e| invalid(e.to_string()))?
            || !crate::descriptor::connect_settled(&paths.socket).is_err_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
            })
            || checkpoint_status()?.is_some()
        {
            return Err(invalid(
                "A background service or pending recovery exists; a fresh installation without a background service to update was not proven",
            ));
        }
        self.receipt(Outcome::NoSource)
    }

    fn had_no_source(&self) -> bool {
        self.source.is_none()
            && self.terminals.is_empty()
            && self.chats.is_empty()
            && self.checkpoint_before.is_none()
    }
}

#[derive(Default)]
pub(super) struct Context {
    pub shutdown_requested: bool,
    pub census: Option<Census>,
}
impl Context {
    pub(super) fn retained_source(&self, replaces_daemon: bool) -> Option<HostSessionProof> {
        self.census
            .as_ref()
            .filter(|_| !replaces_daemon)
            .and_then(|census| census.source.clone())
    }

    pub fn capture(&mut self, state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
        let census = Census::capture(job.id.clone(), BusyPatience::for_one_run())?;
        census.save_for(state, &job.id)?;
        self.census = Some(census);
        Ok(())
    }
}
fn census_name(job: &str) -> String {
    format!("{job}.census.json")
}
#[doc(hidden)]
pub fn census_path(state: &Path, job: &str) -> PathBuf {
    state.join(census_name(job))
}
#[doc(hidden)]
pub fn outcome_path(state: &Path, job: &str) -> PathBuf {
    state.join(format!("{job}.recovery.json"))
}

/// What `job`'s recovery receipt says, read against its saved census.
#[cfg(any(feature = "ui", feature = "host", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Reading {
    /// The target's verifier found the service usable, served by `0`.
    Usable(HostSessionProof),
    /// The placeholder saved just before a verifier run, at `since`. Until
    /// that run ends it says nothing about the service.
    Pending { since: std::time::SystemTime },
    /// Anything else: the verifier did not find the service usable.
    Unusable,
}

#[cfg(any(feature = "ui", feature = "host", test))]
pub(super) fn read_receipt(state: &Path, job: &str) -> Result<Reading, UpdateError> {
    let census = Census::load(&census_path(state, job))?;
    let path = outcome_path(state, job);
    let bytes = read_private(&path, JOB_STATE_LIMIT)?;
    // Each save renames a new file into place, so this is when it was written.
    let since = fs::symlink_metadata(&path)?.modified()?;
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    receipt.matches(&census)?;
    if receipt == census.unverified(PENDING_VERIFICATION.into())? {
        return Ok(Reading::Pending { since });
    }
    Ok(match receipt.outcome {
        Outcome::Usable { serving, .. } => Reading::Usable(serving),
        _ => Reading::Unusable,
    })
}

/// The daemon `job`'s recovery receipt found usable against its saved census.
#[cfg(test)]
pub(super) fn verified_serving(
    state: &Path,
    job: &str,
) -> Result<Option<HostSessionProof>, UpdateError> {
    Ok(match read_receipt(state, job)? {
        Reading::Usable(serving) => Some(serving),
        _ => None,
    })
}

pub(super) fn checkpoint_status()
-> Result<Option<crate::upgrade::handoff::CheckpointStatus>, UpdateError> {
    crate::upgrade::handoff::Store::existing()
        .map_err(invalid)?
        .map(|s| s.checkpoint_status().map_err(invalid))
        .transpose()
        .map(Option::flatten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("census-test"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("source"),
        }
    }
    fn terminal() -> TerminalDescriptor {
        let mut terminal = TerminalDescriptor::relaunchable(
            crate::model::TerminalId::new(),
            crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/private".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        let p = proof();
        terminal.session.continuity = TerminalContinuity::Live {
            host_session_id: p.host_session_id,
            boot_id: p.boot_id,
            host_incarnation: p.host_incarnation,
        };
        terminal
    }
    fn census(terminal: &TerminalDescriptor) -> Census {
        Census {
            version: VERSION,
            transaction: uuid::Uuid::new_v4().to_string(),
            source: Some(proof()),
            terminals: vec![terminal.session.clone()],
            chats: vec![],
            checkpoint_before: None,
        }
    }

    #[test]
    fn ready_selection_requires_a_new_same_boot_owner_with_original_live_lineage() {
        let original = terminal();
        let transaction = uuid::Uuid::new_v4().to_string();
        let source = proof();
        let mut serving = proof();
        serving.host_session_id = crate::model::HostSessionId::new("successor");
        serving.host_incarnation = crate::model::HostIncarnation::new("new daemon");
        let captured = crate::upgrade::recovery::Census {
            terminals: vec![original.session.clone()],
            ..Default::default()
        };
        let mut live = original.clone();
        live.session.continuity = TerminalContinuity::Live {
            host_session_id: serving.host_session_id.clone(),
            boot_id: serving.boot_id.clone(),
            host_incarnation: serving.host_incarnation.clone(),
        };
        let verify = |serving: &HostSessionProof, terminals: &[TerminalDescriptor]| {
            verify_ready_inventory(
                &transaction,
                &source,
                &captured,
                serving,
                terminals,
                &[],
                &Default::default(),
                &Default::default(),
            )
        };
        assert!(verify(&source, std::slice::from_ref(&original)).is_err());
        assert!(verify(&serving, &[]).is_err());
        assert!(verify(&serving, std::slice::from_ref(&live)).is_err());
        live.upgrade_sources.push(original.session);
        assert!(verify(&serving, std::slice::from_ref(&live)).is_ok());
        assert!(verify(&serving, &[live.clone(), terminal()]).is_err());
        let mut completed = live.clone();
        completed.session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: completed.session.launch.clone(),
            last_exit: None,
        };
        assert!(verify(&serving, std::slice::from_ref(&completed)).is_err());
        let retained = BTreeSet::from([completed.session.id]);
        let verify_retained = |terminal: &TerminalDescriptor| {
            verify_ready_inventory(
                &transaction,
                &source,
                &captured,
                &serving,
                std::slice::from_ref(terminal),
                &[],
                &Default::default(),
                &retained,
            )
        };
        assert!(verify_retained(&completed).is_ok());
        completed.upgrade_sources.clear();
        assert!(verify_retained(&completed).is_err());
        serving.boot_id = crate::model::BootId::new("another boot");
        assert!(verify(&serving, &[live]).is_err());
    }
    #[test]
    fn a_census_takes_as_many_chats_as_a_daemon_may_host() {
        let chat = |_| crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: terminal().session.launch,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: Some(proof()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        // 128 was once the default capacity, never the largest allowed.
        for chats in [150, 300, crate::upgrade::handoff::MAX_CHATS] {
            let mut census = census(&terminal());
            census.chats = (0..chats).map(chat).collect();
            census.validate().unwrap();
        }
        let mut census = census(&terminal());
        census.chats = (0..=crate::upgrade::handoff::MAX_CHATS).map(chat).collect();
        assert!(census.validate().is_err());
    }

    #[test]
    fn update_recovery_requires_exact_inventory_not_matching_counts() {
        let original = terminal();
        let expected = census(&original);
        assert!(matches!(
            compare(&expected, &proof(), std::slice::from_ref(&original), &[]),
            Outcome::Usable { .. }
        ));
        for actual in [
            vec![],
            vec![terminal()],
            vec![original.clone(), original.clone()],
        ] {
            assert!(matches!(
                compare(&expected, &proof(), &actual, &[]),
                Outcome::Unverified { .. }
            ));
        }
        let mut changed = original.clone();
        changed.session.launch.arguments.push("changed".into());
        assert!(matches!(
            compare(&expected, &proof(), &[changed], &[]),
            Outcome::Unverified { .. }
        ));
    }
    /// Answering a window's "Close this terminal?" can be what the update
    /// waits for.
    #[test]
    fn a_session_closed_while_a_window_kept_an_update_waiting_is_not_missed() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        let mut job = UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "new".into(),
            phase: UpdatePhase::ClosingWindows,
            message: String::new(),
            log_path: state.join("worker.log"),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let (kept, closed) = (terminal(), terminal());
        let open = std::cell::RefCell::new(vec![kept.clone(), closed]);
        let record = |state: &Path, job: &UpdateJob| {
            let mut now = census(&kept);
            now.transaction = job.id.clone();
            now.terminals = open.borrow().iter().map(|t| t.session.clone()).collect();
            now.save_for(state, &job.id)
        };
        record(state, &job).unwrap();
        let slots = prepare_windows(
            state,
            &mut job,
            |waits| {
                waits("Answer the open dialog first.")?;
                open.borrow_mut().pop();
                Ok(vec!["main".into()])
            },
            record,
        )
        .unwrap();
        assert_eq!(slots, ["main"]);
        let expected = Census::load(&census_path(state, &job.id)).unwrap();
        let outcome = compare(&expected, &proof(), &open.borrow(), &[]);
        assert!(matches!(outcome, Outcome::Usable { .. }), "{outcome:?}");
    }
    #[test]
    fn a_terminal_that_ended_or_opened_during_an_update_leaves_it_verified() {
        let original = terminal();
        let expected = census(&original);
        let last_exit = crate::model::TerminalExit {
            code: Some(1),
            signal: None,
            occurred_at_unix_ms: 1,
        };
        let ended = |last_exit| {
            let mut ended = original.clone();
            ended.session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: original.session.launch.clone(),
                last_exit,
            };
            ended
        };
        let recorded = ended(Some(last_exit.clone()));
        let exited = |last_exit| {
            let mut exited = original.clone();
            exited.session.continuity = TerminalContinuity::Exited { last_exit };
            exited
        };
        for actual in [
            vec![original.clone(), terminal()],
            vec![recorded.clone()],
            vec![recorded.clone(), terminal()],
            vec![exited(last_exit.clone())],
        ] {
            let outcome = compare(&expected, &proof(), &actual, &[]);
            assert!(matches!(outcome, Outcome::Usable { .. }), "{outcome:?}");
        }

        let mut replacement = proof();
        replacement.host_incarnation = crate::model::HostIncarnation::new("replacement");
        let mut carried = recorded.clone();
        carried.upgrade_sources.push(original.session.clone());
        assert!(matches!(
            compare(&expected, &replacement, &[carried], &[]),
            Outcome::Usable { .. }
        ));
        let lost_holder = crate::model::TerminalExit {
            code: None,
            ..last_exit
        };
        let signalled = crate::model::TerminalExit {
            signal: Some("Killed".into()),
            ..lost_holder.clone()
        };
        // None of these is known to have ended by itself, nor is a terminal
        // the new daemon was never given.
        for (serving, actual) in [
            (replacement, recorded),
            (proof(), ended(None)),
            (proof(), ended(Some(lost_holder.clone()))),
            (proof(), exited(lost_holder)),
            (proof(), ended(Some(signalled.clone()))),
            (proof(), exited(signalled)),
        ] {
            assert!(matches!(
                compare(&expected, &serving, &[actual], &[]),
                Outcome::Unverified { changed, .. } if changed == [original.session.id]
            ));
        }
        assert!(matches!(
            compare(&expected, &proof(), &[terminal()], &[]),
            Outcome::Unverified { missing, .. } if missing == [original.session.id]
        ));
    }
    #[test]
    fn update_recovery_accepts_only_issued_lineage_and_exact_relaunch_receipt() {
        let original = terminal();
        let expected = census(&original);
        let mut successor = original.clone();
        successor.session.id = crate::model::TerminalId::new();
        successor.session.launch.program = "/new/bin/cagents".into();
        successor.upgrade_relaunches = vec![crate::terminal_ipc::UpgradeRelaunch {
            source: original.session.clone(),
            recipe: successor.session.launch.clone(),
        }];
        assert!(matches!(
            compare(&expected, &proof(), &[successor.clone()], &[]),
            Outcome::Usable { .. }
        ));
        successor.upgrade_relaunches[0].source.id = crate::model::TerminalId::new();
        assert!(matches!(
            compare(&expected, &proof(), &[successor], &[]),
            Outcome::Unverified { .. }
        ));
    }
    #[test]
    fn update_recovery_same_id_and_launch_without_issued_source_is_not_continuity() {
        let original = terminal();
        let expected = census(&original);
        let mut new_proof = proof();
        new_proof.host_incarnation = crate::model::HostIncarnation::new("replacement");
        let mut recreated = original.clone();
        recreated.session.continuity = TerminalContinuity::Live {
            host_session_id: new_proof.host_session_id.clone(),
            boot_id: new_proof.boot_id.clone(),
            host_incarnation: new_proof.host_incarnation.clone(),
        };
        assert!(matches!(
            compare(&expected, &new_proof, &[recreated.clone()], &[]),
            Outcome::Unverified { .. }
        ));
        recreated.upgrade_sources.push(original.session.clone());
        assert!(matches!(
            compare(&expected, &new_proof, &[recreated], &[]),
            Outcome::Usable { .. }
        ));
    }
    fn chat() -> crate::chat::Session {
        let mut recipe = terminal().session.launch;
        recipe.program = "claude".into();
        recipe.arguments.clear();
        crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: Some(proof()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        }
    }

    #[test]
    fn update_recovery_chat_requires_exact_issued_session_and_serving_owner() {
        let original = chat();
        let mut expected = census(&terminal());
        expected.terminals.clear();
        expected.chats.push(original.clone());
        assert!(matches!(
            compare(&expected, &proof(), &[], std::slice::from_ref(&original)),
            Outcome::Usable { .. }
        ));
        let mut changed_owner = proof();
        changed_owner.host_incarnation = crate::model::HostIncarnation::new("replacement");
        let mut recreated = original.clone();
        recreated.proof = Some(changed_owner.clone());
        for (serving, current) in [
            (proof(), recreated.clone()),
            (changed_owner.clone(), recreated),
            (changed_owner, original.clone()),
        ] {
            assert!(matches!(
                compare(&expected, &serving, &[], &[current]),
                Outcome::Unverified { missing, changed, unexpected, detail, .. }
                    if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                        && detail.contains("1 changed")
            ));
        }
        let mut no_proof = original.clone();
        no_proof.proof = None;
        let mut changed_pair = original.clone();
        changed_pair.terminal = Some(Box::new(terminal().session));
        let mut changed_continuity = original.clone();
        changed_continuity.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        for current in [no_proof, changed_pair, changed_continuity] {
            assert!(matches!(
                compare(&expected, &proof(), &[], &[current]),
                Outcome::Unverified { missing, changed, unexpected, detail, .. }
                    if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                        && detail.contains("1 changed")
            ));
        }
        assert!(matches!(
            compare(&expected, &proof(), &[], &[original.clone(), original]),
            Outcome::Unverified { missing, changed, unexpected, .. }
                if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
        ));
    }

    #[test]
    fn update_recovery_chat_census_accepts_exact_durable_claude_and_codex_replacements() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::upgrade::handoff::Store::open(directory.path()).unwrap();
        let mut expected = census(&terminal());
        expected.terminals.clear();
        let claude = chat();
        let mut codex = chat();
        codex.launch.provider = crate::agent::Provider::Codex;
        codex.launch.recipe.program = "codex".into();
        codex.native_continuity = Default::default();
        expected.chats = vec![claude, codex];
        let mut serving = proof();
        serving.host_incarnation = "replacement".into();
        let current: Vec<_> = expected
            .chats
            .iter()
            .cloned()
            .map(|mut chat| {
                chat.proof = Some(serving.clone());
                chat
            })
            .collect();
        assert!(matches!(
            compare(&expected, &serving, &[], &current),
            Outcome::Unverified { .. }
        ));
        let entries: Vec<_> = expected
            .chats
            .iter()
            .zip(&current)
            .map(
                |(source, replacement)| crate::upgrade::handoff::RecoveredChat {
                    evidence: crate::upgrade::handoff::Chat {
                        source: source.clone(),
                        launch: source.launch.clone(),
                        previous_sources: vec![],
                    },
                    replacement: replacement.clone(),
                    aliases: vec![],
                },
            )
            .collect();
        store.record_recovered(&entries).unwrap();
        let lineage = store.recovered_chats().unwrap();
        assert!(matches!(
            compare_with_lineage(&expected, &serving, &[], &current, &lineage),
            Outcome::Usable { chats: 2, .. }
        ));
        for mutation in 0..4 {
            let mut different = current.clone();
            match mutation {
                0 => different[0].proof.as_mut().unwrap().host_incarnation = "foreign".into(),
                1 => different[1].launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                2 => different[0]
                    .launch
                    .recipe
                    .arguments
                    .push("--different".into()),
                _ => different.push(current[0].clone()),
            }
            assert!(
                matches!(
                    compare_with_lineage(&expected, &serving, &[], &different, &lineage),
                    Outcome::Unverified { .. }
                ),
                "mutation {mutation}"
            );
        }
    }

    /// The new daemon closes the legacy Permission reviewer's conversation
    /// once its built-in automation takes over. The update accounts for that
    /// chat only because the serving daemon recorded closing it, with its
    /// exact issued lineage, before it did; any other absence still fails.
    #[test]
    fn update_recovery_chat_census_accepts_only_a_chat_its_serving_daemon_recorded_closing() {
        use crate::upgrade::handoff::{Chat, CloseReason, RecoveredChat, Store};
        let ordinary = chat();
        let mut reviewer = chat();
        reviewer.launch.provider = crate::agent::Provider::Codex;
        reviewer.launch.recipe.program = "codex".into();
        reviewer.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        let mut expected = census(&terminal());
        expected.terminals.clear();
        expected.chats = vec![ordinary.clone(), reviewer.clone()];
        let mut serving = proof();
        serving.host_incarnation = "replacement".into();
        let issue = |store: &Store, serving: &HostSessionProof| {
            let entries: Vec<_> = expected
                .chats
                .iter()
                .map(|source| {
                    let mut replacement = source.clone();
                    replacement.proof = Some(serving.clone());
                    // As handed over: the provider identity is confirmed on
                    // the evidence's launch, not its source.
                    let mut handed = source.clone();
                    handed.launch.session_id = None;
                    RecoveredChat {
                        evidence: Chat {
                            source: handed,
                            launch: source.launch.clone(),
                            previous_sources: vec![],
                        },
                        replacement,
                        aliases: vec![],
                    }
                })
                .collect();
            store.record_recovered(&entries).unwrap();
            entries
        };
        let fresh = || {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            (directory, store)
        };

        let reviewer_retired = |store: &Store, serving: &HostSessionProof| {
            store
                .record_retired(reviewer.id, serving, CloseReason::LegacyPermissionReviewer)
                .unwrap()
        };

        // Recorded, then closed: the update completes with the rest listed.
        let (_directory, store) = fresh();
        let entries = issue(&store, &serving);
        let both: Vec<_> = entries
            .iter()
            .map(|entry| entry.replacement.clone())
            .collect();
        let listed = vec![entries[0].replacement.clone()];
        assert!(reviewer_retired(&store, &serving));
        store.retire_recovered(reviewer.id).unwrap();
        let lineage = store.recovered_chats().unwrap();
        assert!(matches!(
            compare_with_lineage(&expected, &serving, &[], &listed, &lineage),
            Outcome::Usable { chats: 1, .. }
        ));
        // Listed by a read just before the close, whose lineage was read just
        // after it, it is accounted for by the record of exactly that chat.
        assert!(matches!(
            compare_with_lineage(&expected, &serving, &[], &both, &lineage),
            Outcome::Usable { chats: 2, .. }
        ));
        let mut altered = both.clone();
        altered[1]
            .launch
            .recipe
            .arguments
            .push("--different".into());
        assert!(matches!(
            compare_with_lineage(&expected, &serving, &[], &altered, &lineage),
            Outcome::Unverified { missing, changed, unexpected, detail, .. }
                if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                    && detail.contains("1 changed")
        ));
        // The record accounts for the closed chat only: an ordinary chat
        // that went missing beside it still fails, without polluting terminal
        // missing counters.
        assert!(matches!(
            compare_with_lineage(&expected, &serving, &[], &[], &lineage),
            Outcome::Unverified { missing, changed, unexpected, detail, .. }
                if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                    && detail.contains("1 missing")
        ));
        // Nor does it stand in for a chat the census recorded differently,
        // or for another daemon that later serves.
        let mut other_session = expected.clone();
        other_session.chats[1].launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut later = serving.clone();
        later.host_incarnation = "later".into();
        for (census, serving) in [(&other_session, &serving), (&expected, &later)] {
            assert!(matches!(
                compare_with_lineage(census, serving, &[], &listed, &lineage),
                Outcome::Unverified { missing, changed, unexpected, detail, .. }
                    if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                        && detail.contains("missing")
            ));
        }

        // The same chat closed without the record is reported missing in detail,
        // as is one whose record was withdrawn when it could not be closed.
        for withdrawn in [false, true] {
            let (_directory, store) = fresh();
            let entries = issue(&store, &serving);
            let listed = vec![entries[0].replacement.clone()];
            if withdrawn {
                assert!(reviewer_retired(&store, &serving));
                store.forget_retired(reviewer.id).unwrap();
            }
            store.retire_recovered(reviewer.id).unwrap();
            let lineage = store.recovered_chats().unwrap();
            assert!(matches!(
                compare_with_lineage(&expected, &serving, &[], &listed, &lineage),
                Outcome::Unverified { missing, changed, unexpected, detail, .. }
                    if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                        && detail.contains("1 missing")
            ));
            // A record can't be made once its lineage is gone.
            assert!(!reviewer_retired(&store, &serving));
        }

        // Only the serving daemon's own handovers are recorded, and its
        // records survive whatever else it closes.
        let (_directory, store) = fresh();
        let mut earlier = serving.clone();
        earlier.host_incarnation = "earlier".into();
        issue(&store, &earlier);
        assert!(!reviewer_retired(&store, &serving));
        // An earlier daemon's record proves nothing to the one serving, and
        // is dropped when the serving daemon records its own.
        assert!(reviewer_retired(&store, &earlier));
        store.retire_recovered(reviewer.id).unwrap();
        let entries = issue(&store, &serving);
        let listed = vec![entries[0].replacement.clone()];
        store.retire_recovered(reviewer.id).unwrap();
        assert!(matches!(
            compare_with_lineage(&expected, &serving, &[], &listed, &store.recovered_chats().unwrap()),
            Outcome::Unverified { missing, changed, unexpected, detail, .. }
                if missing.is_empty() && changed.is_empty() && unexpected.is_empty()
                    && detail.contains("1 missing")
        ));
        issue(&store, &serving);
        assert!(reviewer_retired(&store, &serving));
        assert!(
            !store
                .record_retired(ordinary.id, &earlier, CloseReason::LegacyPermissionReviewer)
                .unwrap()
        );
        let lineage = store.recovered_chats().unwrap();
        assert_eq!(lineage.retired_count(), 1);
        assert!(lineage.proves_retired(&reviewer, &serving));
    }

    /// An agent the update left without its console is named, by the pane that
    /// can reconnect it. One the census doesn't list explains nothing here.
    #[test]
    fn update_recovery_names_the_agent_whose_console_is_disconnected() {
        use crate::chat::unfinished::{CONSOLE_DISCONNECTED, Chat, Fact};
        let console = terminal();
        let census = census(&console);
        let disconnected = |session, title: &str| Chat {
            session,
            provider: crate::agent::Provider::Claude,
            conversation: None,
            title: Some(title.into()),
            fact: Fact {
                kind: CONSOLE_DISCONNECTED.into(),
                words: "console disconnected".into(),
                unfinished: false,
                at_ms: None,
                detail: Some("the console did not start.".into()),
                restarted_at_ms: None,
                pull_request: None,
            },
        };
        let told = vec![
            disconnected(crate::model::TerminalId::new(), "Another agent"),
            disconnected(console.session.id, "Fix sign-in"),
        ];
        let observation = || (proof(), Vec::new(), Vec::new(), StartupState::Ready);
        let outcome = census.naming_consoles(
            unverified_evidence(&census, observation(), invalid("the lists differ")),
            told.clone(),
        );
        assert!(
            matches!(&outcome, Outcome::Unverified { missing, .. } if *missing == [console.session.id])
        );
        let failure = census.receipt(outcome).unwrap().failure().to_string();
        assert!(
            failure.contains(
                "Couldn't reconnect the console of “Fix sign-in”, which is still running. Why: the console did not start. Press Try again in the pane to reconnect. The background service is Ready"
            ),
            "{failure}"
        );
        assert!(!failure.contains("Another agent"), "{failure}");

        let usable = Outcome::Usable {
            serving: proof(),
            terminals: 1,
            chats: 0,
            paused_terminals: vec![],
            paused_chats: vec![],
        };
        assert_eq!(census.naming_consoles(usable.clone(), told), usable);
    }

    /// A daemon that answered only that it stayed busy is serving: its
    /// receipt keeps the listener and lists no terminal as missing, although
    /// none was verified. Any other failure keeps the unobserved receipt.
    #[test]
    fn update_recovery_busy_daemon_is_recorded_as_serving_without_losses() {
        let census = census(&terminal());
        let busy = UpdateError::SourceBusy {
            serving: Box::new(proof()),
            message: source::STILL_BUSY_TO_CHECK.into(),
        };
        let receipt = census.unobserved(&busy).unwrap();
        assert!(receipt.has_listener() && !receipt.usable());
        assert!(matches!(
            &receipt.outcome,
            Outcome::Unverified {
                serving: Some(serving),
                readiness: None,
                surviving_terminals: 0,
                expected_terminals: 1,
                missing,
                ..
            } if *serving == proof() && missing.is_empty()
        ));
        assert!(matches!(
            receipt.still_busy(),
            Some(UpdateError::SourceBusy { serving, message })
                if *serving == proof() && message == source::STILL_BUSY_TO_CHECK
        ));
        let failure = receipt.failure().to_string();
        assert!(failure.contains(source::STILL_BUSY_TO_CHECK), "{failure}");
        assert!(
            failure.contains("before retrying the staged update"),
            "{failure}"
        );

        let other = census.unobserved(&invalid("connection refused")).unwrap();
        assert!(!other.has_listener() && other.still_busy().is_none());
        assert!(
            matches!(&other.outcome, Outcome::Unverified { missing, .. } if missing.len() == 1)
        );
    }

    /// Retirement reads its root receipt through the same census. A daemon
    /// that stayed busy there is still reported busy and serving, not as a
    /// failed recovery with every terminal missing.
    #[test]
    fn update_recovery_retirement_keeps_a_busy_census_busy() {
        let census = census(&terminal());
        let receipt = census
            .unobserved(&UpdateError::SourceBusy {
                serving: Box::new(proof()),
                message: source::STILL_BUSY_TO_CHECK.into(),
            })
            .unwrap();
        let error =
            retirement_partition(&receipt, &proof(), &StartupState::Ready, &[], &[]).unwrap_err();
        assert!(
            matches!(&error, UpdateError::SourceBusy { serving, message }
                if **serving == proof() && message == source::STILL_BUSY_TO_CHECK),
            "{error:?}"
        );
        let saved = census.unobserved(&error).unwrap();
        assert!(saved.has_listener() && saved.still_busy().is_some());
    }

    #[test]
    fn update_recovery_require_absent_rejects_serving_inventory_and_pending_checkpoint() {
        let mut empty = census(&terminal());
        empty.source = None;
        empty.terminals.clear();
        assert!(empty.had_no_source());
        for mutation in 0..4 {
            let mut changed = empty.clone();
            match mutation {
                0 => changed.source = Some(proof()),
                1 => changed.terminals.push(terminal().session),
                2 => changed.chats.push(chat()),
                3 => changed.checkpoint_before = Some("pending-checkpoint".into()),
                _ => unreachable!(),
            }
            assert!(
                !changed.had_no_source(),
                "original census mutation {mutation}"
            );
        }
    }

    #[test]
    fn update_recovery_pending_admission_requires_settled_history_and_verified_replacement() {
        let original = terminal();
        let expected = census(&original);
        let same_owner = expected
            .receipt(compare(&expected, &proof(), &[original], &[]))
            .unwrap();
        assert!(same_owner.usable());
        assert!(matches!(
            prepared_service_outcome(&proof(), proof(), StartupState::Ready, None, false),
            PreparedService::Unresolved
        ));
        assert!(matches!(
            prepared_service_outcome(&proof(), proof(), StartupState::Ready, None, true),
            PreparedService::RetainedUnverified(_)
        ));
        assert!(matches!(
            prepared_service_outcome(
                &proof(),
                proof(),
                StartupState::Ready,
                Some(same_owner),
                true
            ),
            PreparedService::RetainedUnverified(_)
        ));
        // The serving incarnation can be the first replacement or a later
        // cold owner. Both require their own verified current inventory.
        for incarnation in ["replacement", "cold-replacement"] {
            let mut serving = proof();
            serving.host_incarnation = incarnation.into();
            let verified = expected
                .receipt(Outcome::Usable {
                    serving: serving.clone(),
                    terminals: 1,
                    chats: 0,
                    paused_terminals: vec![],
                    paused_chats: vec![],
                })
                .unwrap();
            assert!(matches!(
                prepared_service_outcome(
                    &proof(),
                    serving.clone(),
                    StartupState::Ready,
                    Some(verified.clone()),
                    true,
                ),
                PreparedService::HandledVerified { serving: accepted } if accepted == serving
            ));
            let mut other_replacement = serving.clone();
            other_replacement.host_incarnation = "other-replacement".into();
            for (observed, readiness, receipt) in [
                (proof(), StartupState::Ready, verified.clone()),
                (other_replacement, StartupState::Ready, verified.clone()),
                (
                    serving.clone(),
                    StartupState::Retained {
                        detail: "restoration is incomplete".into(),
                    },
                    verified,
                ),
                (
                    serving.clone(),
                    StartupState::Ready,
                    expected
                        .unverified("An original owner was explicitly closed after recovery".into())
                        .unwrap(),
                ),
            ] {
                assert!(matches!(
                    prepared_service_outcome(&proof(), observed, readiness, Some(receipt), true),
                    PreparedService::RetainedUnverified(_)
                ));
            }
        }
    }

    #[test]
    fn update_recovery_handled_capture_cannot_fall_back_to_empty_or_foreign_source() {
        let mut serving = proof();
        serving.host_incarnation = "replacement".into();
        let mut foreign = serving.clone();
        foreign.host_incarnation = "different-owner".into();
        assert!(require_captured_owner(None, None).is_ok());
        assert!(require_captured_owner(Some(&serving), Some(&serving)).is_ok());
        let original = proof();
        for observed in [None, Some(&foreign), Some(&original)] {
            let error = require_captured_owner(Some(&serving), observed).unwrap_err();
            assert!(error.to_string().contains("no empty census was created"));
        }
    }

    #[test]
    fn update_recovery_retirement_requires_the_root_ready_receipt_and_exact_live_partition() {
        let expected = census(&terminal());
        let mut serving = proof();
        serving.host_incarnation = "replacement".into();
        let paused = expected.terminals[0].id;
        let receipt = expected
            .receipt(Outcome::Usable {
                serving: serving.clone(),
                terminals: 0,
                chats: 0,
                paused_terminals: vec![paused],
                paused_chats: vec![],
            })
            .unwrap();
        let partition =
            retirement_partition(&receipt, &serving, &StartupState::Ready, &[], &[]).unwrap();
        assert_eq!(partition, (vec![paused], vec![]));
        for rejected in [
            expected.receipt(Outcome::NoSource).unwrap(),
            expected.receipt(Outcome::RestartPermitted).unwrap(),
            expected
                .unverified("Current holders were not authenticated".into())
                .unwrap(),
        ] {
            assert!(
                retirement_partition(&rejected, &serving, &StartupState::Ready, &[], &[]).is_err()
            );
        }
        assert!(retirement_partition(&receipt, &proof(), &StartupState::Ready, &[], &[]).is_err());
        assert!(
            retirement_partition(
                &receipt,
                &serving,
                &StartupState::Retained {
                    detail: "not Ready".into()
                },
                &[],
                &[]
            )
            .is_err()
        );
        assert!(
            retirement_partition(&receipt, &serving, &StartupState::Ready, &[terminal()], &[])
                .is_err()
        );
        assert!(
            retirement_partition(&receipt, &serving, &StartupState::Ready, &[], &[chat()]).is_err()
        );
    }

    #[test]
    fn update_recovery_allow_absent_cannot_hide_a_ready_checkpoint() {
        const PRIVATE: &str = "CAGENTS_TEST_ALLOW_ABSENT_READY_CHECKPOINT";
        if std::env::var_os(PRIVATE).is_none() {
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("runtime");
            fs::create_dir(&runtime).unwrap();
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(PRIVATE, root.path())
                .env("XDG_RUNTIME_DIR", runtime)
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("HOME", root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let root = PathBuf::from(std::env::var_os(PRIVATE).unwrap());
        let store = crate::upgrade::handoff::Store::discover().unwrap();
        let mut checkpoint =
            crate::upgrade::handoff::Checkpoint::new(proof(), vec![], vec![], vec![]);
        checkpoint.phase = crate::upgrade::handoff::Phase::Ready;
        store.save(&checkpoint).unwrap();
        let before = fs::read(&store.path).unwrap();
        let mut original = census(&terminal());
        original.source = None;
        original.terminals.clear();
        let path = root.join("original-census.json");
        original.save(&path).unwrap();
        let observed = Census::capture(original.transaction.clone(), BusyPatience::ONCE).unwrap();
        assert!(observed.source.is_none());
        assert!(observed.checkpoint_before.is_some());
        let outcome = root.join("outcome.json");
        for require_absent in [false, true] {
            assert!(verify_file(&path, &outcome, false, true, false, require_absent).is_err());
            let receipt: Receipt = serde_json::from_slice(&fs::read(&outcome).unwrap()).unwrap();
            assert!(matches!(receipt.outcome, Outcome::Unverified { .. }));
            assert!(!receipt.usable());
        }
        assert_eq!(fs::read(&store.path).unwrap(), before);
    }

    struct InventoryFixture {
        proof: HostSessionProof,
        generation: u64,
        mutate_between_lists: bool,
        calls: Vec<&'static str>,
    }
    impl InventorySource for InventoryFixture {
        fn proof(&self) -> &HostSessionProof {
            &self.proof
        }
        fn executable(&self) -> Result<PathBuf, UpdateError> {
            Ok("/fixture/cagentsd".into())
        }
        fn inventory_generation(&mut self) -> Result<u64, UpdateError> {
            self.calls.push("fence");
            Ok(self.generation)
        }
        fn startup_state(&mut self) -> Result<StartupState, UpdateError> {
            self.calls.push("ready");
            Ok(StartupState::Ready)
        }
        fn list_terminals(&mut self) -> Result<Vec<TerminalDescriptor>, UpdateError> {
            self.calls.push("terminals");
            if self.mutate_between_lists {
                self.generation += 2;
            }
            Ok(vec![])
        }
        fn list_chats(&mut self) -> Result<Vec<crate::chat::Session>, UpdateError> {
            self.calls.push("chats");
            Ok(vec![])
        }
    }

    #[test]
    fn update_recovery_inventory_generation_fences_split_lists_even_when_counts_match() {
        for mutate_between_lists in [false, true] {
            let mut source = InventoryFixture {
                proof: proof(),
                generation: 7,
                mutate_between_lists,
                calls: vec![],
            };
            let observed = read_inventory(&mut source);
            assert_eq!(observed.is_ok(), !mutate_between_lists);
            assert_eq!(
                source.calls,
                ["fence", "ready", "terminals", "chats", "ready", "fence"]
            );
            if mutate_between_lists {
                // A remove-and-add between the lists has identical counts and
                // Ready before/after, but cannot become a usable hybrid census.
                assert!(
                    observed
                        .unwrap_err()
                        .to_string()
                        .contains("inventory changed")
                );
            }
        }
    }

    #[test]
    fn update_recovery_observes_durable_evidence_inside_inventory_fence() {
        let mut source = InventoryFixture {
            proof: proof(),
            generation: 7,
            mutate_between_lists: false,
            calls: vec![],
        };
        let (_, evidence) =
            read_inventory_with(&mut source, |_, _, _, _, _| Ok("read-only evidence")).unwrap();
        assert_eq!(evidence, "read-only evidence");
        assert_eq!(
            source.calls,
            ["fence", "ready", "terminals", "chats", "ready", "fence"]
        );
        source.calls.clear();
        assert!(
            read_inventory_with(&mut source, |_, _, _, _, _| Err::<(), _>(invalid(
                "unsafe evidence"
            )))
            .is_err()
        );
        assert_eq!(source.calls, ["fence", "ready", "terminals", "chats"]);
    }

    #[test]
    fn update_recovery_evidence_failure_keeps_serving_ready_and_direct_terminal_continuity() {
        let original = terminal();
        let mut expected = census(&original);
        let missing = chat();
        expected.chats.push(missing.clone());
        let mut serving = proof();
        serving.host_incarnation = "cold-e".into();
        let mut current = original.clone();
        current.session.continuity = TerminalContinuity::Live {
            host_session_id: serving.host_session_id.clone(),
            boot_id: serving.boot_id.clone(),
            host_incarnation: serving.host_incarnation.clone(),
        };
        current.upgrade_sources.push(original.session);
        let outcome = unverified_evidence(
            &expected,
            (serving.clone(), vec![current], vec![], StartupState::Ready),
            invalid("The original accepted native owner is absent"),
        );
        assert!(
            matches!(&outcome, Outcome::Unverified { serving:Some(owner), readiness:Some(StartupState::Ready), surviving_terminals:1, expected_terminals:1, missing:absent, changed, unexpected, detail, .. }
            if owner == &serving && absent.is_empty() && changed.is_empty() && unexpected.is_empty()
                && detail.contains("1 of 1 original terminals") && detail.contains("--no-start daemon status"))
        );
        assert!(!expected.receipt(outcome).unwrap().usable());
    }

    #[test]
    fn update_recovery_evidence_failure_never_promotes_matching_direct_inventory() {
        let original = terminal();
        let expected = census(&original);
        for readiness in [
            StartupState::Ready,
            StartupState::Restoring { awaiting: 1 },
            StartupState::Retained {
                detail: "original work retained".into(),
            },
        ] {
            let outcome = unverified_evidence(
                &expected,
                (proof(), vec![original.clone()], vec![], readiness.clone()),
                invalid("unsafe recovered lineage"),
            );
            assert!(
                matches!(&outcome, Outcome::Unverified { serving:Some(owner), readiness:Some(observed), surviving_terminals:1, missing, changed, unexpected, .. }
                if owner == &proof() && observed == &readiness && missing.is_empty() && changed.is_empty() && unexpected.is_empty())
            );
            assert!(!expected.receipt(outcome).unwrap().usable());
        }
    }

    #[test]
    fn update_recovery_evidence_error_still_checks_closing_inventory_fence() {
        for mutate_between_lists in [false, true] {
            let mut source = InventoryFixture {
                proof: proof(),
                generation: 7,
                mutate_between_lists,
                calls: vec![],
            };
            let observed = read_inventory_with(&mut source, |_, _, _, _, _| {
                Ok(Err::<(), _>(invalid("unverified cold lineage")))
            });
            assert_eq!(observed.is_ok(), !mutate_between_lists);
            assert_eq!(
                source.calls,
                ["fence", "ready", "terminals", "chats", "ready", "fence"]
            );
            if !mutate_between_lists {
                let ((owner, _, _, readiness), evidence) = observed.unwrap();
                assert_eq!(owner, proof());
                assert_eq!(readiness, StartupState::Ready);
                assert!(evidence.is_err());
            }
        }
    }

    #[test]
    fn update_recovery_receipt_is_bound_to_one_private_census_and_transaction() {
        let original = terminal();
        let expected = census(&original);
        let receipt = expected
            .receipt(compare(&expected, &proof(), &[original], &[]))
            .unwrap();
        assert!(receipt.usable());
        assert!(receipt.matches(&expected).is_ok());
        let mut changed = expected.clone();
        changed.transaction = uuid::Uuid::new_v4().to_string();
        assert!(receipt.matches(&changed).is_err());
        changed = expected.clone();
        changed.terminals[0]
            .launch
            .arguments
            .push("private-change".into());
        assert!(receipt.matches(&changed).is_err());
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("census.json");
        expected.save(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            Census::load(&path).unwrap().digest().unwrap(),
            expected.digest().unwrap()
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Census::load(&path).is_err());
    }
    #[test]
    fn update_recovery_ready_is_distinct_from_restart_permission_and_prepared_handoff() {
        let expected = census(&terminal());
        let permission = expected.receipt(Outcome::RestartPermitted).unwrap();
        assert!(!permission.usable());
        let prepared = expected
            .receipt(Outcome::NeedsTargetRecovery {
                checkpoint_digest: "immutable-byte-digest".into(),
                source: proof(),
            })
            .unwrap();
        assert!(!prepared.usable());
        assert!(matches!(
            prepared.failure(),
            UpdateError::TargetRecoveryRequired(_)
        ));
        assert_eq!(
            prepared.target_required().unwrap().census_digest,
            expected.digest().unwrap()
        );
        let error = expected
            .unverified("Listener is retained, not ready".into())
            .unwrap();
        assert!(!error.usable());
        assert!(
            error
                .failure()
                .to_string()
                .contains("--no-start terminal list")
        );
        assert!(!error.failure().to_string().contains("daemon start"));
    }

    #[test]
    fn an_exited_verifier_cannot_leave_a_pending_marker_as_its_verdict() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let verifier = target.join("bin/cagents");
        fs::create_dir_all(verifier.parent().unwrap()).unwrap();
        fs::write(&verifier, "#!/bin/sh\nexit 17\n").unwrap();
        fs::set_permissions(&verifier, fs::Permissions::from_mode(0o700)).unwrap();
        let census = census(&terminal());
        let state = directory.path();
        let job = &census.transaction;
        assert!(matches!(
            census.verify_with_target(&target, state, job),
            Err(UpdateError::Exited { status, .. }) if status.code() == Some(17)
        ));
        assert!(matches!(
            read_receipt(state, job),
            Ok(Reading::Pending { .. })
        ));
    }

    /// The placeholder a coordinator saves just before the target's verifier
    /// runs, exactly as 0.2.3 writes it for the e8bbb84f2 census, reads as a
    /// verification still under way rather than as an unusable service.
    #[test]
    fn the_pending_verification_placeholder_is_not_a_verdict() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/update-e8bbb84f2-reached-target");
        let job = "467204f6-b633-4600-b92d-afd4a95547f8";
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        let write = |path: PathBuf, bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        write(
            census_path(state, job),
            &fs::read(fixture.join("census.json")).unwrap(),
        );
        let pending = fs::read_to_string(fixture.join("pending.json")).unwrap();
        let census = Census::load(&census_path(state, job)).unwrap();
        assert_eq!(
            serde_json::to_string(&census.unverified(PENDING_VERIFICATION.into()).unwrap())
                .unwrap(),
            pending,
            "this build saves the same placeholder 0.2.3 does"
        );
        write(outcome_path(state, job), pending.as_bytes());
        let Reading::Pending { since } = read_receipt(state, job).unwrap() else {
            panic!("the placeholder must read as pending");
        };
        assert_eq!(
            since,
            fs::metadata(outcome_path(state, job))
                .unwrap()
                .modified()
                .unwrap()
        );

        // The same shape with any other detail is the verifier's verdict.
        let failed = pending.replace(
            PENDING_VERIFICATION,
            "The verifier did not finish successfully; its partial receipt is not readiness proof",
        );
        write(outcome_path(state, job), failed.as_bytes());
        assert_eq!(read_receipt(state, job).unwrap(), Reading::Unusable);

        write(
            outcome_path(state, job),
            &fs::read(fixture.join("recovery.json")).unwrap(),
        );
        assert!(matches!(
            read_receipt(state, job).unwrap(),
            Reading::Usable(_)
        ));
    }

    /// The census and receipt an e8bbb84f2 worker wrote after its successor
    /// check failed against a newer protocol: the target's verifier had found
    /// every session usable. Paths and user names are anonymized; the digest is
    /// recomputed, so loading it also proves the old census still digests alike.
    #[test]
    fn e8bbb84f2_update_completes_with_pane_reconnect_notes() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/update-e8bbb84f2-reached-target");
        let job = "467204f6-b633-4600-b92d-afd4a95547f8";
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        let write = |path: PathBuf, bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        let census = fs::read(fixture.join("census.json")).unwrap();
        let receipt = fs::read_to_string(fixture.join("recovery.json")).unwrap();
        write(census_path(state, job), &census);
        write(outcome_path(state, job), receipt.as_bytes());
        let serving = verified_serving(state, job).unwrap().unwrap();
        assert_eq!(
            serving.host_incarnation,
            crate::model::HostIncarnation::new("af2d02a9-f1dc-4bd8-9bae-9c549c9b640f")
        );

        let paused = receipt.replace(
            r#""paused_chats":[]"#,
            r#""paused_chats":["ad403961-e15a-4778-a26a-303008c4930f"]"#,
        );
        assert_ne!(paused, receipt);
        write(outcome_path(state, job), paused.as_bytes());
        assert_eq!(
            verified_serving(state, job).unwrap(),
            Some(serving.clone()),
            "a paused session can coexist with a usable target"
        );

        // The old worker spoke 191. The 0.2.3 verifier's receipt proves
        // readiness at 198 without asking the successor for source admission.
        #[cfg(feature = "host")]
        {
            let paths = crate::daemon::RuntimePaths {
                directory: state.to_owned(),
                lock: state.join("cagentsd.lock"),
                socket: state.join("cagentsd.sock"),
            };
            let mut live = serving;
            live.boot_id = crate::daemon::read_boot_id().unwrap();
            let _lease = crate::daemon::HostLease::acquire(&paths, &live).unwrap();
            let listener = crate::descriptor::bind(&paths.socket).unwrap();
            let executable = std::env::current_exe().unwrap();
            source::Peer::confirm_serving(&paths.socket, &executable, &live).unwrap();
            let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
            let mut frames = Vec::new();
            stream.read_to_end(&mut frames).unwrap();
            assert!(frames.is_empty(), "the worker sent a protocol request");
        }

        let notes = "Build pane made no progress reconnecting for 90 seconds.\nGemini could not reconnect.\nSaved chat identity could not be confirmed.";
        let mut update = UpdateJob {
            id: job.into(),
            version: "0.2.3".into(),
            phase: UpdatePhase::Installing,
            message: "Installing".into(),
            log_path: state.join("update.log"),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let completion = finish_reopening_windows(
            state,
            &mut update,
            Ok(()),
            Ok(Handoff::Served),
            Ok(Some(notes.into())),
        );
        finish_worker(
            state,
            &mut update,
            completion,
            &mut floor::Survivors::default(),
        )
        .unwrap();
        let recorded: UpdateJob =
            serde_json::from_slice(&fs::read(state.join("status.json")).unwrap()).unwrap();
        assert_eq!(recorded.phase, UpdatePhase::Complete);
        assert_eq!(
            recorded.message,
            format!("Updated to cagents {}\n\n{notes}", recorded.version)
        );

        let unverified = Census::load(&census_path(state, job))
            .unwrap()
            .receipt(Outcome::RestartPermitted)
            .unwrap();
        write(
            outcome_path(state, job),
            &serde_json::to_vec(&unverified).unwrap(),
        );
        assert_eq!(verified_serving(state, job).unwrap(), None);

        write(outcome_path(state, job), receipt.as_bytes());
        let mut changed: serde_json::Value = serde_json::from_slice(&census).unwrap();
        changed["checkpoint_before"] = "another".into();
        write(
            census_path(state, job),
            &serde_json::to_vec(&changed).unwrap(),
        );
        assert!(
            verified_serving(state, job).is_err(),
            "a receipt for another census proves nothing"
        );
    }

    #[test]
    fn update_recovery_separates_terminals_from_chats_and_allows_new_or_retired_chats() {
        use crate::upgrade::handoff::{Chat, CloseReason, RecoveredChat, Store};

        let original_term = terminal();
        let existing_chat = chat();
        let retired_idle = chat();
        let retired_cap = chat();
        let newly_started = chat();
        let mut expected = census(&original_term);
        expected.chats = vec![
            existing_chat.clone(),
            retired_idle.clone(),
            retired_cap.clone(),
        ];

        let mut serving = proof();
        serving.host_incarnation = "replacement".into();
        let mut live_term = original_term.clone();
        live_term.session.continuity = TerminalContinuity::Live {
            host_session_id: serving.host_session_id.clone(),
            boot_id: serving.boot_id.clone(),
            host_incarnation: serving.host_incarnation.clone(),
        };
        live_term
            .upgrade_sources
            .push(original_term.session.clone());

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let entries: Vec<_> = expected
            .chats
            .iter()
            .map(|source| {
                let mut replacement = source.clone();
                replacement.proof = Some(serving.clone());
                RecoveredChat {
                    evidence: Chat {
                        source: source.clone(),
                        launch: source.launch.clone(),
                        previous_sources: vec![],
                    },
                    replacement,
                    aliases: vec![],
                }
            })
            .collect();
        store.record_recovered(&entries).unwrap();
        assert!(
            store
                .record_retired(retired_idle.id, &serving, CloseReason::IdleProvider)
                .unwrap()
        );
        assert!(
            store
                .record_retired(retired_cap.id, &serving, CloseReason::CapacityLimit)
                .unwrap()
        );
        store.retire_recovered(retired_idle.id).unwrap();
        store.retire_recovered(retired_cap.id).unwrap();
        let lineage = store.recovered_chats().unwrap();

        let mut fresh_chat = newly_started.clone();
        fresh_chat.proof = Some(serving.clone());
        let live_chats = vec![entries[0].replacement.clone(), fresh_chat];

        // Retired chats (idle + capacity) + a newly started chat after recovery
        // MUST succeed with Outcome::Usable while preserving wire schema.
        let outcome = compare_with_lineage(
            &expected,
            &serving,
            std::slice::from_ref(&live_term),
            &live_chats,
            &lineage,
        );
        assert!(
            matches!(
                &outcome,
                Outcome::Usable {
                    serving: owner,
                    terminals: 1,
                    chats: 2,
                    paused_terminals,
                    paused_chats,
                } if owner == &serving && paused_terminals.is_empty() && paused_chats.is_empty()
            ),
            "{outcome:?}"
        );
        // Verify exact v0.2.15 wire schema keys on serialized Receipt (deny_unknown_fields).
        let receipt = expected.receipt(outcome).unwrap();
        let json = serde_json::to_value(&receipt).unwrap();
        let outcome_keys: BTreeSet<&str> = json["outcome"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            outcome_keys,
            BTreeSet::from([
                "state",
                "serving",
                "terminals",
                "chats",
                "paused_terminals",
                "paused_chats"
            ])
        );

        // Expected live terminal survival remains strictly verified.
        let missing_term = compare_with_lineage(&expected, &serving, &[], &live_chats, &lineage);
        assert!(matches!(
            missing_term,
            Outcome::Unverified {
                surviving_terminals: 0,
                expected_terminals: 1,
                missing,
                unexpected,
                changed,
                ..
            } if missing == [original_term.session.id] && unexpected.is_empty() && changed.is_empty()
        ));
    }
}
