//! Lets the daemon's tests act as a parked update's claimant in real processes.
//!
//! The claim, its receipts and the verdict on them come from production code.
//! What surrounds them is absent: the installed images, the updater's leases
//! and its status, request and cutover records.
use super::*;

pub struct ReadyRehearsal(ReadyPlanEvidence<'static>);

impl ReadyRehearsal {
    /// Name the Ready `checkpoint` that `source` left. The private directory
    /// `state` takes the receipts.
    pub fn new(state: &Path, source: HostSessionProof, checkpoint: &Path) -> Result<Self, String> {
        let bytes = read_checkpoint(checkpoint)?.ok_or("The rehearsal has no checkpoint")?;
        let metadata = fs::symlink_metadata(checkpoint).map_err(|error| error.to_string())?;
        Ok(Self(ReadyPlanEvidence {
            authority: Cow::Owned(Authority {
                version: 1,
                origin: Origin::AcknowledgedPrepare,
                job: uuid::Uuid::new_v4().to_string(),
                request_identity: digest(b"rehearsed review"),
                job_request_hash: digest(b"rehearsed request"),
                reviewed: None,
                source,
                census: Census::default().into(),
                windows: Vec::new(),
                expected: Vec::new(),
                checkpoint_path: checkpoint.to_owned(),
                checkpoint_hash: digest(&bytes),
                worker_path: state.join("lock"),
                fence_path: PathBuf::new(),
                legacy_path: PathBuf::new(),
                daemon_path: PathBuf::new(),
                target: PathBuf::new(),
                target_hash: digest(b"rehearsed target"),
            }),
            checkpoint: (metadata.dev(), metadata.ino()),
            capture_digest: digest(b"rehearsed capture"),
        }))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        fs::write(path, serde_json::to_vec(&self.0)?)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        Ok(Self(serde_json::from_slice(&fs::read(path)?)?))
    }

    /// Record the running process as the update's first claimant.
    pub fn claim(&self, successor: &HostSessionProof) -> io::Result<ReadyAdmission> {
        let authority = self.0.authority.as_ref();
        claim_ready_activation(authority, &self.0.capture_digest, successor, None)?;
        let unheld = || File::open("/dev/null");
        Ok(ReadyAdmission {
            return_capture: None,
            authority: authority.clone(),
            custody: Inherited {
                authority: None,
                worker: unheld()?,
                fence: unheld()?,
                legacy: unheld()?,
                daemon: unheld()?,
            },
            successor: successor.clone(),
            saved_predecessor: (authority.source.clone(), None),
            runtime_claim: None,
            requires_durable_workspace: false,
            retry_predecessor: None,
        })
    }

    /// The verdict a selected daemon reaches on the claimant before it parks
    /// the originals again.
    pub fn verify_selected_start(&self) -> Result<(), String> {
        let evidence = &self.0;
        let claim = evidence.latest_claim()?;
        evidence.verify_unmodified_checkpoint()?;
        evidence.verify_exited_cutover_claim(
            &evidence.authority.job_request_hash,
            &evidence.authority.checkpoint_hash,
            evidence.source(),
            evidence.saved_windows(),
            claim
                .successor_proof
                .as_ref()
                .ok_or("The rehearsed claimant has no proof")?,
            &claim.successor,
        )?;
        evidence.verify_parked_workspace_initialization()
    }

    /// The verdict an updater reaches before it starts the unselected
    /// candidate a second time.
    pub fn verify_unselected_retry(&self) -> Result<(), String> {
        self.0.require_pre_effects_retry()
    }
}
