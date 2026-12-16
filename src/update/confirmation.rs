use super::*;

const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(30 * 60);
/// How long an update confirmed to wait for turns to finish holds new turns
/// at most. Turns still finishing then leave the update uninstalled, which
/// its record says with their names, and the held work goes on.
pub(super) const DRAIN_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// How long a waiting update pauses before it reads its decision and the
/// conversations it would stop again. Half a second is too short for a
/// person answering a prompt to notice; tests answer at once, so a pause
/// would only slow them.
fn decision_poll() -> Duration {
    if crate::test_binary::is_test_binary() {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(500)
    }
}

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

impl Confirmation {
    /// The source reissues its internal shutdown capability on every
    /// observation. The worker uses the fresh capability for preparation;
    /// a rotated token alone does not change what the person can review.
    fn same_review(&self, published: &Self) -> bool {
        let mut published = published.clone();
        if let (Some(current), Some(previous)) =
            (&self.preview.daemon, &mut published.preview.daemon)
        {
            previous
                .capability
                .token
                .clone_from(&current.capability.token);
            previous.capability.expires_at_unix_ms = current.capability.expires_at_unix_ms;
        }
        self == &published
    }
}

fn publish_review(
    state: &Path,
    job: &mut UpdateJob,
    confirmation: Confirmation,
    phase: UpdatePhase,
    message: impl FnOnce(&UpdateJob) -> Result<String, UpdateError>,
) -> Result<(), UpdateError> {
    if job.phase != phase
        || job
            .confirmation
            .as_ref()
            .is_none_or(|published| !confirmation.same_review(published))
    {
        let message = message(job)?;
        job.confirmation = Some(confirmation);
        set_phase(state, job, phase, &message)?;
    }
    Ok(())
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

/// Cancellation is independent of approval: an already published Confirm must
/// never prevent a later Ctrl-C from reaching the detached worker.
pub(super) fn check_cancelled(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    if let Some(nonce) = cancellation_nonce(state, &job.id)? {
        check_cancellation(state, &job.id, &nonce)?;
    }
    if let Some(confirmation) = &job.confirmation {
        check_cancellation(state, &job.id, &confirmation.nonce)?;
    }
    Ok(())
}

/// Within a review, its own Cancel closes it. Closing a review that named
/// something to resolve by hand first records that refusal; cancelling the
/// whole update, as Ctrl-C does, stays a cancellation.
fn check_review_closed(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    if let Some(nonce) = cancellation_nonce(state, &job.id)? {
        check_cancellation(state, &job.id, &nonce)?;
    }
    if let Some(confirmation) = &job.confirmation {
        match check_cancellation(state, &job.id, &confirmation.nonce) {
            // The preview it closed is the one the person was shown.
            Err(UpdateError::Cancelled) => return Err(closed(&confirmation.preview)),
            result => result?,
        }
    }
    Ok(())
}

fn check_cancellation(state: &Path, job: &str, nonce: &str) -> Result<(), UpdateError> {
    let path = state.join(format!("{job}.{nonce}.cancel"));
    match read_private(&path, SMALL_ASSET_LIMIT) {
        Ok(bytes) => {
            let decision: Decision = serde_json::from_slice(&bytes)?;
            if decision.job != job
                || decision.nonce != nonce
                || !matches!(decision.choice, Choice::Cancel)
            {
                return Err(invalid(
                    "update cancellation does not match the current review",
                ));
            }
            Err(UpdateError::Cancelled)
        }
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Pre-approved explicit consent to park a specific set of idle, non-live
/// conversations from the update review without stopping live terminals or
/// active turns. Bound to the exact candidate, source proof and session owners.
#[derive(Clone, Debug)]
struct ParkIdleApproval {
    reviewed: impact::Preview,
}

impl ParkIdleApproval {
    fn from_preview(preview: &impact::Preview, items_digest: &str) -> Option<Self> {
        let daemon = preview.daemon.as_ref()?;
        if !daemon.parkable_idle_only()
            || daemon.parkable_idle_digest().as_deref() != Some(items_digest)
        {
            return None;
        }
        Some(Self {
            reviewed: preview.clone(),
        })
    }

    fn covers_review(&self, preview: &impact::Preview) -> bool {
        self.reviewed.covers(preview)
            && preview
                .daemon
                .as_ref()
                .is_some_and(impact::DaemonImpact::parkable_idle_only)
    }

    fn authorizes_stop(&self, preview: &impact::Preview, list: &floor_display::StopList) -> bool {
        if !self.covers_review(preview)
            || list.background_tasks != 0
            || !list.interrupted_turns.is_empty()
            || list.items.is_empty()
        {
            return false;
        }
        let Some(daemon) = &preview.daemon else {
            return false;
        };
        // Mirror `floor_prediction::needs_service_stop`: an unresolved or
        // unreadable checkpoint would promote the floor to a full service stop,
        // which a window park-idle approval must never authorize.
        let checkpoint_conflicts = crate::upgrade::handoff::Store::existing()
            .and_then(|store| {
                store.map_or(Ok(false), |store| {
                    store.conflicts_with_source(&daemon.capability.proof)
                })
            })
            .unwrap_or(true);
        if checkpoint_conflicts {
            return false;
        }
        let expected: std::collections::BTreeSet<_> = daemon
            .parkable_idle_sessions()
            .into_iter()
            .map(|session| session.id)
            .collect();
        let mut listed = std::collections::BTreeSet::new();
        for item in &list.items {
            if item.kind != impact::SessionKind::NativeChat || !listed.insert(item.id) {
                return false;
            }
        }
        listed == expected
    }
}

fn park_idle_approvals()
-> &'static std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), ParkIdleApproval>> {
    static APPROVALS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), ParkIdleApproval>>,
    > = std::sync::OnceLock::new();
    APPROVALS.get_or_init(Default::default)
}

fn store_park_idle_approval(state: &Path, job: &str, approval: ParkIdleApproval) {
    park_idle_approvals()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((state.to_path_buf(), job.to_owned()), approval);
}

fn peek_park_idle_approval(state: &Path, job: &str) -> Option<ParkIdleApproval> {
    park_idle_approvals()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(state.to_path_buf(), job.to_owned()))
        .cloned()
}

fn take_park_idle_approval(state: &Path, job: &str) -> Option<ParkIdleApproval> {
    park_idle_approvals()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&(state.to_path_buf(), job.to_owned()))
}

fn clear_park_idle_approval(state: &Path, job: &str) {
    let _ = take_park_idle_approval(state, job);
}

/// Ensures any park-idle pre-approval for `job` is cleared on early error or
/// cancellation unless explicitly preserved for the upcoming `wait_stop`.
struct ParkIdleGuard<'a> {
    state: &'a Path,
    job: String,
    clear_on_drop: bool,
}

impl<'a> ParkIdleGuard<'a> {
    fn new(state: &'a Path, job: String) -> Self {
        Self {
            state,
            job,
            clear_on_drop: true,
        }
    }

    fn preserve(mut self) {
        self.clear_on_drop = false;
    }
}

impl Drop for ParkIdleGuard<'_> {
    fn drop(&mut self) {
        if self.clear_on_drop {
            clear_park_idle_approval(self.state, &self.job);
        }
    }
}

