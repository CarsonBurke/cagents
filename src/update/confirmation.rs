use super::*;

const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(30 * 60);
/// How long a review waits for its first answer. Nothing is held meanwhile,
/// and the person may have left the computer while the release downloaded.
const REVIEW_LIFETIME: Duration = Duration::from_secs(20 * 60 * 60);
/// How long a review started from a window stays open. One in a terminal has
/// somebody at its prompt and holds up every other update if its connection is
/// lost, and one asked again after a confirmation holds back what was sent
/// since: both end with the ordinary [`CONFIRMATION_LIFETIME`].
fn review_lifetime(terminal: bool, asked_again: bool) -> Duration {
    if terminal || asked_again {
        CONFIRMATION_LIFETIME
    } else {
        REVIEW_LIFETIME
    }
}

/// A review this old is likely unattended, so it looks at the chats less often.
const REVIEW_ATTENDED: Duration = Duration::from_secs(5 * 60);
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

#[cfg(test)]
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
        None,
        CONFIRMATION_LIFETIME,
        DRAIN_LIMIT,
        || None,
        observe,
    )
    .map(|(preview, _)| preview)
}

/// [`wait`], holding new turns from the moment the person confirms until
/// the caller drops the returned [`Drain`]: hold it until the launch fence
/// holds them instead. The review opens under `policy`. Optionally carries a
/// reason why a previously confirmed review was reopened so both the status
/// message and the user see what changed.
pub(super) fn wait_draining_with_notice(
    state: &Path,
    job: &mut UpdateJob,
    terminal: bool,
    policy: impact::Policy,
    review_notice: Option<String>,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<(impact::Preview, Drain), UpdateError> {
    let lifetime = review_lifetime(terminal, review_notice.is_some());
    wait_for(
        state,
        job,
        terminal,
        Opening::Review(policy),
        review_notice,
        lifetime,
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
        None,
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

/// How long a confirmed update looks again while a chat or terminal closes or
/// opens before asking the person.
fn passing_blocker_limit() -> Duration {
    if crate::test_binary::is_test_binary() {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(30)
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
        None,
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

/// A review's message, unless it is asked again and the message says why.
pub const REVIEW_READY: &str = "Verified update is ready for review";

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
            Self::Required => (UpdatePhase::AwaitingConfirmation, REVIEW_READY),
            Self::Granted => (
                UpdatePhase::WaitingForIdle,
                "Waiting for the confirmed chats to finish",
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
    /// that answer, as every later step checks, or differs only by a
    /// [chat or terminal that closed, or a turn to wait
    /// for](impact::Preview::waiting_again) in a wait for turns to finish;
    /// until then, any change it does not
    /// [preserve](impact::Preview::preserves_consent) is asked again.
    fn observe(&mut self, current: impact::Preview) {
        let (kept, current) = match self.approval {
            Approval::Granted => {
                let current = self.preview.keeping_waits(current);
                let waits = self.preview.waiting_again(&current);
                (waits.covers(&current), current)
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
    began: Instant,
    deadline: Instant,
    expires_at_unix_ms: u64,
}

impl Lifetime {
    fn from_now(duration: Duration) -> Self {
        let began = Instant::now();
        Self {
            began,
            deadline: began + duration,
            expires_at_unix_ms: now_ms().saturating_add(duration.as_millis() as u64),
        }
    }

    /// The deadline stands still while the computer sleeps, but the wall clock
    /// an answer is checked against does not. A review still open after a sleep
    /// can be answered for the time it has left.
    fn keep_answerable(&mut self) {
        let left = self.deadline.saturating_duration_since(Instant::now());
        let now = now_ms();
        if !left.is_zero() && now >= self.expires_at_unix_ms {
            self.expires_at_unix_ms = now.saturating_add(left.as_millis() as u64);
        }
    }
}

/// The waiting update's message: which turns it still waits for.
fn finishing_message(preview: &impact::Preview) -> String {
    preview
        .finishing_summary()
        .unwrap_or_else(|| "Waiting for the confirmed chats to finish".into())
}

/// Why a confirmed update was not installed when its turns kept running past
/// [`DRAIN_LIMIT`]: their names, and that nothing was interrupted.
fn drain_expired(preview: &impact::Preview, limit: Duration, held: bool) -> UpdateError {
    let finishing = preview
        .finishing_summary()
        .unwrap_or_else(|| "chats still finishing their work".into());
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
    mut review_notice: Option<String>,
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
    // Since when a confirmed wait has only seen a chat or terminal on its way
    // out or in.
    let mut passing: Option<Instant> = None;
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
                // The windows still hold back what was sent since the answer.
                expiry = Lifetime::from_now(lifetime.min(CONFIRMATION_LIFETIME));
            }
            _ => {}
        }
        // While the computer sleeps only the clock that answers are held to
        // goes on. A review nobody can answer is over; a confirmed wait goes on
        // and can still be told to interrupt.
        if review.approval == Approval::Granted {
            expiry.keep_answerable();
        }
        if Instant::now() >= expiry.deadline
            || review.approval == Approval::Required && now_ms() >= expiry.expires_at_unix_ms
        {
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
                    // Before the review that needs a new answer is published,
                    // so that it says when it ends and new turns go on.
                    if review.approval == Approval::Required && draining.take().is_some() {
                        park_idle_approved = None;
                        clear_park_idle_approval(state, &job.id);
                        expiry = Lifetime::from_now(lifetime.min(CONFIRMATION_LIFETIME));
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
            let (phase, default_message) = review.approval.publication();
            let message = match review.approval {
                Approval::Granted => finishing_message(&review.preview),
                Approval::Required => review_notice
                    .clone()
                    .unwrap_or_else(|| default_message.to_owned()),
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
                        review_notice = None;
                        review.approval = Approval::Granted;
                        // Hold new turns from now, not after the next look.
                        continue;
                    }
                    Choice::StopListed { .. } => {
                        if let Some(approved) = park_idle_match {
                            review_notice = None;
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
        // Closing a reviewed chat blocks the update until its provider is gone.
        // Such a look neither withdraws the answer nor lets the update go on;
        // the next one without the blocker is compared as any other.
        if initial_review
            && review.approval == Approval::Granted
            && review
                .preview
                .daemon
                .as_ref()
                .zip(current.daemon.as_ref())
                .is_some_and(|(reviewed, seen)| reviewed.only_passing_blockers_added(seen))
            && passing.get_or_insert_with(Instant::now).elapsed() < passing_blocker_limit()
        {
            thread::sleep(decision_poll());
            continue;
        }
        passing = None;
        if !review.can_finish_review(&current) {
            let unattended =
                review.approval == Approval::Required && expiry.began.elapsed() >= REVIEW_ATTENDED;
            let answer = state.join(format!("{}.{}.decision", job.id, review.nonce));
            // An answer is taken up as soon either way.
            for _ in 0..if unattended { 20 } else { 1 } {
                thread::sleep(decision_poll());
                if answer.exists() || check_review_closed(state, job).is_err() {
                    break;
                }
            }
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
    let mut expiry = Lifetime::from_now(CONFIRMATION_LIFETIME);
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
        expiry.keep_answerable();
        if Instant::now() >= expiry.deadline {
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
                expires_at_unix_ms: expiry.expires_at_unix_ms,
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
mod tests;
