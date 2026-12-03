use super::*;

#[cfg(any(test, feature = "update-worker"))]
mod waiting;
#[cfg(any(test, feature = "update-worker"))]
#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
pub(super) use waiting::wait;
#[cfg(any(test, feature = "update-worker"))]
pub(super) use waiting::{
    check_before_window_preparation, check_cancelled, check_window_checkpoint, prepared,
    resume_cancellation, wait_approved, wait_draining, wait_input_settled, wait_stop,
};

/// How long an update confirmed to wait for turns to finish holds new turns
/// at most. Turns still finishing then leave the update uninstalled, which
/// its record says with their names, and the held work goes on.
pub(super) const DRAIN_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmation {
    pub nonce: String,
    #[serde(default)]
    pub stop: Option<floor_display::StopList>,
    /// The command that reviews stopping blocked work from a terminal, for a
    /// window's review: a window cannot confirm that stop itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_command: Option<String>,
    pub preview: impact::Preview,
    pub expires_at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Choice {
    Confirm,
    StopListed {
        items_digest: String,
    },
    Policy(impact::Policy),
    Cancel,
    /// The terminal's `i` choice approves interruption of the displayed work.
    /// A policy selector alone still requires ordinary review.
    InterruptNow,
}

#[derive(Serialize, Deserialize)]
struct Decision {
    job: String,
    nonce: String,
    choice: Choice,
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// A stable, private cancellation nonce exists before the worker is spawned,
/// independently of the previews it will later publish for approval.
pub(super) fn initialize(state: &Path, job: &str) -> Result<PathBuf, UpdateError> {
    let path = state.join(format!("{job}.cancel-nonce"));
    let file = private_create(&path)?;
    let result = (|| {
        serde_json::to_writer(&file, &uuid::Uuid::new_v4().to_string())?;
        file.sync_all()?;
        File::open(state)?.sync_all()?;
        Ok::<_, UpdateError>(())
    })();
    result.inspect_err(|_| discard_unpublished_artifact(&path))?;
    Ok(path)
}

fn cancellation_nonce(state: &Path, job: &str) -> Result<Option<String>, UpdateError> {
    let bytes = match read_private(
        &state.join(format!("{job}.cancel-nonce")),
        SMALL_ASSET_LIMIT,
    ) {
        Ok(bytes) => bytes,
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let nonce: String = serde_json::from_slice(&bytes)?;
    if uuid::Uuid::parse_str(&nonce)
        .ok()
        .is_none_or(|id| id.to_string() != nonce)
    {
        return Err(invalid("invalid update cancellation identifier"));
    }
    Ok(Some(nonce))
}

#[cfg(any(test, feature = "update-worker"))]
pub(super) fn cancellation_path(state: &Path, job: &str) -> Result<Option<PathBuf>, UpdateError> {
    Ok(cancellation_nonce(state, job)?.map(|nonce| state.join(format!("{job}.{nonce}.cancel"))))
}

/// True means cancellation was recorded before the preparation boundary.
/// False means the worker must finish restoring service instead.
pub fn cancel(job: &str) -> Result<bool, UpdateError> {
    let state = running_installation()?.state_dir()?;
    cancel_at(&state, job)
}

pub(super) fn cancel_at(state: &Path, job: &str) -> Result<bool, UpdateError> {
    let _decisions = DecisionLease::acquire(state, job)?;
    let current: UpdateJob =
        serde_json::from_slice(&read_private(&state.join("status.json"), JOB_STATE_LIMIT)?)?;
    if current.id != job || current.phase.is_terminal() {
        return Ok(false);
    }
    let Some(nonce) = cancellation_nonce(state, job)? else {
        return Ok(false);
    };
    publish_decision(state, job, &nonce, Choice::Cancel)?;
    Ok(true)
}

/// A choice only applies to the exact preview still held by the leased worker.
/// Unique files avoid replacing another window's decision mid-read.
pub fn decide(job: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
    submit(job, nonce, choice, DecisionSource::Controls)
}

pub(super) fn answer_prompt(job: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
    submit(job, nonce, choice, DecisionSource::Prompt)
}

#[derive(Clone, Copy)]
enum DecisionSource {
    Controls,
    Prompt,
}

fn submit(
    job: &str,
    nonce: &str,
    choice: Choice,
    source: DecisionSource,
) -> Result<(), UpdateError> {
    for value in [job, nonce] {
        if uuid::Uuid::parse_str(value)
            .ok()
            .is_none_or(|id| id.to_string() != value)
        {
            return Err(invalid("invalid update confirmation identifier"));
        }
    }
    let state = running_installation()?.state_dir()?;
    decide_at_from(&state, job, nonce, choice, source)
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
pub(super) fn decide_at(
    state: &Path,
    job: &str,
    nonce: &str,
    choice: Choice,
) -> Result<(), UpdateError> {
    decide_at_from(state, job, nonce, choice, DecisionSource::Controls)
}

fn decide_at_from(
    state: &Path,
    job: &str,
    nonce: &str,
    choice: Choice,
    source: DecisionSource,
) -> Result<(), UpdateError> {
    let _decisions = DecisionLease::acquire(state, job)?;
    let current: UpdateJob =
        serde_json::from_slice(&read_private(&state.join("status.json"), JOB_STATE_LIMIT)?)?;
    let cancel = matches!(choice, Choice::Cancel);
    let accepts_choice = match source {
        DecisionSource::Prompt => current.phase == UpdatePhase::AwaitingConfirmation,
        DecisionSource::Controls => {
            matches!(
                current.phase,
                UpdatePhase::AwaitingConfirmation | UpdatePhase::WaitingForIdle
            ) || cancel && current.phase == UpdatePhase::ClosingWindows
        }
    };
    if !accepts_choice
        || current.id != job
        || current.confirmation.as_ref().is_none_or(|confirmation| {
            confirmation.nonce != nonce
                || (!cancel || matches!(source, DecisionSource::Prompt))
                    && now_ms() >= confirmation.expires_at_unix_ms
        })
    {
        return Err(UpdateError::DecisionExpired);
    }
    if matches!(source, DecisionSource::Prompt)
        && state.join(format!("{job}.{nonce}.decision")).try_exists()?
    {
        return Err(UpdateError::DecisionAlreadySubmitted);
    }
    publish_decision(state, job, nonce, choice)
}

/// Serialize cancellation publication with closing its admission. The worker
/// never promises cancellation after it has begun preparing the source.
struct DecisionLease(File);

impl DecisionLease {
    fn acquire(state: &Path, job: &str) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(state.join(format!("{job}.decisions.lock")))?;
        loop {
            // SAFETY: a live, private file descriptor; the guard owns the lock.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self(file));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl Drop for DecisionLease {
    fn drop(&mut self) {
        // SAFETY: the guard retains the locked descriptor for this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn publish_decision(
    state: &Path,
    job: &str,
    nonce: &str,
    choice: Choice,
) -> Result<(), UpdateError> {
    let suffix = if matches!(choice, Choice::Cancel) {
        "cancel"
    } else {
        "decision"
    };
    let path = state.join(format!("{job}.{nonce}.{suffix}"));
    let temporary = state.join(format!("{}.decision-writing", uuid::Uuid::new_v4()));
    let file = private_create(&temporary)?;
    serde_json::to_writer(
        &file,
        &Decision {
            job: job.into(),
            nonce: nonce.into(),
            choice,
        },
    )?;
    file.sync_all()?;
    let published = fs::hard_link(&temporary, &path);
    let _ = fs::remove_file(&temporary);
    match published {
        Ok(()) => (),
        Err(error) if suffix == "cancel" && error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(UpdateError::DecisionAlreadySubmitted);
        }
        Err(error) => return Err(error.into()),
    }
    File::open(state)?.sync_all()?;
    Ok(())
}

/// How an update first treats turns under way: it interrupts them, and they
/// resume after the update. The person can choose to wait for them instead.
pub const DEFAULT_POLICY: impact::Policy = impact::Policy::Interrupt;

/// Closing a review is a cancellation unless something it named had to be
/// resolved by hand first; then that is why the update was not installed.
pub(super) fn closed(preview: &impact::Preview) -> UpdateError {
    refused(preview, false).unwrap_or(UpdateError::Cancelled)
}

fn refused(preview: &impact::Preview, expired: bool) -> Option<UpdateError> {
    let refusal = preview.refusal()?;
    Some(UpdateError::Refused(Box::new(impact::Refusal {
        expired,
        ..refusal
    })))
}