/// Close cancellation admission immediately before requesting preparation.
/// Once this boundary is crossed the worker must restore service even if its
/// observing CLI goes away. A cancellation already acknowledged always wins.
pub(super) fn prepared(state: &Path, job: &mut UpdateJob) -> Result<(), UpdateError> {
    clear_park_idle_approval(state, &job.id);
    let _decisions = DecisionLease::acquire(state, &job.id)?;
    check_cancelled(state, job)?;
    job.confirmation = None;
    write_job(state, job)?;
    match fs::remove_file(state.join(format!("{}.cancel-nonce", job.id))) {
        Ok(()) => File::open(state)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// A refused request has not ended anything. Restore cancellation before any
/// renewed human review, while keeping its publication serialized with Ctrl-C.
pub(super) fn resume_cancellation(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    let _decisions = DecisionLease::acquire(state, &job.id)?;
    if cancellation_nonce(state, &job.id)?.is_none() {
        initialize(state, &job.id)?;
    }
    Ok(())
}

/// Keep the verified assets and worker lease alive while any window may resume
/// this preview. Neither helper death nor an expired choice permits installation.
///
/// `terminal` is whether the update runs from a terminal, the only place
/// that can confirm stopping the work a blocked review names. Started from a
/// window, a blocked review is never approved into closing windows: the
/// stop it would need is refused anyway, after every window was saved and
/// frozen for nothing.
#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
pub(super) fn wait(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<impact::Preview, UpdateError> {
    wait_for(
        state,
        job,
        terminal,
        Opening::Review(impact::Policy::WhenIdle),
        CONFIRMATION_LIFETIME,
        DRAIN_LIMIT,
        || None,
        observe,
    )
    .map(|(preview, _)| preview)
}

/// [`wait`], holding new turns from the moment the person confirms until
/// the caller drops the returned [`Drain`]: hold it until the launch fence
/// holds them instead.
pub(super) fn wait_draining(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<(impact::Preview, Drain), UpdateError> {
    wait_for(
        state,
        job,
        terminal,
        Opening::Review(DEFAULT_POLICY),
        CONFIRMATION_LIFETIME,
        DRAIN_LIMIT,
        start_drain,
        observe,
    )
}

/// Waits again for an approved review while the launch fence, which the
/// caller holds, already holds new work and the windows are prepared.
pub(super) fn wait_approved(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    reviewed: impact::Preview,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<impact::Preview, UpdateError> {
    wait_for(
        state,
        job,
        terminal,
        Opening::Approved(Box::new(reviewed)),
        CONFIRMATION_LIFETIME,
        // Prepared windows are frozen; never keep them so for longer.
        CONFIRMATION_LIFETIME,
        || None,
        observe,
    )
    .map(|(preview, _)| preview)
}

/// How long a confirmed update waits for input sent after the review to
/// reach a terminal's program before closing windows and preparing.
const INPUT_SETTLING_LIMIT: Duration = Duration::from_secs(30);

fn input_settling_limit() -> Duration {
    if crate::test_binary::is_test_binary() {
        Duration::from_secs(1)
    } else {
        INPUT_SETTLING_LIMIT
    }
}

/// Waits, cancellably and for at most [`INPUT_SETTLING_LIMIT`], while input
/// is the only thing holding up preparation. Returns a changed observation
/// to the caller, which still holds the original approval.
pub(super) fn wait_input_settled(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    reviewed: impact::Preview,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<impact::Preview, UpdateError> {
    wait_for(
        state,
        job,
        terminal,
        Opening::Settling(Box::new(reviewed)),
        input_settling_limit(),
        input_settling_limit(),
        || None,
        observe,
    )
    .map(|(preview, _)| preview)
}

/// Why an update was not installed when a carried terminal's input stayed
/// short of its program past [`INPUT_SETTLING_LIMIT`].
fn input_unsettled(preview: &impact::Preview) -> UpdateError {
    let terminals: Vec<_> = preview
        .waiting_for_idle()
        .into_iter()
        .filter(|waiting| waiting.terminal)
        .map(|waiting| waiting.name)
        .collect();
    let (whose, program) = match terminals.as_slice() {
        [] => ("a terminal".to_owned(), "the program in that terminal has"),
        [only] => (only.clone(), "the program in that terminal has"),
        many => (many.join(", "), "the programs in those terminals have"),
    };
    invalid(format!(
        "Update not installed: input sent to {whose} did not reach its program within {} seconds. Existing windows were kept open. Update again once {program} read its input.",
        INPUT_SETTLING_LIMIT.as_secs()
    ))
}

/// A confirmed update's hold on new turns in the conversations it waits
/// for. Dropping it lets them start again.
#[must_use = "dropping the drain lets held turns start"]
#[derive(Debug, Default)]
pub(super) struct Drain {
    /// Held for its lock, which ends with it.
    held: Option<crate::instance::UpdateDrain>,
}

impl Drain {
    /// Whether it holds new turns, rather than a wait that cannot.
    pub(super) fn holds(&self) -> bool {
        self.held.is_some()
    }
}

/// Holding new turns only shortens the wait. A worker that cannot hold them
/// waits as before, for every conversation to be idle at once.
fn start_drain() -> Option<crate::instance::UpdateDrain> {
    crate::instance::UpdateDrain::acquire()
        .inspect_err(|error| eprintln!("New turns cannot be held during this update: {error}"))
        .ok()
}

/// Keep cancellation open while observing the checkpoint. A refusal closes
/// admission under the same lease as preparation, after honoring any cancel
/// acknowledged during the observation.
pub(super) fn check_before_window_preparation(
    state: &Path,
    job: &mut UpdateJob,
    check: impl FnOnce() -> Result<(), UpdateError>,
) -> Result<(), UpdateError> {
    check_cancelled(state, job)?;
    if let Err(refusal) = check() {
        prepared(state, job)?;
        return Err(refusal);
    }
    check_cancelled(state, job)
}

/// Refuse a known checkpoint conflict before an app update freezes windows.
/// The census and preparation still validate the store; this read-only check
/// only advances the refusal when the checkpoint can already be observed.
pub(super) fn check_window_checkpoint(
    terminal: bool,
    preview: &impact::Preview,
) -> Result<(), UpdateError> {
    if terminal || !preview.replaces_daemon || preview.daemon.is_none() {
        return Ok(());
    }
    let retained = crate::upgrade::handoff::Store::observe_existing()
        .and_then(|store| store.map_or(Ok(false), |store| store.has_checkpoint()));
    if matches!(retained, Ok(true)) {
        return Err(invalid(
            crate::upgrade::recovery::EARLIER_CHECKPOINT_PRESENT,
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Approval {
    Required,
    Granted,
}

impl Approval {
    fn covering(confirmed: bool) -> Self {
        if confirmed {
            Self::Granted
        } else {
            Self::Required
        }
    }

    fn publication(self) -> (UpdatePhase, &'static str) {
        match self {
            Self::Required => (
                UpdatePhase::AwaitingConfirmation,
                "Verified update is ready for review",
            ),
            Self::Granted => (
                UpdatePhase::WaitingForIdle,
                "Waiting for the confirmed conversations to become idle",
            ),
        }
    }
}

struct Review {
    policy: impact::Policy,
    preview: impact::Preview,
    nonce: String,
    approval: Approval,
}

impl Review {
    fn new(policy: impact::Policy, preview: impact::Preview, approval: Approval) -> Self {
        Self {
            policy,
            preview,
            nonce: uuid::Uuid::new_v4().to_string(),
            approval,
        }
    }

    /// Once the person confirmed, the update holds new turns and goes on
    /// while what it reports stays [covered](impact::Preview::covers) by
    /// that answer, as every later step checks; until then, any change it
    /// does not [preserve](impact::Preview::preserves_consent) is asked again.
    fn observe(&mut self, current: impact::Preview) {
        let (kept, current) = match self.approval {
            Approval::Granted => {
                let current = self.preview.keeping_waits(current);
                (self.preview.covers(&current), current)
            }
            Approval::Required => (self.preview.preserves_consent(&current), current),
        };
        if kept {
            if self.policy == impact::Policy::WhenIdle
                && self
                    .preview
                    .daemon
                    .as_ref()
                    .zip(current.daemon.as_ref())
                    .is_some_and(|(before, after)| before.expands_interruption_warning(after))
            {
                self.nonce = uuid::Uuid::new_v4().to_string();
            }
            self.preview = self
                .preview
                .keeping_input_consent(current, self.approval == Approval::Granted);
        } else {
            *self = Self::new(self.policy, current, Approval::Required);
        }
    }

    fn can_finish_review(&self, preview: &impact::Preview) -> bool {
        self.approval == Approval::Granted
            && preview.daemon.as_ref().is_none_or(|daemon| {
                !daemon
                    .sessions
                    .iter()
                    .any(impact::SessionImpact::waits_for_work)
            })
    }
}

/// How an update first treats turns under way: it interrupts them, and they
/// resume after the update. The person can choose to wait for them instead.
pub const DEFAULT_POLICY: impact::Policy = impact::Policy::Interrupt;

/// What [`wait_for`] starts from: a new review under a policy, or a review
/// the person already approved.
enum Opening {
    Review(impact::Policy),
    Approved(Box<impact::Preview>),
    /// Approved and preparing to close windows. Only terminal input holds it.
    Settling(Box<impact::Preview>),
}

/// When an open review stops waiting. A review the person has yet to answer
/// expires after its lifetime; once confirmed, the wait for turns to finish
/// lasts up to its own limit from the confirmation.
struct Lifetime {
    deadline: Instant,
    expires_at_unix_ms: u64,
}

impl Lifetime {
    fn from_now(duration: Duration) -> Self {
        Self {
            deadline: Instant::now() + duration,
            expires_at_unix_ms: now_ms().saturating_add(duration.as_millis() as u64),
        }
    }
}

/// The waiting update's message: which turns it still waits for.
fn finishing_message(preview: &impact::Preview) -> String {
    preview
        .finishing_summary()
        .unwrap_or_else(|| "Waiting for the confirmed conversations to become idle".into())
}

/// Why a confirmed update was not installed when its turns kept running past
/// [`DRAIN_LIMIT`]: their names, and that nothing was interrupted.
fn drain_expired(preview: &impact::Preview, limit: Duration, held: bool) -> UpdateError {
    let finishing = preview
        .finishing_summary()
        .unwrap_or_else(|| "conversations still finishing their work".into());
    let minutes = limit.as_secs() / 60;
    let waited = if minutes.is_multiple_of(60) {
        let hours = minutes / 60;
        format!("{hours} hour{}", if hours == 1 { "" } else { "s" })
    } else {
        format!("{minutes} minutes")
    };
    // Updating again interrupts a turn, but not background tasks nothing
    // the update sends can stop: it can only wait for those again.
    let waits = || {
        preview.daemon.iter().flat_map(|daemon| {
            daemon
                .sessions
                .iter()
                .filter(|session| session.waits_for_work())
        })
    };
    let unstoppable =
        waits().any(|session| session.reason == impact::SessionCause::BackgroundUnstoppable);
    // Nothing the update does to a terminal settles its input.
    let waiting = preview.waiting_for_idle();
    let terminals = waiting.iter().filter(|wait| wait.terminal).count();
    let terminals_only = terminals > 0 && terminals == waiting.len();
    invalid(format!(
        "Update not installed after waiting {waited}; {finishing}. Nothing was interrupted{}. {}",
        if held {
            ", and work held for the update is sent now"
        } else {
            ""
        },
        if unstoppable {
            "Update again once the background tasks it waited for finish."
        } else if terminals_only && terminals == 1 {
            "Update again once the program in that terminal has read its input."
        } else if terminals_only {
            "Update again once the programs in those terminals have read their input."
        } else {
            "Update again to interrupt them, or once they finish."
        }
    ))
}

#[allow(clippy::too_many_arguments)]
fn wait_for(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    opening: Opening,
    lifetime: Duration,
    drain_limit: Duration,
    mut start_drain: impl FnMut() -> Option<crate::instance::UpdateDrain>,
    mut observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<(impact::Preview, Drain), UpdateError> {
    let initial_review = matches!(opening, Opening::Review(_));
    let approved_opening = matches!(opening, Opening::Approved(_));
    let settling = matches!(opening, Opening::Settling(_));
    let mut expiry = Lifetime::from_now(lifetime);
    let mut review = match opening {
        Opening::Approved(preview) | Opening::Settling(preview) => {
            let policy = preview
                .daemon
                .as_ref()
                .map_or(DEFAULT_POLICY, |daemon| daemon.policy);
            Review::new(policy, *preview, Approval::Granted)
        }
        Opening::Review(policy) => Review::new(policy, observe(policy)?, Approval::Required),
    };
    let mut handoff = None;
    let mut answered = None;
    let mut observed = None;
    let park_idle_guard = ParkIdleGuard::new(state, job.id.clone());
    // When `wait_approved` waits out settling terminal input after a confirmed
    // park-idle review, retain that exact approval across the wait.
    let mut park_idle_approved: Option<ParkIdleApproval> = if approved_opening {
        peek_park_idle_approval(state, &job.id)
            .filter(|approved| approved.covers_review(&review.preview))
    } else {
        None
    };
    // From the confirmation until the review returns or needs answering
    // again, the lock that holds new turns meanwhile.
    let mut draining: Option<Drain> = None;
    loop {
        // Confirming starts the drain; a review that needs answering again
        // ends it, and its own lifetime starts over.
        match (review.approval, draining.is_some()) {
            (Approval::Granted, false) => {
                draining = Some(Drain {
                    // Only a daemon that is replaced stops turns.
                    held: review
                        .preview
                        .replaces_daemon
                        .then(&mut start_drain)
                        .flatten(),
                });
                expiry = Lifetime::from_now(drain_limit);
            }
            (Approval::Required, true) => {
                draining = None;
                park_idle_approved = None;
                clear_park_idle_approval(state, &job.id);
                expiry = Lifetime::from_now(lifetime);
            }
            _ => {}
        }
        if Instant::now() >= expiry.deadline {
            clear_park_idle_approval(state, &job.id);
            if let Some(refused) = refused(&review.preview, true) {
                return Err(refused);
            }
            return Err(if settling {
                input_unsettled(&review.preview)
            } else if draining.is_some() {
                drain_expired(
                    &review.preview,
                    drain_limit,
                    draining.as_ref().is_some_and(Drain::holds),
                )
            } else {
                invalid("Update preview expired without installation; review the update again")
            });
        }
        {
            // A cancellation acknowledged for the previous preview must win
            // before refreshing its nonce, including while observe was busy.
            let _decisions = DecisionLease::acquire(state, &job.id)?;
            check_review_closed(state, job)?;
            let refreshed = if let Some(current) = observed.take() {
                let path = state.join(format!("{}.{}.decision", job.id, review.nonce));
                // An answer admitted while observing the source belongs to
                // the published review. Read it before replacing that review.
                if answered.as_ref() == Some(&path) || !path.try_exists()? {
                    if settling
                        && (!review.preview.preserves_consent(&current)
                            || !current
                                .daemon
                                .as_ref()
                                .is_some_and(impact::DaemonImpact::settling_terminal_input))
                    {
                        park_idle_guard.preserve();
                        return Ok((current, draining.unwrap_or_default()));
                    }
                    review.observe(current);
                    if park_idle_approved
                        .as_ref()
                        .is_some_and(|approved| !approved.covers_review(&review.preview))
                    {
                        park_idle_approved = None;
                        clear_park_idle_approval(state, &job.id);
                        review = Review::new(review.policy, review.preview, Approval::Required);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if initial_review {
                check_window_checkpoint(terminal, &review.preview)?;
            }
            if refreshed && review.can_finish_review(&review.preview) {
                if let Some(approved) = park_idle_approved.take() {
                    if approved.covers_review(&review.preview) {
                        store_park_idle_approval(state, &job.id, approved);
                        park_idle_guard.preserve();
                        return Ok((review.preview, draining.unwrap_or_default()));
                    }
                    clear_park_idle_approval(state, &job.id);
                }
                if !terminal && let Some(refused) = refused(&review.preview, false) {
                    return Err(refused);
                }
                // Keep the published nonce cancellable until prepare.
                return Ok((review.preview, draining.unwrap_or_default()));
            }
            // A window's review of blocked work says where it can be stopped.
            // The job's request never changes, so it is read at most once.
            let terminal_command = if !terminal
                && review
                    .preview
                    .daemon
                    .as_ref()
                    .is_some_and(impact::DaemonImpact::blocked)
            {
                if handoff.is_none() {
                    handoff = Some(floor::terminal_command(state, job)?);
                }
                handoff.clone()
            } else {
                None
            };
            let confirmation = Confirmation {
                stop: None,
                terminal_command,
                nonce: review.nonce.clone(),
                preview: review.preview.clone(),
                expires_at_unix_ms: expiry.expires_at_unix_ms,
            };
            let (phase, message) = review.approval.publication();
            let message = match review.approval {
                Approval::Granted => finishing_message(&review.preview),
                Approval::Required => message.to_owned(),
            };
            publish_review(state, job, confirmation, phase, |_| Ok(message))?;
            release_answer(&mut answered)?;
        }
        check_review_closed(state, job)?;
        let path = state.join(format!("{}.{}.decision", job.id, review.nonce));
        match read_private(&path, SMALL_ASSET_LIMIT) {
            Ok(bytes) => {
                let decision: Decision = serde_json::from_slice(&bytes)?;
                if decision.job != job.id || decision.nonce != review.nonce {
                    return Err(invalid(
                        "update decision does not match the current preview",
                    ));
                }
                let park_idle_match = match &decision.choice {
                    Choice::StopListed { items_digest } if !settling => {
                        ParkIdleApproval::from_preview(&review.preview, items_digest)
                    }
                    _ => None,
                };
                if matches!(decision.choice, Choice::StopListed { .. }) && park_idle_match.is_none()
                {
                    fs::remove_file(path)?;
                } else {
                    answered = Some(path);
                }
                match decision.choice {
                    Choice::Cancel => {
                        clear_park_idle_approval(state, &job.id);
                        return Err(closed(&review.preview));
                    }
                    _ if settling => (),
                    Choice::Confirm => {
                        // A window cannot confirm stopping blocked work:
                        // refuse now rather than wait on idle sessions first.
                        if !terminal && let Some(refused) = refused(&review.preview, false) {
                            return Err(refused);
                        }
                        review.approval = Approval::Granted;
                        // Hold new turns from now, not after the next look.
                        continue;
                    }
                    Choice::StopListed { .. } => {
                        if let Some(approved) = park_idle_match {
                            park_idle_approved = Some(approved);
                            review.approval = Approval::Granted;
                            // Hold new turns from now, not after the next look.
                            continue;
                        }
                    }
                    Choice::Policy(next) => {
                        park_idle_approved = None;
                        clear_park_idle_approval(state, &job.id);
                        let current = observe(next)?;
                        // Only a terminal can confirm the service stop
                        // this choice advances to.
                        let approval = Approval::covering(
                            terminal
                                && policy_choice_approves_service_floor(
                                    &review.preview,
                                    &current,
                                    next,
                                ),
                        );
                        let current = if approval == Approval::Granted {
                            review.preview.keeping_input_consent(current, true)
                        } else {
                            current
                        };
                        review = Review::new(next, current, approval);
                        continue;
                    }
                    Choice::InterruptNow => {
                        park_idle_approved = None;
                        clear_park_idle_approval(state, &job.id);
                        let policy = impact::Policy::Interrupt;
                        let current = observe(policy)?;
                        let approval = Approval::covering(interruption_preserves_review(
                            &review.preview,
                            &current,
                        ));
                        let current = if approval == Approval::Granted {
                            review.preview.keeping_input_consent(current, true)
                        } else {
                            current
                        };
                        review = Review::new(policy, current, approval);
                        continue;
                    }
                }
            }
            Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let current = observe(review.policy)?;
        if !review.can_finish_review(&current) {
            thread::sleep(decision_poll());
        }
        observed = Some(current);
    }
}

// The decision file keeps its slot occupied while a slow source observation
// runs. Release it under the decision lease only after a new phase or nonce is
// visible, so another open prompt cannot answer the old review in that gap.
fn release_answer(answered: &mut Option<PathBuf>) -> io::Result<()> {
    if let Some(path) = answered.take() {
        fs::remove_file(path)?;
    }
    Ok(())
}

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

/// Choosing interruption advances a service-wide floor to its exact typed
/// stop list. That next confirmation covers every affected owner. Other
/// updates retain the ordinary renewed review of interruption scope.
fn policy_choice_approves_service_floor(
    previous: &impact::Preview,
    current: &impact::Preview,
    next: impact::Policy,
) -> bool {
    let (Some(before), Some(after)) = (&previous.daemon, &current.daemon) else {
        return false;
    };
    if next != impact::Policy::Interrupt
        || before.policy != impact::Policy::WhenIdle
        || !floor::needs_service_stop(before)
        || !floor::needs_service_stop(after)
    {
        return false;
    }
    interruption_preserves_review(previous, current)
}

/// `i` is consent to interrupt these exact owners. A changed candidate,
/// allocation or background-work census must return to human review.
fn interruption_preserves_review(previous: &impact::Preview, current: &impact::Preview) -> bool {
    let (Some(before), Some(after)) = (&previous.daemon, &current.daemon) else {
        return false;
    };
    if before.policy != impact::Policy::WhenIdle
        || after.policy != impact::Policy::Interrupt
        || before.capability.background_identity != after.capability.background_identity
        || before.capability.background_subagents != after.capability.background_subagents
    {
        return false;
    }
    let mut approved = previous.clone();
    // A typed service stop still reviews every affected background task next.
    // Ordinary `i` may approve only work already displayed in its review.
    let typed_stop = floor::needs_service_stop(before) && floor::needs_service_stop(after);
    let daemon = approved.daemon.as_mut().unwrap();
    daemon.policy = impact::Policy::Interrupt;
    for session in &mut daemon.sessions {
        if session.disposition == impact::Disposition::WaitsForIdle {
            let Some(interrupted) = after.sessions.iter().find(|item| {
                item.kind == session.kind
                    && item.id == session.id
                    && item.identity == session.identity
                    && match item.disposition {
                        // A wait for input or message delivery did not show an
                        // interruptible turn. A turn now requires review.
                        impact::Disposition::Interrupted => {
                            session.wait_reason() == Some(impact::WaitReason::FinishingTurn)
                        }
                        impact::Disposition::Resumes | impact::Disposition::Continues => true,
                        // A conversation still receiving queued messages
                        // keeps waiting under either policy; interrupting
                        // would not deliver them. A typed service stop must
                        // name what it stops, so it reviews this again.
                        impact::Disposition::WaitsForIdle => !typed_stop,
                        impact::Disposition::ResumePicker | impact::Disposition::Blocked => false,
                    }
            }) else {
                return false;
            };
            session.disposition = interrupted.disposition;
            if typed_stop {
                session.interrupted_subagents = interrupted.interrupted_subagents.clone();
            }
        }
    }
    approved.preserves_consent(current)
}

#[derive(Debug)]
pub(super) struct ApprovedStop {
    pub(super) preview: impact::Preview,
    pub(super) list: floor_display::StopList,
    pub(super) renewed: bool,
}

/// Destructive consent is separate from the ordinary review, and bound to the
/// source proof, candidate and exact displayed items. A refreshed capability
/// alone is harmless; a different process or command needs another typed word.
/// If the refreshed inventory no longer needs a stop, return to ordinary review.
pub(super) fn wait_stop(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    mut observe: impl FnMut() -> Result<(impact::Preview, Option<floor_display::StopList>), UpdateError>,
) -> Result<Option<ApprovedStop>, UpdateError> {
    let deadline = Instant::now() + CONFIRMATION_LIFETIME;
    let expires = now_ms().saturating_add(CONFIRMATION_LIFETIME.as_millis() as u64);
    check_review_closed(state, job)?;
    let (mut preview, initial_list) = observe()?;
    check_review_closed(state, job)?;
    let Some(mut list) = initial_list else {
        clear_park_idle_approval(state, &job.id);
        return Ok(None);
    };
    if let Some(approved) = take_park_idle_approval(state, &job.id)
        && approved.authorizes_stop(&preview, &list)
    {
        return Ok(Some(ApprovedStop {
            preview,
            list,
            renewed: false,
        }));
    }
    if !terminal {
        return Err(invalid(format!(
            "{} Details: {}",
            floor::terminal_confirmation(state, job)?,
            list.render_preview()
        )));
    }
    let mut nonce = uuid::Uuid::new_v4().to_string();
    let mut answered = None;
    let mut renewed = false;
    loop {
        if Instant::now() >= deadline {
            return Err(invalid(
                "Stop confirmation expired; nothing further was stopped",
            ));
        }
        {
            // A cancellation accepted for the old nonce must win before a
            // changed inventory can publish its replacement.
            let _decisions = DecisionLease::acquire(state, &job.id)?;
            check_review_closed(state, job)?;
            let confirmation = Confirmation {
                nonce: nonce.clone(),
                preview: preview.clone(),
                stop: Some(list.clone()),
                terminal_command: None,
                expires_at_unix_ms: expires,
            };
            publish_review(
                state,
                job,
                confirmation,
                UpdatePhase::AwaitingConfirmation,
                |job| {
                    Ok(format!(
                        "{}\n{}",
                        list.render_preview(),
                        floor::terminal_confirmation(state, job)?
                    ))
                },
            )?;
            release_answer(&mut answered)?;
        }
        check_review_closed(state, job)?;
        let path = state.join(format!("{}.{}.decision", job.id, nonce));
        let approved = match read_private(&path, SMALL_ASSET_LIMIT) {
            Ok(bytes) => {
                let decision: Decision = serde_json::from_slice(&bytes)?;
                if decision.job != job.id || decision.nonce != nonce {
                    return Err(invalid("Stop decision does not match the current list"));
                }
                match decision.choice {
                    Choice::Cancel => return Err(closed(&preview)),
                    Choice::StopListed { items_digest } if items_digest == list.digest() => {
                        answered = Some(path);
                        true
                    }
                    _ => {
                        fs::remove_file(&path)?;
                        false
                    }
                }
            }
            Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let (current, current_list) = observe()?;
        check_review_closed(state, job)?;
        let Some(current_list) = current_list else {
            return Ok(None);
        };
        let unchanged =
            preview.preserves_stop_consent(&current) && list.digest() == current_list.digest();
        if unchanged && approved {
            // Keep this nonce cancellable through snapshot capture and the
            // final inventory checks. Only prepared() closes admission.
            return Ok(Some(ApprovedStop {
                preview: current,
                list: current_list,
                renewed,
            }));
        }
        if !unchanged {
            renewed = true;
            nonce = uuid::Uuid::new_v4().to_string();
        }
        preview = current;
        list = current_list;
        thread::sleep(decision_poll());
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A review that waits for idle, open for `lifetime` before and after
    /// it is confirmed, holding no turns.
    fn wait_within(
        state: &Path,
        job: &mut UpdateJob,
        lifetime: Duration,
        observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
    ) -> Result<impact::Preview, UpdateError> {
        wait_for(
            state,
            job,
            false,
            Opening::Review(impact::Policy::WhenIdle),
            lifetime,
            lifetime,
            || None,
            observe,
        )
        .map(|(preview, _)| preview)
    }

    fn job(directory: &Path) -> UpdateJob {
        let job = UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "9.8.7".into(),
            phase: UpdatePhase::Verifying,
            message: String::new(),
            log_path: directory.join("worker.log"),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let request = private_create(&directory.join(format!("{}.request", job.id))).unwrap();
        serde_json::to_writer(
            request,
            &UpdateRequest::InstalledFromTerminal {
                root: "/fake".into(),
                window_owner_bin: None,
            },
        )
        .unwrap();
        job
    }

    fn preview(changed: bool) -> impact::Preview {
        impact::Preview {
            from_version: String::new(),
            windows: 0,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
            editors: Vec::new(),
            candidate: impact::Candidate {
                version: "9.8.7".into(),
                protocol: 32,
                digest: if changed { "new" } else { "original" }.into(),
            },
            replaces_daemon: false,
            daemon: None,
        }
    }

    #[test]
    fn a_quiet_wait_does_not_publish_until_the_review_changes() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        let mut job = job(state);
        let mut review = Confirmation {
            nonce: "confirmed".into(),
            preview: working_preview(),
            stop: None,
            terminal_command: None,
            expires_at_unix_ms: 50,
        };
        let phase = UpdatePhase::WaitingForIdle;
        publish_review(state, &mut job, review.clone(), phase.clone(), |_| {
            Ok("Waiting".into())
        })
        .unwrap();
        let capability = &mut review.preview.daemon.as_mut().unwrap().capability;
        capability.token = "renewed".into();
        capability.expires_at_unix_ms -= 1;
        publish_review(state, &mut job, review.clone(), phase.clone(), |_| {
            panic!("a renewed capability must not republish a quiet review")
        })
        .unwrap();
        review.preview.daemon.as_mut().unwrap().sessions.clear();
        publish_review(state, &mut job, review.clone(), phase, |_| {
            Ok("Waiting".into())
        })
        .unwrap();
        let current = published(state, None);
        assert_eq!(current.confirmation, Some(review));
    }

    #[test]
    fn approval_survives_idle_progress_and_expires_when_the_scope_changes() {
        let mut idle = working_preview();
        let mut review = Review::new(impact::Policy::WhenIdle, idle.clone(), Approval::Granted);
        let nonce = review.nonce.clone();
        assert!(!review.can_finish_review(&review.preview));

        idle.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
        review.observe(idle);
        assert!(review.can_finish_review(&review.preview));
        assert_eq!(review.nonce, nonce);

        review.observe(preview(true));
        assert!(!review.can_finish_review(&review.preview));
        assert_ne!(review.nonce, nonce);
        assert_eq!(
            review.approval.publication().0,
            UpdatePhase::AwaitingConfirmation
        );
    }

    /// While a confirmed interruption waits for other conversations, the turn
    /// it stops may start background tasks or end and leave some behind.
    /// Both are what the person agreed to stop or wait for, so the update
    /// goes on rather than asking again or letting the review expire; an
    /// unanswered review of the same change is asked again.
    #[test]
    fn a_confirmed_interruption_keeps_its_approval_through_background_changes() {
        let mut reviewed = working_preview();
        let daemon = reviewed.daemon.as_mut().unwrap();
        daemon.policy = impact::Policy::Interrupt;
        daemon.sessions[0].disposition = impact::Disposition::Interrupted;
        let mut spawned = reviewed.clone();
        spawned.daemon.as_mut().unwrap().sessions[0]
            .interrupted_subagents
            .push("Started after the review".into());
        let mut left = reviewed.clone();
        let session = &mut left.daemon.as_mut().unwrap().sessions[0];
        session.disposition = impact::Disposition::WaitsForIdle;
        session.reason = impact::SessionCause::BackgroundUnstoppable;
        for current in [spawned, left] {
            for approval in [Approval::Granted, Approval::Required] {
                let mut review = Review::new(impact::Policy::Interrupt, reviewed.clone(), approval);
                let nonce = review.nonce.clone();
                review.observe(current.clone());
                assert_eq!(review.approval, approval);
                assert_eq!(review.nonce == nonce, approval == Approval::Granted);
                assert_eq!(review.preview, current);
            }
        }
    }

    /// A confirmed wait for background tasks nothing the update sends
    /// stops stays a wait when a turn starts that could take them along:
    /// the person was told they keep running. Once they end, the update
    /// goes on to interrupt the turn, without asking again.
    #[test]
    fn a_confirmed_wait_for_background_tasks_outlasts_a_turn_that_could_take_them() {
        let mut reviewed = working_preview();
        let daemon = reviewed.daemon.as_mut().unwrap();
        daemon.policy = impact::Policy::Interrupt;
        daemon.sessions[0].reason = impact::SessionCause::BackgroundUnstoppable;
        let mut review = Review::new(
            impact::Policy::Interrupt,
            reviewed.clone(),
            Approval::Granted,
        );
        let nonce = review.nonce.clone();
        let mut taken = reviewed.clone();
        let session = &mut taken.daemon.as_mut().unwrap().sessions[0];
        session.disposition = impact::Disposition::Interrupted;
        session.interrupted_subagents = vec!["toolu_1".into()];
        review.observe(taken.clone());
        assert_eq!(review.approval, Approval::Granted);
        assert_eq!(review.nonce, nonce);
        assert_eq!(review.preview, reviewed);
        assert!(!review.can_finish_review(&review.preview));
        let mut ended = taken;
        ended.daemon.as_mut().unwrap().sessions[0]
            .interrupted_subagents
            .clear();
        review.observe(ended.clone());
        assert_eq!(review.approval, Approval::Granted);
        assert_eq!(review.preview, ended);
        assert!(review.can_finish_review(&review.preview));
        // Nothing else lets an interruption take the tasks waited for.
        let daemon = reviewed.daemon.as_ref().unwrap();
        let mut stopped = daemon.clone();
        stopped.sessions[0].disposition = impact::Disposition::Interrupted;
        stopped.sessions[0].interrupted_subagents = vec!["toolu_1".into()];
        assert!(!daemon.covers(&stopped));
    }

    #[test]
    fn a_new_interruption_warning_renews_the_nonce_and_keeps_the_idle_approval() {
        let mut current = working_preview();
        let mut review = Review::new(impact::Policy::WhenIdle, current.clone(), Approval::Granted);
        for queued_prompts in [
            impact::QueuedPrompts::Continues,
            impact::QueuedPrompts::ContinuesWithQueue,
            impact::QueuedPrompts::None,
            impact::QueuedPrompts::Kept,
            impact::QueuedPrompts::Withdrawable,
        ] {
            let before = review.nonce.clone();
            current.daemon.as_mut().unwrap().sessions[0].reason =
                impact::SessionCause::AgentRunUnconfirmed { queued_prompts };
            review.observe(current.clone());
            assert_ne!(review.nonce, before);
            assert_eq!(review.approval.publication().0, UpdatePhase::WaitingForIdle);
        }
        let warned = review.nonce.clone();
        current.daemon.as_mut().unwrap().sessions[0].reason =
            impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: impact::QueuedPrompts::None,
            };
        review.observe(current);
        assert_eq!(review.nonce, warned);
    }

    fn published(directory: &Path, previous: Option<&str>) -> UpdateJob {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(bytes) = fs::read(directory.join("status.json"))
                && let Ok(job) = serde_json::from_slice::<UpdateJob>(&bytes)
                && job
                    .confirmation
                    .as_ref()
                    .is_some_and(|confirmation| Some(confirmation.nonce.as_str()) != previous)
            {
                return job;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not publish confirmation"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn working_preview() -> impact::Preview {
        let mut preview = preview(false);
        preview.daemon = Some(impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: crate::model::HostSessionProof {
                    host_session_id: crate::model::HostSessionId::new("console-update"),
                    boot_id: crate::model::BootId::new("console-update"),
                    host_incarnation: crate::model::HostIncarnation::new("console-update"),
                },
                token: "review".into(),
                inventory_generation: 1,
                live_terminals: 1,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            policy: impact::Policy::WhenIdle,
            blockers: Vec::new(),
            sessions: vec![impact::SessionImpact {
                id: crate::model::TerminalId::new(),
                kind: impact::SessionKind::NativeChat,
                title: "Working agent".into(),
                identity: "exact accepted turn".into(),
                disposition: impact::Disposition::WaitsForIdle,
                reason: "Finishing its turn".into(),
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            }],
        });
        preview
    }

    #[test]
    fn an_expired_drain_names_the_turns_and_whether_it_held_work() {
        let message = |held| drain_expired(&working_preview(), DRAIN_LIMIT, held).to_string();
        let held = message(true);
        assert!(
            held.contains(
                "Update not installed after waiting 2 hours; 1 conversation still finishing: Working agent. Nothing was interrupted, and work held for the update is sent now."
            ),
            "{held}"
        );
        let unheld = message(false);
        assert!(
            unheld.contains("Nothing was interrupted. Update again to interrupt them"),
            "a wait that held nothing does not claim to send held work: {unheld}"
        );
        let mut waits = working_preview();
        waits.daemon.as_mut().unwrap().sessions[0].reason =
            impact::SessionCause::BackgroundUnstoppable;
        let unstoppable = drain_expired(&waits, DRAIN_LIMIT, false).to_string();
        assert!(
            unstoppable.contains("Update again once the background tasks it waited for finish")
                && !unstoppable.contains("to interrupt them"),
            "{unstoppable}"
        );
    }

    #[test]
    fn terminal_follows_the_same_interrupt_decision_from_either_surface() {
        struct Terminal {
            state: PathBuf,
            output: Vec<u8>,
            reads: usize,
            answered_in_app: bool,
            deadline: Instant,
        }
        impl Write for Terminal {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.output.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl TerminalReview for Terminal {
            fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
                Ok(Some(serde_json::from_slice(&fs::read(
                    self.state.join("status.json"),
                )?)?))
            }
            fn decide(
                &mut self,
                job: &str,
                nonce: &str,
                choice: Choice,
            ) -> Result<(), UpdateError> {
                assert!(
                    !self.answered_in_app,
                    "the CLI must follow the app's answer"
                );
                decide_at_from(&self.state, job, nonce, choice, DecisionSource::Prompt)
            }
            fn cancel(&mut self, job: &str) -> Result<bool, UpdateError> {
                assert!(
                    !self.answered_in_app,
                    "the CLI must not cancel the app's answer"
                );
                cancel_at(&self.state, job)
            }
            fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
                self.reads += 1;
                let text = if self.reads == 1 { "i\n" } else { "n\n" };
                answer.push_str(text);
                Ok(text.len())
            }
            fn read_review_line(
                &mut self,
                answer: &mut String,
                shown: &UpdateJob,
                _deadline: Instant,
            ) -> io::Result<usize> {
                if !self.answered_in_app {
                    return self.read_line(answer);
                }
                self.reads += 1;
                assert_eq!(
                    self.reads, 1,
                    "the CLI should keep following without another prompt"
                );
                decide_at(
                    &self.state,
                    &shown.id,
                    &shown.active_confirmation().unwrap().nonce,
                    Choice::InterruptNow,
                )
                .unwrap();
                loop {
                    if !same_terminal_prompt(shown, &self.status().unwrap().unwrap()) {
                        return Err(io::Error::other(PromptChanged));
                    }
                    self.pause(self.deadline);
                }
            }
            fn is_terminal(&self) -> bool {
                true
            }
            fn interrupted(&self) -> bool {
                false
            }
            fn pause(&mut self, _deadline: Instant) {
                assert!(Instant::now() < self.deadline, "terminal update stalled");
                thread::sleep(Duration::from_millis(10));
            }
        }
        for answered_in_app in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            let initial = working_preview();
            let worker = thread::spawn(move || {
                let mut job = job(&path);
                let outcome = wait(&path, &mut job, true, |policy| {
                    Ok(if policy == impact::Policy::Interrupt {
                        super::super::review::interruption_review(&initial)
                    } else {
                        initial.clone()
                    })
                });
                job.phase = if outcome.is_ok() {
                    UpdatePhase::Complete
                } else {
                    UpdatePhase::Failed
                };
                job.confirmation = None;
                job.message = "fixture finished".into();
                write_job(&path, &job).unwrap();
                outcome
            });
            let initial = published(directory.path(), None);
            let mut terminal = Terminal {
                state: directory.path().to_owned(),
                output: Vec::new(),
                reads: 0,
                answered_in_app,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            let outcome =
                drive_terminal_review_with(initial, false, impact::Policy::WhenIdle, &mut terminal);
            let worker_outcome = worker.join().unwrap();
            outcome.unwrap();
            worker_outcome.unwrap();
            let output = String::from_utf8(terminal.output).unwrap();
            assert_eq!(terminal.reads, 1, "{output}");
            assert_eq!(output.matches("Update cagents ").count(), 1, "{output}");
            assert!(!output.contains("Update now?"), "{output}");
        }
    }

    #[test]
    fn an_answer_stays_claimed_while_the_worker_checks_its_effect() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        let (checking, checked) = std::sync::mpsc::sync_channel(1);
        let (resume, resumed) = std::sync::mpsc::sync_channel(1);
        thread::scope(|workers| {
            let worker = workers.spawn(move || {
                let mut job = job(state);
                let initial = working_preview();
                let mut barrier = Some((checking, resumed));
                wait(state, &mut job, true, |policy| {
                    if policy == impact::Policy::Interrupt {
                        if let Some((checking, resumed)) = barrier.take() {
                            checking.send(()).unwrap();
                            resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        Ok(super::super::review::interruption_review(&initial))
                    } else {
                        Ok(initial.clone())
                    }
                })
            });
            let shown = published(state, None);
            let nonce = &shown.active_confirmation().unwrap().nonce;
            decide_at(state, &shown.id, nonce, Choice::InterruptNow).unwrap();
            checked.recv_timeout(Duration::from_secs(5)).unwrap();
            let late_answer = decide_at_from(
                state,
                &shown.id,
                nonce,
                Choice::Cancel,
                DecisionSource::Prompt,
            );
            resume.send(()).unwrap();
            assert!(matches!(
                late_answer,
                Err(UpdateError::DecisionAlreadySubmitted)
            ));
            worker.join().unwrap().unwrap();
        });
    }

    /// A renewal the confirmed review still covers, such as a briefly
    /// changed queue that settled back, carries the person's answer; a
    /// changed owner asks again.
    #[test]
    fn a_stale_confirmation_carries_only_to_a_review_it_still_covers() {
        struct Terminal {
            job: UpdateJob,
            output: Vec<u8>,
            reads: usize,
            decisions: Vec<String>,
            changed_owner: bool,
        }
        impl Write for Terminal {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.output.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl TerminalReview for Terminal {
            fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
                Ok(Some(self.job.clone()))
            }
            fn decide(&mut self, _: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
                assert!(matches!(choice, Choice::Confirm));
                self.decisions.push(nonce.into());
                if self.decisions.len() == 1 {
                    let confirmation = self.job.confirmation.as_mut().unwrap();
                    confirmation.nonce = "renewed".into();
                    let daemon = confirmation.preview.daemon.as_mut().unwrap();
                    daemon.capability.token = "renewed capability".into();
                    if self.changed_owner {
                        daemon.sessions[0].identity = "a replacement owner".into();
                    }
                    return Err(invalid("the update preview changed"));
                }
                self.job.phase = UpdatePhase::Complete;
                self.job.confirmation = None;
                Ok(())
            }
            fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
                panic!("a stale review must reload without cancellation")
            }
            fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
                self.reads += 1;
                answer.push('\n');
                Ok(1)
            }
            fn is_terminal(&self) -> bool {
                true
            }
            fn interrupted(&self) -> bool {
                false
            }
            fn pause(&mut self, _deadline: Instant) {}
        }
        for changed_owner in [false, true] {
            let mut preview = working_preview();
            preview.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
            let job = UpdateJob {
                id: "stale-confirmation".into(),
                version: "9.8.7".into(),
                phase: UpdatePhase::AwaitingConfirmation,
                message: String::new(),
                log_path: "/fake/update.log".into(),
                confirmation: Some(Confirmation {
                    nonce: "first".into(),
                    stop: None,
                    terminal_command: None,
                    preview,
                    expires_at_unix_ms: u64::MAX,
                }),
                refusal: None,
                in_flight: Vec::new(),
                recorded_by: None,
            };
            let mut terminal = Terminal {
                job: job.clone(),
                output: Vec::new(),
                reads: 0,
                decisions: Vec::new(),
                changed_owner,
            };
            drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal)
                .unwrap();
            let output = String::from_utf8(terminal.output).unwrap();
            assert_eq!(terminal.decisions, ["first", "renewed"], "{output}");
            assert_eq!(
                terminal.reads,
                if changed_owner { 2 } else { 1 },
                "{output}"
            );
            assert_eq!(
                output.contains("Update review changed:"),
                changed_owner,
                "{output}"
            );
        }
    }

    #[test]
    fn stale_terminal_i_renews_only_the_work_that_changed_before_submission() {
        struct Terminal {
            job: UpdateJob,
            output: Vec<u8>,
            reads: usize,
            decisions: usize,
        }
        impl Write for Terminal {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.output.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl TerminalReview for Terminal {
            fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
                Ok(Some(self.job.clone()))
            }
            fn decide(&mut self, _: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
                assert!(matches!(choice, Choice::InterruptNow));
                self.decisions += 1;
                if self.decisions == 1 {
                    assert_eq!(nonce, "first");
                    let confirmation = self.job.confirmation.as_mut().unwrap();
                    confirmation.nonce = "changed".into();
                    confirmation.preview.daemon.as_mut().unwrap().sessions[0].identity =
                        "another accepted turn".into();
                    return Err(invalid("the update preview changed"));
                }
                assert_eq!(self.decisions, 2);
                assert_eq!(nonce, "changed");
                self.job.phase = UpdatePhase::Complete;
                self.job.confirmation = None;
                Ok(())
            }
            fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
                panic!("a stale review must reload without cancellation")
            }
            fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
                self.reads += 1;
                assert!(
                    self.reads <= 2,
                    "a changed list needs only one renewed choice"
                );
                answer.push_str("i\n");
                Ok(2)
            }
            fn is_terminal(&self) -> bool {
                true
            }
            fn interrupted(&self) -> bool {
                false
            }
            fn pause(&mut self, _deadline: Instant) {}
        }
        let mut preview = working_preview();
        let daemon = preview.daemon.as_mut().unwrap();
        daemon.sessions[0].title = "Changed working agent".into();
        let mut unchanged = daemon.sessions[0].clone();
        unchanged.id = crate::model::TerminalId::new();
        unchanged.title = "Unchanged working agent".into();
        daemon.sessions.push(unchanged);
        let job = UpdateJob {
            id: "stale-interrupt".into(),
            version: "9.8.7".into(),
            phase: UpdatePhase::AwaitingConfirmation,
            message: String::new(),
            log_path: "/fake/update.log".into(),
            confirmation: Some(Confirmation {
                nonce: "first".into(),
                stop: None,
                terminal_command: None,
                preview,
                expires_at_unix_ms: u64::MAX,
            }),
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let mut terminal = Terminal {
            job: job.clone(),
            output: Vec::new(),
            reads: 0,
            decisions: 0,
        };
        drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal).unwrap();
        let output = String::from_utf8(terminal.output).unwrap();
        assert_eq!(terminal.reads, 2, "{output}");
        assert_eq!(output.matches("Update cagents ").count(), 1, "{output}");
        assert_eq!(
            output.matches("Update review changed:").count(),
            1,
            "{output}"
        );
        assert_eq!(
            output.matches("Changed working agent").count(),
            2,
            "{output}"
        );
        assert_eq!(
            output.matches("Unchanged working agent").count(),
            1,
            "{output}"
        );
        assert!(!output.contains("Update now?"), "{output}");
    }

    #[test]
    fn interrupt_now_approves_the_same_work_without_a_second_decision() {
        let directory = tempfile::tempdir().unwrap();
        let initial = working_preview();
        let path = directory.path().to_owned();
        let (finished, result) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let outcome = wait(&path, &mut job, true, |policy| {
                let mut current = initial.clone();
                if policy == impact::Policy::Interrupt {
                    current = super::super::review::interruption_review(&current);
                }
                Ok(current)
            });
            finished.send(outcome).unwrap();
        });
        let current = published(directory.path(), None);
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::InterruptNow,
        )
        .unwrap();
        let completed = result.recv_timeout(Duration::from_secs(5));
        if completed.is_err() {
            let latest = published(directory.path(), None);
            publish_decision(
                directory.path(),
                &latest.id,
                &latest.confirmation.as_ref().unwrap().nonce,
                Choice::Cancel,
            )
            .unwrap();
        }
        worker.join().unwrap();
        let completed = completed
            .expect("i must finish without a second confirmation")
            .unwrap();
        assert_eq!(completed.daemon.unwrap().policy, impact::Policy::Interrupt);
    }

    #[test]
    fn update_now_racing_an_expanded_warning_reviews_it_before_interrupting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let (observing, entered) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let previous = working_preview();
            let mut current = previous.clone();
            current.daemon.as_mut().unwrap().sessions[0].reason =
                impact::SessionCause::AgentRunUnconfirmed {
                    queued_prompts: impact::QueuedPrompts::Withdrawable,
                };
            let mut first = true;
            wait_approved(&path, &mut job(&path), false, previous, |policy| {
                if std::mem::take(&mut first) {
                    observing.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                Ok(match policy {
                    impact::Policy::WhenIdle => current.clone(),
                    impact::Policy::Interrupt => {
                        super::super::review::interruption_review(&current)
                    }
                })
            })
        });
        let waiting = published(directory.path(), None);
        assert_eq!(waiting.phase, UpdatePhase::WaitingForIdle);
        let nonce = waiting.confirmation.unwrap().nonce;
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        decide_at(directory.path(), &waiting.id, &nonce, Choice::InterruptNow).unwrap();
        release.send(()).unwrap();

        let renewed = published(directory.path(), Some(&nonce));
        let confirmation = renewed.confirmation.unwrap();
        decide_at(
            directory.path(),
            &renewed.id,
            &confirmation.nonce,
            Choice::Cancel,
        )
        .unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
        assert_eq!(renewed.phase, UpdatePhase::AwaitingConfirmation);
        let daemon = confirmation.preview.daemon.unwrap();
        assert_eq!(daemon.policy, impact::Policy::Interrupt);
        assert!(daemon.sessions[0].review().warns_about_agent_run);
    }

    #[test]
    fn i_approves_already_displayed_background_work_but_not_a_replacement_child() {
        let mut previous = working_preview();
        let daemon = previous.daemon.as_mut().unwrap();
        daemon.capability.background_subagents = 1;
        daemon.capability.background_identity = "displayed task census".into();
        daemon.sessions[0]
            .interrupted_subagents
            .push("displayed child".into());
        let mut current = super::super::review::interruption_review(&previous);
        assert!(interruption_preserves_review(&previous, &current));
        current.daemon.as_mut().unwrap().sessions[0].interrupted_subagents =
            vec!["different child".into()];
        assert!(!interruption_preserves_review(&previous, &current));
    }

    #[test]
    fn interrupt_now_requires_new_review_for_changed_work_but_policy_alone_is_not_consent() {
        let previous = working_preview();
        let current = super::super::review::interruption_review(&previous);
        assert!(interruption_preserves_review(&previous, &current));
        assert!(!policy_choice_approves_service_floor(
            &previous,
            &current,
            impact::Policy::Interrupt
        ));
        for change in ["candidate", "owner", "agent", "background", "unseen child"] {
            let mut changed = current.clone();
            match change {
                "candidate" => changed.candidate.digest.push_str(" changed"),
                "owner" => changed.daemon.as_mut().unwrap().sessions[0]
                    .identity
                    .push_str(" changed"),
                "agent" => {
                    changed.daemon.as_mut().unwrap().sessions[0].id =
                        crate::model::TerminalId::new()
                }
                "unseen child" => changed.daemon.as_mut().unwrap().sessions[0]
                    .interrupted_subagents
                    .push("existing but undisclosed child".into()),
                "background" => changed
                    .daemon
                    .as_mut()
                    .unwrap()
                    .capability
                    .background_identity
                    .push_str(" new child"),
                _ => unreachable!(),
            }
            assert!(
                !interruption_preserves_review(&previous, &changed),
                "{change}"
            );
        }
        let mut idle = current;
        idle.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
        assert!(
            interruption_preserves_review(&previous, &idle),
            "finished work needs no interruption"
        );
        let mut queued = idle.clone();
        queued.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::WaitsForIdle;
        assert!(
            interruption_preserves_review(&previous, &queued),
            "a conversation still receiving queued messages keeps waiting"
        );
        queued.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Blocked;
        assert!(!interruption_preserves_review(&previous, &queued));
    }

    #[test]
    fn update_now_uses_the_warning_already_shown_while_work_is_running() {
        let mut before = working_preview();
        before.daemon.as_mut().unwrap().sessions[0].reason =
            impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: impact::QueuedPrompts::None,
            };
        let mut after = super::super::review::interruption_review(&before);
        assert!(interruption_preserves_review(&before, &after));
        after.daemon.as_mut().unwrap().sessions[0].reason =
            impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: impact::QueuedPrompts::Withdrawable,
            };
        assert!(!interruption_preserves_review(&before, &after));
    }

    #[test]
    fn a_delivery_or_input_wait_does_not_approve_interrupting_a_turn() {
        for reason in [
            impact::SessionCause::PendingDelivery,
            impact::SessionCause::TerminalInputSettling,
        ] {
            let mut before = working_preview();
            before.daemon.as_mut().unwrap().sessions[0].reason = reason;
            let mut after = super::super::review::interruption_review(&before);
            assert!(interruption_preserves_review(&before, &after));

            let item = &mut after.daemon.as_mut().unwrap().sessions[0];
            item.disposition = impact::Disposition::Interrupted;
            item.reason = "The current turn can be interrupted".into();
            assert!(!interruption_preserves_review(&before, &after));
        }
    }

    #[test]
    fn an_input_only_review_cannot_authorize_a_later_turn_after_input_clears() {
        use impact::{Disposition, Policy, SessionCause};

        let mut waiting = working_preview();
        let daemon = waiting.daemon.as_mut().unwrap();
        daemon.policy = Policy::Interrupt;
        daemon.sessions[0].disposition = Disposition::Resumes;
        daemon.sessions[0].paired_input_pending = true;
        for (disposition, reason) in [
            (Disposition::Interrupted, "Its turn stops".into()),
            (
                Disposition::WaitsForIdle,
                SessionCause::BackgroundUnstoppable,
            ),
        ] {
            for approval in [Approval::Granted, Approval::Required] {
                let mut review = Review::new(Policy::Interrupt, waiting.clone(), approval);
                let initial_nonce = review.nonce.clone();
                let mut settled = waiting.clone();
                settled.daemon.as_mut().unwrap().sessions[0].paired_input_pending = false;
                review.observe(settled.clone());
                assert_eq!(review.nonce, initial_nonce);
                let item = &mut settled.daemon.as_mut().unwrap().sessions[0];
                item.disposition = disposition;
                item.reason = reason.clone();
                review.observe(settled);
                assert_eq!(review.approval, Approval::Required);
                assert_ne!(review.nonce, initial_nonce);
            }
        }
    }

    #[test]
    fn a_review_that_gains_input_before_the_user_answers_does_not_approve_a_turn() {
        use impact::{Disposition, Policy};

        let mut idle = working_preview();
        let daemon = idle.daemon.as_mut().unwrap();
        daemon.policy = Policy::Interrupt;
        daemon.sessions[0].disposition = Disposition::Resumes;
        let mut review = Review::new(Policy::Interrupt, idle.clone(), Approval::Required);
        let mut input = idle.clone();
        input.daemon.as_mut().unwrap().sessions[0].paired_input_pending = true;
        review.observe(input);
        let nonce = review.nonce.clone();
        review.approval = Approval::Granted;
        review.observe(idle.clone());
        assert_eq!(review.nonce, nonce);
        idle.daemon.as_mut().unwrap().sessions[0].disposition = Disposition::Interrupted;
        review.observe(idle);
        assert_eq!(review.approval, Approval::Required);
        assert_ne!(review.nonce, nonce);
    }

    #[test]
    fn changed_candidate_requires_a_new_decision_even_after_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let changed = Arc::new(AtomicBool::new(false));
        let worker_changed = changed.clone();
        let path = directory.path().to_owned();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait(&path, &mut job, false, |_| {
                Ok(preview(worker_changed.load(Ordering::Acquire)))
            })
        });
        let first = published(directory.path(), None);
        let first_nonce = &first.confirmation.as_ref().unwrap().nonce;
        changed.store(true, Ordering::Release);
        publish_decision(directory.path(), &first.id, first_nonce, Choice::Confirm).unwrap();
        let second = published(directory.path(), Some(first_nonce));
        assert!(!worker.is_finished());
        assert_eq!(
            second
                .confirmation
                .as_ref()
                .unwrap()
                .preview
                .candidate
                .digest,
            "new"
        );
        publish_decision(
            directory.path(),
            &second.id,
            &second.confirmation.as_ref().unwrap().nonce,
            Choice::Confirm,
        )
        .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().candidate.digest, "new");
    }

    #[test]
    fn cancellation_does_not_return_an_installable_preview() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait(&path, &mut job, false, |_| Ok(preview(false)))
        });
        let current = published(directory.path(), None);
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
    }
    /// Closing a blocked review is the person declining because of what it
    /// named, so the job records those reasons rather than a cancellation.
    /// Cancelling the whole update, as Ctrl-C does, stays a cancellation.
    #[test]
    fn closing_a_blocked_review_records_what_refused_the_update() {
        for whole_update in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            // One preview: each fixture mints new pane IDs, which would
            // renew the nonce on every poll and race the decision below.
            let blocked = impact::tests::blocked_preview();
            let worker = thread::spawn(move || {
                let mut job = job(&path);
                initialize(&path, &job.id).unwrap();
                wait(&path, &mut job, false, |_| Ok(blocked.clone()))
            });
            let current = published(directory.path(), None);
            if whole_update {
                assert!(cancel_at(directory.path(), &current.id).unwrap());
            } else {
                decide_at(
                    directory.path(),
                    &current.id,
                    &current.confirmation.as_ref().unwrap().nonce,
                    Choice::Cancel,
                )
                .unwrap();
            }
            match worker.join().unwrap() {
                Err(UpdateError::Refused(refusal)) if !whole_update => {
                    assert_eq!(Some(*refusal), impact::tests::blocked_preview().refusal());
                }
                Err(UpdateError::Cancelled) if whole_update => {}
                other => panic!("whole update {whole_update}: {other:?}"),
            }
        }
    }

    /// Declining the stop list that a blocked review leads to is the same
    /// refusal; one with nothing blocked is a plain cancellation.
    #[test]
    fn declining_a_blocked_stop_list_records_what_refused_the_update() {
        for blocked in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            let worker = thread::spawn(move || {
                let mut job = job(&path);
                let reviewed = if blocked {
                    impact::tests::blocked_preview()
                } else {
                    preview(false)
                };
                // One list: each fixture mints new IDs, which would renew
                // the nonce on every poll and race the decision below.
                let list = stop_list();
                wait_stop(&path, &mut job, true, || {
                    Ok((reviewed.clone(), Some(list.clone())))
                })
            });
            let current = published(directory.path(), None);
            decide_at(
                directory.path(),
                &current.id,
                &current.confirmation.as_ref().unwrap().nonce,
                Choice::Cancel,
            )
            .unwrap();
            match worker.join().unwrap() {
                Err(UpdateError::Refused(_)) if blocked => {}
                Err(UpdateError::Cancelled) if !blocked => {}
                other => panic!("blocked {blocked}: {other:?}"),
            }
        }
    }

    /// Several chats that each start their next turn the moment the last one
    /// ends, staggered so one is always busy, unless the update holds new
    /// turns in `runtime`. Each turn lasts `turn` observations.
    struct BackToBack {
        runtime: PathBuf,
        turn: u32,
        /// Each chat's id, observations left in its turn, and turns started.
        chats: Vec<(crate::model::TerminalId, u32, u32)>,
        /// Observations since the update first held new turns, and turns
        /// started since.
        after_confirmation: (u32, u32),
    }

    impl BackToBack {
        fn new(runtime: &Path, turn: u32) -> Self {
            Self {
                runtime: runtime.to_owned(),
                turn,
                chats: (0..3)
                    .map(|i| (crate::model::TerminalId::new(), i * turn / 3, 1))
                    .collect(),
                after_confirmation: (0, 0),
            }
        }

        fn observe(&mut self, policy: impact::Policy) -> impact::Preview {
            let held = crate::instance::update_drains_in(&self.runtime).unwrap();
            let confirmed = held || self.after_confirmation.0 > 0;
            if confirmed {
                self.after_confirmation.0 += 1;
            }
            let mut daemon = impact::tests::waiting();
            daemon.policy = policy;
            let template = daemon.sessions.pop().unwrap();
            for (id, left, started) in &mut self.chats {
                if *left > 0 {
                    *left -= 1;
                } else if !held {
                    *left = self.turn;
                    *started += 1;
                    if confirmed {
                        self.after_confirmation.1 += 1;
                    }
                }
                let mut session = template.clone();
                session.id = *id;
                session.identity = id.to_string();
                session.disposition = match (*left > 0, policy) {
                    (false, _) => impact::Disposition::Resumes,
                    (true, impact::Policy::WhenIdle) => impact::Disposition::WaitsForIdle,
                    (true, impact::Policy::Interrupt) => impact::Disposition::Interrupted,
                };
                daemon.sessions.push(session);
            }
            let mut preview = preview(false);
            preview.replaces_daemon = true;
            preview.daemon = Some(daemon);
            preview
        }
    }

    /// Runs `chats` through a review opened under `policy` that the person
    /// confirms at once, holding new turns as the worker does.
    fn confirm_back_to_back(
        policy: impact::Policy,
        mut chats: BackToBack,
    ) -> (impact::Preview, Drain, BackToBack) {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().to_owned();
        let runtime = chats.runtime.clone();
        let worker = thread::spawn(move || {
            let mut job = job(&state);
            let waited = wait_for(
                &state,
                &mut job,
                false,
                Opening::Review(policy),
                Duration::from_secs(30),
                Duration::from_secs(30),
                || crate::instance::UpdateDrain::acquire_in(&runtime).ok(),
                |policy| Ok(chats.observe(policy)),
            );
            let (preview, drain) = waited.unwrap();
            (preview, drain, chats)
        });
        // Turns starting before the confirmation renew a review that waits
        // for them; confirm whichever is current.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let review = published(directory.path(), None);
            let nonce = review.confirmation.unwrap().nonce;
            if decide_at(directory.path(), &review.id, &nonce, Choice::Confirm).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "no review could be confirmed");
        }
        worker.join().unwrap()
    }

    /// Chats that keep starting turns back to back would hold a wait for
    /// all of them to be idle at once forever. A confirmed update holds
    /// their new turns, so it is ready once the turns under way end, within
    /// one turn's length, and the held turns start once it lets them.
    #[test]
    fn a_confirmed_wait_holds_new_turns_and_ends_within_one_turn() {
        let runtime = tempfile::tempdir().unwrap();
        let turn = 12;
        let (preview, drain, mut chats) = confirm_back_to_back(
            impact::Policy::WhenIdle,
            BackToBack::new(runtime.path(), turn),
        );
        assert!(drain.holds());
        assert!(preview.daemon.as_ref().unwrap().ready());
        let (observed, started) = chats.after_confirmation;
        assert!(
            observed <= turn + 1,
            "{observed} observations after confirming"
        );
        assert_eq!(
            started, 0,
            "no new turn starts once the update is confirmed"
        );
        let before: Vec<_> = chats.chats.iter().map(|(_, _, started)| *started).collect();
        drop(drain);
        chats.observe(impact::Policy::WhenIdle);
        let after: Vec<_> = chats.chats.iter().map(|(_, _, started)| *started).collect();
        assert_eq!(
            after,
            before.iter().map(|started| started + 1).collect::<Vec<_>>(),
            "each held turn starts once, when the hold ends"
        );
    }

    /// By default the update interrupts the turns under way, to resume
    /// after it, so a confirmed update goes on at its next look.
    #[test]
    fn a_confirmed_update_interrupts_turns_by_default() {
        assert_eq!(DEFAULT_POLICY, impact::Policy::Interrupt);
        let runtime = tempfile::tempdir().unwrap();
        let (preview, drain, chats) =
            confirm_back_to_back(DEFAULT_POLICY, BackToBack::new(runtime.path(), 12));
        assert!(drain.holds());
        let daemon = preview.daemon.unwrap();
        assert_eq!(daemon.policy, impact::Policy::Interrupt);
        assert!(
            daemon
                .sessions
                .iter()
                .any(|session| session.disposition == impact::Disposition::Interrupted)
        );
        assert!(
            chats.after_confirmation.0 <= 1,
            "{:?}",
            chats.after_confirmation
        );
        assert_eq!(chats.after_confirmation.1, 0);
    }

    /// A review left blocked until it expires was refused by the same
    /// reasons, and says that it expired.
    #[test]
    fn a_blocked_review_that_expires_records_its_reasons() {
        let directory = tempfile::tempdir().unwrap();
        let mut job = job(directory.path());
        let result = wait_within(directory.path(), &mut job, Duration::ZERO, |_| {
            Ok(impact::tests::blocked_preview())
        });
        let Err(UpdateError::Refused(refusal)) = result else {
            panic!("a blocked review expired as something other than a refusal: {result:?}");
        };
        assert!(refusal.expired);
        assert!(
            refusal
                .message()
                .starts_with("Update not installed: the review expired while ")
        );
        let unblocked = wait_within(directory.path(), &mut job, Duration::ZERO, |_| {
            Ok(preview(false))
        });
        assert!(
            matches!(unblocked, Err(UpdateError::Invalid(message)) if message.contains("expired"))
        );
    }

    #[test]
    fn cancellation_overrides_pending_approval_and_remains_available_while_closing_windows() {
        let directory = tempfile::tempdir().unwrap();
        let mut job = job(directory.path());
        job.confirmation = Some(Confirmation {
            stop: None,
            terminal_command: None,
            nonce: uuid::Uuid::new_v4().to_string(),
            preview: preview(false),
            expires_at_unix_ms: now_ms() + 60_000,
        });
        job.phase = UpdatePhase::AwaitingConfirmation;
        write_job(directory.path(), &job).unwrap();
        let nonce = job.confirmation.as_ref().unwrap().nonce.clone();
        decide_at(directory.path(), &job.id, &nonce, Choice::Confirm).unwrap();
        decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).unwrap();
        assert!(matches!(
            check_cancelled(directory.path(), &job),
            Err(UpdateError::Cancelled)
        ));

        // Approval and a long idle wait must not expire cancellation.
        job.phase = UpdatePhase::WaitingForIdle;
        job.confirmation.as_mut().unwrap().expires_at_unix_ms = 0;
        write_job(directory.path(), &job).unwrap();
        decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).unwrap();

        // Saving windows does not revoke the already reviewed nonce.
        job.phase = UpdatePhase::ClosingWindows;
        write_job(directory.path(), &job).unwrap();
        decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).unwrap();
        assert!(matches!(
            prepared(directory.path(), &mut job),
            Err(UpdateError::Cancelled)
        ));
        assert!(
            job.confirmation.is_some(),
            "a cancelled job cannot reach prepare"
        );
    }

    #[test]
    fn preparation_closes_cancellation_admission_before_source_request() {
        let directory = tempfile::tempdir().unwrap();
        let mut job = job(directory.path());
        job.phase = UpdatePhase::ClosingWindows;
        let nonce = uuid::Uuid::new_v4().to_string();
        job.confirmation = Some(Confirmation {
            stop: None,
            terminal_command: None,
            nonce: nonce.clone(),
            preview: preview(false),
            expires_at_unix_ms: now_ms() + 60_000,
        });
        write_job(directory.path(), &job).unwrap();
        prepared(directory.path(), &mut job).unwrap();
        assert!(job.confirmation.is_none());
        assert!(decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).is_err());
    }

    #[test]
    fn approval_keeps_the_nonce_for_cancellation_after_review() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait(&path, &mut job, false, |_| Ok(preview(false))).unwrap();
            job
        });
        let current = published(directory.path(), None);
        let nonce = current.confirmation.as_ref().unwrap().nonce.clone();
        decide_at(directory.path(), &current.id, &nonce, Choice::Confirm).unwrap();
        let mut approved = worker.join().unwrap();
        assert_eq!(approved.confirmation.as_ref().unwrap().nonce, nonce);
        approved.phase = UpdatePhase::ClosingWindows;
        write_job(directory.path(), &approved).unwrap();
        decide_at(directory.path(), &approved.id, &nonce, Choice::Cancel).unwrap();
        assert!(matches!(
            prepared(directory.path(), &mut approved),
            Err(UpdateError::Cancelled)
        ));
    }
    #[test]
    fn cancellation_during_observation_survives_a_changed_preview() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let (observing, entered) = std::sync::mpsc::sync_channel(0);
        let (release, resume) = std::sync::mpsc::sync_channel(0);
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let mut first = true;
            wait(&path, &mut job, false, |_| {
                if first {
                    first = false;
                    Ok(preview(false))
                } else {
                    observing.send(()).unwrap();
                    resume.recv().unwrap();
                    Ok(preview(true))
                }
            })
        });
        let current = published(directory.path(), None);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        decide_at(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
        release.send(()).unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
    }
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn cancellation_during_verification_stops_probe_without_waiting_for_review() {
        let directory = tempfile::tempdir().unwrap();
        let mut job = job(directory.path());
        initialize(directory.path(), &job.id).unwrap();
        job.phase = UpdatePhase::Verifying;
        write_job(directory.path(), &job).unwrap();
        let cancellation = CancellationToken::for_job(directory.path(), &job.id).unwrap();
        let ready = directory.path().join("probe-started");
        let probe_ready = ready.clone();
        let worker = thread::spawn(move || {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "touch \"$1\"; exec sleep 30", "probe"])
                .arg(probe_ready);
            bounded_command(
                &mut command,
                "fixture verification",
                100,
                Duration::from_secs(30),
                &cancellation,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "verification probe did not start"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(job.confirmation.is_none());
        assert!(cancel_at(directory.path(), &job.id).unwrap());
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
        assert!(
            Instant::now() < deadline,
            "cancellation waited for the probe timeout"
        );
        assert!(matches!(
            check_cancelled(directory.path(), &job),
            Err(UpdateError::Cancelled)
        ));
        assert!(matches!(
            prepared(directory.path(), &mut job),
            Err(UpdateError::Cancelled)
        ));
    }

    #[test]
    fn preparation_atomically_closes_initial_cancellation_nonce() {
        let directory = tempfile::tempdir().unwrap();
        let mut job = job(directory.path());
        initialize(directory.path(), &job.id).unwrap();
        job.phase = UpdatePhase::ClosingWindows;
        write_job(directory.path(), &job).unwrap();
        let token = CancellationToken::for_job(directory.path(), &job.id).unwrap();
        prepared(directory.path(), &mut job).unwrap();
        assert!(!cancel_at(directory.path(), &job.id).unwrap());
        assert!(!token.cancelled());
        assert!(
            !directory
                .path()
                .join(format!("{}.cancel-nonce", job.id))
                .exists()
        );
    }
    fn stop_list() -> floor_display::StopList {
        floor_display::StopList {
            background_tasks: 0,
            background_identity: String::new(),
            from_version: "0.1.3+local.source".into(),
            items: vec![floor_display::StopItem {
                id: crate::model::TerminalId::new(),
                kind: impact::SessionKind::Terminal,
                label: "build · General · alpha".into(),
                identity: "the reviewed foreground owner".into(),
                running: "shell running `cargo test` (since 13:40)".into(),
                recovery: "screen and directory kept; press Restart in the pane".into(),
            }],
            interrupted_turns: Vec::new(),
        }
    }

    /// Wait through an entire observation after the decision was consumed.
    /// A worker that incorrectly returned success cannot satisfy this barrier.
    fn still_waiting<T>(
        directory: &Path,
        job: &UpdateJob,
        observations: &AtomicUsize,
        worker: &thread::JoinHandle<T>,
    ) {
        let nonce = &job.confirmation.as_ref().unwrap().nonce;
        let path = directory.join(format!("{}.{}.decision", job.id, nonce));
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() {
            assert!(!worker.is_finished(), "decision authorized a stop");
            assert!(Instant::now() < deadline, "decision was not consumed");
            thread::sleep(Duration::from_millis(10));
        }
        let consumed = observations.load(Ordering::Acquire);
        while observations.load(Ordering::Acquire) <= consumed {
            assert!(!worker.is_finished(), "decision authorized a stop");
            assert!(Instant::now() < deadline, "worker stopped observing");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!worker.is_finished(), "decision authorized a stop");
    }

    #[test]
    fn stop_wait_rejects_ordinary_confirmation_policy_and_wrong_digest_until_cancelled() {
        let directory = tempfile::tempdir().unwrap();
        let observations = Arc::new(AtomicUsize::new(0));
        let worker_observations = observations.clone();
        let path = directory.path().to_owned();
        let list = stop_list();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait_stop(&path, &mut job, true, || {
                worker_observations.fetch_add(1, Ordering::Release);
                Ok((preview(false), Some(list.clone())))
            })
        });
        let current = published(directory.path(), None);
        assert!(current.confirmation.as_ref().unwrap().stop.is_some());
        for choice in [
            Choice::Confirm,
            Choice::Policy(impact::Policy::Interrupt),
            Choice::InterruptNow,
            Choice::StopListed {
                items_digest: "another list".into(),
            },
        ] {
            publish_decision(
                directory.path(),
                &current.id,
                &current.confirmation.as_ref().unwrap().nonce,
                choice,
            )
            .unwrap();
            still_waiting(directory.path(), &current, &observations, &worker);
        }
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
    }

    #[test]
    fn stop_wait_returns_only_the_exact_list_authorized_by_stop_listed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let list = stop_list();
        let expected = list.clone();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let result = wait_stop(&path, &mut job, true, || {
                Ok((preview(false), Some(list.clone())))
            });
            assert!(
                job.confirmation
                    .as_ref()
                    .is_some_and(|confirmation| confirmation.stop.is_some())
            );
            result
        });
        let current = published(directory.path(), None);
        let listed = current
            .confirmation
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap();
        assert_eq!(listed, &expected);
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::StopListed {
                items_digest: listed.digest(),
            },
        )
        .unwrap();
        let approved = worker.join().unwrap().unwrap().unwrap();
        assert_eq!(approved.list, expected);
        assert_eq!(approved.preview, preview(false));
        assert!(!approved.renewed);
    }

    #[test]
    fn changed_stop_list_reasks_and_cannot_reuse_a_stale_digest() {
        let directory = tempfile::tempdir().unwrap();
        let changed = Arc::new(AtomicBool::new(false));
        let worker_changed = changed.clone();
        let observations = Arc::new(AtomicUsize::new(0));
        let worker_observations = observations.clone();
        let path = directory.path().to_owned();
        let list = stop_list();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait_stop(&path, &mut job, true, || {
                worker_observations.fetch_add(1, Ordering::Release);
                let mut current = list.clone();
                if worker_changed.load(Ordering::Acquire) {
                    current.items[0].running = "shell running `cargo publish` (since 13:41)".into();
                    current.items[0].identity = "a replacement foreground owner".into();
                }
                Ok((preview(false), Some(current)))
            })
        });
        let first = published(directory.path(), None);
        let first_confirmation = first.confirmation.as_ref().unwrap();
        let stale_digest = first_confirmation.stop.as_ref().unwrap().digest();
        changed.store(true, Ordering::Release);
        publish_decision(
            directory.path(),
            &first.id,
            &first_confirmation.nonce,
            Choice::StopListed {
                items_digest: stale_digest.clone(),
            },
        )
        .unwrap();
        let second = published(directory.path(), Some(&first_confirmation.nonce));
        let second_confirmation = second.confirmation.as_ref().unwrap();
        let current_digest = second_confirmation.stop.as_ref().unwrap().digest();
        assert_ne!(current_digest, stale_digest);
        assert!(!worker.is_finished());
        publish_decision(
            directory.path(),
            &second.id,
            &second_confirmation.nonce,
            Choice::StopListed {
                items_digest: stale_digest,
            },
        )
        .unwrap();
        still_waiting(directory.path(), &second, &observations, &worker);
        publish_decision(
            directory.path(),
            &second.id,
            &second_confirmation.nonce,
            Choice::StopListed {
                items_digest: current_digest.clone(),
            },
        )
        .unwrap();
        let approved = worker.join().unwrap().unwrap().unwrap();
        assert!(approved.renewed);
        let returned = approved.list;
        assert_eq!(returned.digest(), current_digest);
        assert_eq!(returned.items[0].identity, "a replacement foreground owner");
    }
    #[test]
    fn typed_stop_keeps_cancellation_available_until_the_first_destructive_request() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            initialize(&path, &job.id).unwrap();
            let list = stop_list();
            wait_stop(&path, &mut job, true, || {
                Ok((preview(false), Some(list.clone())))
            })
            .unwrap();
            job
        });
        let current = published(directory.path(), None);
        let confirmation = current.confirmation.as_ref().unwrap();
        decide_at(
            directory.path(),
            &current.id,
            &confirmation.nonce,
            Choice::StopListed {
                items_digest: confirmation.stop.as_ref().unwrap().digest(),
            },
        )
        .unwrap();
        let mut approved = worker.join().unwrap();
        assert!(approved.confirmation.as_ref().unwrap().stop.is_some());
        assert!(cancel_at(directory.path(), &approved.id).unwrap());
        assert!(matches!(
            prepared(directory.path(), &mut approved),
            Err(UpdateError::Cancelled)
        ));
    }

    #[test]
    fn ctrl_c_during_stop_observation_survives_a_changed_preview() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let (observing, entered) = std::sync::mpsc::sync_channel(0);
        let (release, resume) = std::sync::mpsc::sync_channel(0);
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            initialize(&path, &job.id).unwrap();
            let list = stop_list();
            let mut first = true;
            wait_stop(&path, &mut job, true, || {
                if first {
                    first = false;
                    Ok((preview(false), Some(list.clone())))
                } else {
                    observing.send(()).unwrap();
                    resume.recv().unwrap();
                    let mut changed = list.clone();
                    changed.items[0]
                        .identity
                        .push_str(" changed foreground owner");
                    Ok((preview(true), Some(changed)))
                }
            })
        });
        let current = published(directory.path(), None);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(cancel_at(directory.path(), &current.id).unwrap());
        release.send(()).unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
    }

    /// A review whose blocked terminal needs the whole service stopped, with
    /// a conversation that waits for idle until interruption is chosen.
    fn service_floor_preview() -> impact::Preview {
        use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalId};
        let mut previous = preview(false);
        previous.daemon = Some(impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: HostSessionProof {
                    host_session_id: HostSessionId::new("floor"),
                    boot_id: BootId::new("floor"),
                    host_incarnation: HostIncarnation::new("floor"),
                },
                token: "floor".into(),
                inventory_generation: 1,
                live_terminals: 1,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            policy: impact::Policy::WhenIdle,
            blockers: Vec::new(),
            sessions: [
                (impact::SessionKind::Terminal, impact::Disposition::Blocked),
                (
                    impact::SessionKind::NativeChat,
                    impact::Disposition::WaitsForIdle,
                ),
            ]
            .into_iter()
            .map(|(kind, disposition)| impact::SessionImpact {
                id: TerminalId::new(),
                kind,
                title: "reviewed pane".into(),
                identity: "reviewed exact owner".into(),
                disposition,
                reason: "".into(),
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            })
            .collect(),
        });
        previous
    }

    /// `preview`, a [`service_floor_preview`], as the worker observes it
    /// under `policy`: choosing interruption turns the waiting conversation's
    /// turn into one the update interrupts.
    fn service_floor_under(preview: &impact::Preview, policy: impact::Policy) -> impact::Preview {
        let mut preview = preview.clone();
        if policy == impact::Policy::Interrupt {
            let daemon = preview.daemon.as_mut().unwrap();
            daemon.policy = impact::Policy::Interrupt;
            daemon.sessions[1].disposition = impact::Disposition::Interrupted;
        }
        preview
    }

    /// Started from a window, confirming a blocked review refuses it at once,
    /// for what holds it back: going on would save and freeze every window
    /// only to reach the stop that a terminal alone can confirm. Started from
    /// a terminal, confirming goes on to that stop.
    #[test]
    fn confirming_a_blocked_review_from_a_window_refuses_it_before_closing_windows() {
        for terminal in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            // One observation of the same panes throughout: a preview built
            // afresh names new panes, which is a different review.
            let mut blocked = impact::tests::blocked_preview();
            if !terminal {
                // A window refuses at once, without first waiting for a
                // conversation that is finishing its turn.
                blocked.daemon.as_mut().unwrap().sessions[1].disposition =
                    impact::Disposition::WaitsForIdle;
            }
            let expected = blocked.refusal();
            let worker = thread::spawn(move || {
                let mut job = job(&path);
                wait(&path, &mut job, terminal, |_| Ok(blocked.clone()))
            });
            let current = published(directory.path(), None);
            let review = current.confirmation.as_ref().unwrap();
            // Only a window's review needs to say where blocked work can be
            // stopped: a terminal's review goes on to its stop list.
            assert_eq!(
                review.terminal_command.as_deref(),
                (!terminal).then_some("cagents daemon upgrade")
            );
            decide_at(
                directory.path(),
                &current.id,
                &review.nonce,
                Choice::Confirm,
            )
            .unwrap();
            match worker.join().unwrap() {
                Err(UpdateError::Refused(refusal)) if !terminal => {
                    assert_eq!(Some(*refusal), expected);
                }
                Ok(_) if terminal => {}
                other => panic!("terminal {terminal}: {other:?}"),
            }
        }
    }

    #[test]
    fn acknowledged_cancel_wins_over_a_final_window_checkpoint_refusal() {
        for cancel_during_check in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let state = directory.path();
            let mut job = job(state);
            let id = job.id.clone();
            job.phase = UpdatePhase::ClosingWindows;
            initialize(state, &id).unwrap();
            write_job(state, &job).unwrap();

            let result = check_before_window_preparation(state, &mut job, || {
                if cancel_during_check {
                    assert!(cancel_at(state, &id).unwrap());
                }
                Err(invalid("retained checkpoint"))
            });
            if cancel_during_check {
                assert!(matches!(result, Err(UpdateError::Cancelled)));
            } else {
                assert_eq!(result.unwrap_err().to_string(), "retained checkpoint");
                assert!(!cancel_at(state, &id).unwrap());
            }
        }
    }

    #[test]
    fn window_review_refuses_a_retained_checkpoint_before_it_can_prepare_windows() {
        const PRIVATE: &str = "CAGENTS_TEST_WINDOW_CHECKPOINT_REVIEW";
        let Some(root) = std::env::var_os(PRIVATE) else {
            let root = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
                .env(PRIVATE, root.path())
                .env("HOME", root.path())
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        };
        let state = PathBuf::from(root);
        let mut ready = working_preview();
        ready.replaces_daemon = true;
        let daemon = ready.daemon.as_mut().unwrap();
        daemon.sessions.clear();
        daemon.capability.live_terminals = 0;
        assert!(daemon.ready());
        let mut checkpoint = crate::upgrade::handoff::Checkpoint::new(
            daemon.capability.proof.clone(),
            vec![],
            vec![],
            vec![],
        );
        checkpoint.phase = crate::upgrade::handoff::Phase::Ready;
        let store = crate::upgrade::handoff::Store::discover().unwrap();
        store.save(&checkpoint).unwrap();
        let before = fs::read(&store.path).unwrap();
        let worker = thread::spawn({
            let state = state.clone();
            let ready = ready.clone();
            move || {
                let mut job = job(&state);
                wait_within(&state, &mut job, Duration::from_secs(5), |_| {
                    Ok(ready.clone())
                })
            }
        });
        while !worker.is_finished() {
            if let Ok(bytes) = fs::read(state.join("status.json")) {
                let published: UpdateJob = serde_json::from_slice(&bytes).unwrap();
                let review = published.confirmation.unwrap();
                assert!(review.terminal_command.is_none());
                decide_at(&state, &published.id, &review.nonce, Choice::Confirm).unwrap();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let error = worker
            .join()
            .unwrap()
            .expect_err("the window review admitted an update with an earlier checkpoint");
        assert!(error.to_string().contains("checkpoint"), "{error}");
        assert_eq!(fs::read(&store.path).unwrap(), before);

        // A checkpoint found while refreshing the preview must not override
        // a cancellation already acknowledged for that review.
        let held = state.join("held-checkpoint");
        fs::rename(&store.path, &held).unwrap();
        let next_state = state.join("next");
        fs::create_dir(&next_state).unwrap();
        let (observing, entered) = std::sync::mpsc::sync_channel(0);
        let (release, resume) = std::sync::mpsc::sync_channel(0);
        let worker = thread::spawn({
            let state = next_state.clone();
            move || {
                let mut job = job(&state);
                let mut first = true;
                wait(&state, &mut job, false, |_| {
                    if first {
                        first = false;
                    } else {
                        observing.send(()).unwrap();
                        resume.recv().unwrap();
                    }
                    Ok(ready.clone())
                })
            }
        });
        let current = published(&next_state, None);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        fs::rename(&held, &store.path).unwrap();
        decide_at(
            &next_state,
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
        release.send(()).unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
        assert_eq!(fs::read(&store.path).unwrap(), before);
    }

    /// Choosing interruption on a review that needs the service stopped
    /// approves it into that stop only from a terminal, which can confirm the
    /// stop. From a window, the review stays open for a decision.
    #[test]
    fn choosing_interruption_from_a_window_leaves_a_service_floor_review_open() {
        for terminal in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let observations = Arc::new(AtomicUsize::new(0));
            let worker_observations = observations.clone();
            let path = directory.path().to_owned();
            let floor = service_floor_preview();
            let worker = thread::spawn(move || {
                let mut job = job(&path);
                initialize(&path, &job.id).unwrap();
                wait(&path, &mut job, terminal, |policy| {
                    worker_observations.fetch_add(1, Ordering::Release);
                    Ok(service_floor_under(&floor, policy))
                })
            });
            let current = published(directory.path(), None);
            decide_at(
                directory.path(),
                &current.id,
                &current.confirmation.as_ref().unwrap().nonce,
                Choice::Policy(impact::Policy::Interrupt),
            )
            .unwrap();
            if terminal {
                assert!(
                    worker.join().unwrap().is_ok(),
                    "a terminal goes on to the stop list"
                );
                continue;
            }
            still_waiting(directory.path(), &current, &observations, &worker);
            let reopened = published(
                directory.path(),
                Some(&current.confirmation.as_ref().unwrap().nonce),
            );
            assert_eq!(reopened.phase, UpdatePhase::AwaitingConfirmation);
            assert!(cancel_at(directory.path(), &reopened.id).unwrap());
            assert!(matches!(
                worker.join().unwrap(),
                Err(UpdateError::Cancelled)
            ));
        }
    }

    #[test]
    fn interruption_choice_advances_only_the_same_service_floor_owners() {
        let previous = service_floor_preview();
        let mut current = previous.clone();
        let daemon = current.daemon.as_mut().unwrap();
        daemon.policy = impact::Policy::Interrupt;
        daemon.sessions[1].disposition = impact::Disposition::Interrupted;
        daemon.sessions[1]
            .interrupted_subagents
            .push("background task".into());
        assert!(policy_choice_approves_service_floor(
            &previous,
            &current,
            impact::Policy::Interrupt
        ));
        for change in [
            "candidate",
            "owner",
            "extra pane",
            "new work",
            "no service floor",
        ] {
            let mut changed = current.clone();
            match change {
                "candidate" => changed.candidate.digest.push_str(" changed"),
                "owner" => changed.daemon.as_mut().unwrap().sessions[1]
                    .identity
                    .push_str(" changed"),
                "extra pane" => {
                    let daemon = changed.daemon.as_mut().unwrap();
                    let mut extra = daemon.sessions[1].clone();
                    extra.id = crate::model::TerminalId::new();
                    daemon.sessions.push(extra);
                }
                "new work" => {
                    changed.daemon.as_mut().unwrap().sessions[1].disposition =
                        impact::Disposition::WaitsForIdle
                }
                "no service floor" => {
                    changed.daemon.as_mut().unwrap().sessions[0].disposition =
                        impact::Disposition::Continues
                }
                _ => unreachable!(),
            }
            assert!(
                !policy_choice_approves_service_floor(
                    &previous,
                    &changed,
                    impact::Policy::Interrupt
                ),
                "{change}"
            );
        }
    }

    fn review_change_requires_new_confirmation(
        change: impl Fn(&mut impact::Preview) + Send + 'static,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let changed = Arc::new(AtomicBool::new(false));
        let worker_changed = changed.clone();
        let path = directory.path().to_owned();
        let pane = crate::model::TerminalId::new();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait(&path, &mut job, false, |_| {
                let mut preview = preview(false);
                preview.labels.names.insert(pane, "reviewed pane".into());
                preview.labels.details.panes.insert(
                    pane,
                    source_inspection::InspectedPane {
                        kind: impact::SessionKind::NativeChat,
                        outcome: source_inspection::SavedOutcome::Unchanged,
                        detail: String::new(),
                    },
                );
                if worker_changed.load(Ordering::Acquire) {
                    change(&mut preview);
                }
                Ok(preview)
            })
        });
        let first = published(directory.path(), None);
        let first_confirmation = first.confirmation.as_ref().unwrap();
        changed.store(true, Ordering::Release);
        publish_decision(
            directory.path(),
            &first.id,
            &first_confirmation.nonce,
            Choice::Confirm,
        )
        .unwrap();
        let second = published(directory.path(), Some(&first_confirmation.nonce));
        let second_confirmation = second.confirmation.as_ref().unwrap();
        assert_eq!(second.phase, UpdatePhase::AwaitingConfirmation);
        assert!(!worker.is_finished());
        assert_ne!(first_confirmation.nonce, second_confirmation.nonce);
        assert_eq!(
            first_confirmation.preview.candidate,
            second_confirmation.preview.candidate
        );
        publish_decision(
            directory.path(),
            &second.id,
            &second_confirmation.nonce,
            Choice::Confirm,
        )
        .unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), second_confirmation.preview);
    }

    #[test]
    fn pane_outcome_change_requires_a_new_nonce() {
        review_change_requires_new_confirmation(|preview| {
            preview
                .labels
                .details
                .panes
                .values_mut()
                .next()
                .unwrap()
                .outcome = source_inspection::SavedOutcome::Resumes;
        });
    }

    #[test]
    fn added_notice_requires_a_new_nonce() {
        review_change_requires_new_confirmation(|preview| {
            preview
                .labels
                .details
                .notices
                .push("Some saved panes could not be checked. Review their recovery steps.".into());
        });
    }

    #[test]
    fn pane_kind_change_requires_a_new_nonce_even_in_a_collapsed_group() {
        review_change_requires_new_confirmation(|preview| {
            preview
                .labels
                .details
                .panes
                .values_mut()
                .next()
                .unwrap()
                .kind = impact::SessionKind::Terminal;
        });
    }

    fn parkable_idle_preview() -> impact::Preview {
        let mut preview = impact::tests::blocked_preview();
        let daemon = preview.daemon.as_mut().unwrap();
        daemon.blockers.clear();
        daemon.sessions[0].disposition = impact::Disposition::Blocked;
        daemon.sessions[0].reason =
            impact::SessionCause::idle_cannot_carry("Upgrade native source recipe is inconsistent");
        daemon.sessions[1].disposition = impact::Disposition::Continues;
        preview
    }

    fn stop_list_for_parkable(preview: &impact::Preview) -> floor_display::StopList {
        let daemon = preview.daemon.as_ref().unwrap();
        floor_display::StopList {
            from_version: "0.2.15".into(),
            background_tasks: 0,
            background_identity: String::new(),
            items: daemon
                .parkable_idle_sessions()
                .into_iter()
                .map(|session| floor_display::StopItem {
                    id: session.id,
                    kind: impact::SessionKind::NativeChat,
                    label: session.title.clone(),
                    identity: format!("stop-item:{}", session.identity),
                    running: "Claude chat, idle".into(),
                    recovery: "press Resume in the pane".into(),
                })
                .collect(),
            interrupted_turns: Vec::new(),
        }
    }

    #[test]
    fn window_update_can_park_idle_blocked_sessions_via_stop_listed_and_authorize_wait_stop() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let preview = parkable_idle_preview();
        let daemon = preview.daemon.as_ref().unwrap();
        assert!(daemon.parkable_idle_only());
        let digest = daemon.parkable_idle_digest().unwrap();
        let expected_list = stop_list_for_parkable(&preview);
        let worker_preview = preview.clone();
        let worker_list = expected_list.clone();

        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let confirmed = wait(&path, &mut job, false, |_| Ok(worker_preview.clone()))?;
            let stopped = wait_stop(&path, &mut job, false, || {
                Ok((confirmed.clone(), Some(worker_list.clone())))
            })?;
            Ok::<_, UpdateError>((confirmed, stopped))
        });

        let current = published(directory.path(), None);
        let review = current.confirmation.as_ref().unwrap();
        decide_at(
            directory.path(),
            &current.id,
            &review.nonce,
            Choice::StopListed {
                items_digest: digest,
            },
        )
        .unwrap();

        let (confirmed, stopped) = worker.join().unwrap().unwrap();
        assert_eq!(confirmed, preview);
        let stopped = stopped.expect("pre-approved park-idle stop must be authorized");
        assert_eq!(stopped.list, expected_list);
        assert!(!stopped.renewed);
    }

    #[test]
    fn window_update_rejects_park_idle_when_live_blocker_or_changed_inventory_appears() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let preview = parkable_idle_preview();
        let digest = preview
            .daemon
            .as_ref()
            .unwrap()
            .parkable_idle_digest()
            .unwrap();

        // Wrong digest must not approve parking.
        let mut wrong_preview = preview.clone();
        let initial_wrong_preview = wrong_preview.clone();
        let worker_path = path.clone();
        let observations = Arc::new(AtomicUsize::new(0));
        let worker_observations = observations.clone();
        let worker = thread::spawn(move || {
            let mut job = job(&worker_path);
            wait(&worker_path, &mut job, false, |_| {
                worker_observations.fetch_add(1, Ordering::Release);
                Ok(initial_wrong_preview.clone())
            })
        });
        let current = published(directory.path(), None);
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::StopListed {
                items_digest: "stale-digest".into(),
            },
        )
        .unwrap();
        still_waiting(directory.path(), &current, &observations, &worker);
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Refused(_))
        ));

        // If the stop list later adds a live terminal or changes owner identity,
        // wait_stop must refuse instead of silently stopping the changed inventory.
        let second_directory = tempfile::tempdir().unwrap();
        wrong_preview.daemon.as_mut().unwrap().sessions[0]
            .identity
            .push_str("-replaced");
        let changed_list = stop_list_for_parkable(&wrong_preview);
        let worker_path = second_directory.path().to_owned();
        let worker_preview = preview.clone();
        let worker = thread::spawn(move || {
            let mut job = job(&worker_path);
            let _confirmed = wait(
                &worker_path,
                &mut job,
                false,
                |_| Ok(worker_preview.clone()),
            )?;
            wait_stop(&worker_path, &mut job, false, || {
                Ok((wrong_preview.clone(), Some(changed_list.clone())))
            })
        });
        let current = published(second_directory.path(), None);
        decide_at(
            second_directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::StopListed {
                items_digest: digest,
            },
        )
        .unwrap();
        let error = worker
            .join()
            .unwrap()
            .expect_err("changed owner must not reuse park-idle consent");
        assert!(
            error
                .to_string()
                .contains("system terminal outside cagents"),
            "{error}"
        );
    }

    #[test]
    fn window_park_idle_survives_wait_approved_for_terminal_input_settling() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let mut preview = parkable_idle_preview();
        preview.daemon.as_mut().unwrap().sessions[1].kind = impact::SessionKind::Terminal;
        let digest = preview
            .daemon
            .as_ref()
            .unwrap()
            .parkable_idle_digest()
            .unwrap();
        let mut settling = preview.clone();
        settling.daemon.as_mut().unwrap().sessions[1].disposition =
            impact::Disposition::WaitsForIdle;
        settling.daemon.as_mut().unwrap().sessions[1].reason =
            impact::SessionCause::TerminalInputSettling;
        let expected_list = stop_list_for_parkable(&preview);
        let worker_preview = preview.clone();
        let worker_settling = settling.clone();
        let worker_list = expected_list.clone();

        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let confirmed = wait(&path, &mut job, false, |_| Ok(worker_preview.clone()))?;
            let mut polls = 0usize;
            let settled = wait_approved(&path, &mut job, false, worker_settling.clone(), |_| {
                polls += 1;
                if polls == 1 {
                    Ok(worker_settling.clone())
                } else {
                    Ok(confirmed.clone())
                }
            })?;
            let stopped = wait_stop(&path, &mut job, false, || {
                Ok((settled.clone(), Some(worker_list.clone())))
            })?;
            Ok::<_, UpdateError>((settled, stopped))
        });

        let current = published(directory.path(), None);
        decide_at(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::StopListed {
                items_digest: digest,
            },
        )
        .unwrap();

        let (settled, stopped) = worker.join().unwrap().unwrap();
        assert_eq!(settled, preview);
        assert_eq!(stopped.unwrap().list, expected_list);
    }

    #[test]
    fn park_idle_approval_refuses_interrupted_turns_and_service_stops() {
        let preview = parkable_idle_preview();
        let digest = preview
            .daemon
            .as_ref()
            .unwrap()
            .parkable_idle_digest()
            .unwrap();
        let approval = ParkIdleApproval::from_preview(&preview, &digest).unwrap();

        // Any interrupted turn in the stop list must be rejected.
        let mut with_interrupted = stop_list_for_parkable(&preview);
        with_interrupted
            .interrupted_turns
            .push("Active conversation".into());
        assert!(!approval.authorizes_stop(&preview, &with_interrupted));

        // Any background task count must be rejected.
        let mut with_background = stop_list_for_parkable(&preview);
        with_background.background_tasks = 1;
        assert!(!approval.authorizes_stop(&preview, &with_background));

        // A service stop that includes a non-parkable session/terminal in the
        // stop list must be rejected.
        let mut with_terminal = stop_list_for_parkable(&preview);
        with_terminal.items.push(floor_display::StopItem {
            id: preview.daemon.as_ref().unwrap().sessions[1].id,
            kind: impact::SessionKind::Terminal,
            label: "Shell".into(),
            identity: "shell".into(),
            running: "zsh".into(),
            recovery: "restart".into(),
        });
        assert!(!approval.authorizes_stop(&preview, &with_terminal));

        // A preview where another session is Interrupted cannot create a
        // ParkIdleApproval at all.
        let mut interrupted_preview = preview.clone();
        interrupted_preview.daemon.as_mut().unwrap().policy = impact::Policy::Interrupt;
        interrupted_preview.daemon.as_mut().unwrap().sessions[1].disposition =
            impact::Disposition::Interrupted;
        assert!(
            interrupted_preview
                .daemon
                .as_ref()
                .unwrap()
                .parkable_idle_digest()
                .is_none()
        );
        assert!(ParkIdleApproval::from_preview(&interrupted_preview, &digest).is_none());
    }
}
