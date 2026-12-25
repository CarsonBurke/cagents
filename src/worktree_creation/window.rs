//! The steps of [`super`] for the computer this window works with: carried
//! out here, or asked of the selected device.

use super::*;
use crate::{
    device_service::{Steps, Unanswered, repository_change},
    repository::WorktreeOperationState,
    terminal_ipc::named,
};
use std::{sync::mpsc, time::Duration};

/// How soon, and at the longest, a cancelled setup is cancelled again while
/// the device hasn't answered: the first may arrive before the setup does.
const CANCEL_AGAIN: Duration = Duration::from_millis(250);
const CANCEL_AGAIN_AT_MOST: Duration = Duration::from_secs(8);

/// Follows "NAME runs an older cagents that".
const CANNOT_CREATE: &str = "can't set up and follow a new worktree for another computer";
pub(crate) const CANNOT_CHECK_OUT: &str = "can't check a pull request out for another computer";

fn ask(request: &Request, cancel: &CancellationToken) -> Result<Reply, Unanswered> {
    ask_in(&mut Steps::default(), request, cancel)
}

fn ask_in(
    steps: &mut Steps,
    request: &Request,
    cancel: &CancellationToken,
) -> Result<Reply, Unanswered> {
    let (within, cannot) = match request {
        Request::Project { .. }
        | Request::Branches { .. }
        | Request::Compare { .. }
        | Request::Trust { .. }
        | Request::Start { .. }
        | Request::Cancel { .. } => (Duration::from_secs(45), CANNOT_CREATE),
        // Looks for the branch on its remote.
        Request::Resolve { .. } => (Duration::from_secs(3 * 60), CANNOT_CREATE),
        Request::Follow { .. } => (FOLLOW + Duration::from_secs(30), CANNOT_CREATE),
        // The first one after a restart settles what the last daemon left.
        Request::Operations { .. } => (Duration::from_secs(2 * 60), CANNOT_CREATE),
        // Copies up to ten thousand files.
        Request::PrepareSetup { .. } => (Duration::from_secs(10 * 60), CANNOT_CREATE),
        // Fetch from the forge.
        Request::PreparePullRequest(_) | Request::ReconcilePullRequest(_) => {
            (Duration::from_secs(10 * 60), CANNOT_CHECK_OUT)
        }
    };
    let request = request.encode().map_err(Unanswered::Refused)?;
    let reply = steps.request_named(named::WorktreeCreation(request), within, cancel, cannot)?;
    Reply::decode(&reply).map_err(Unanswered::Refused)
}

fn unexpected<T>(_: Reply) -> Result<T, Unanswered> {
    Err(Unanswered::Refused(
        "The device gave an unexpected answer.".into(),
    ))
}

/// What the dialog shows about `repository`; `managed_directory` is this
/// window's setting, which a device answers with its own.
pub fn load_project(
    repository: &Path,
    managed_directory: String,
    cancel: &CancellationToken,
) -> Result<Project, Unanswered> {
    if !crate::device::is_remote() {
        return Ok(project(repository, managed_directory, cancel));
    }
    match ask(
        &Request::Project {
            repository: repository.to_owned(),
        },
        cancel,
    )? {
        Reply::Project(project) => Ok(*project),
        reply => unexpected(reply),
    }
}

/// The branches `repository` has, as last fetched.
pub fn load_branches(
    repository: &Path,
    cancel: &CancellationToken,
) -> Result<WorktreeRefs, String> {
    if !crate::device::is_remote() {
        return branches(repository, cancel);
    }
    match ask(
        &Request::Branches {
            repository: repository.to_owned(),
        },
        cancel,
    )? {
        Reply::Branches(branches) => Ok(*branches),
        reply => unexpected(reply).map_err(String::from),
    }
}

/// How far `commit` is ahead of and behind `with`.
pub fn compare_commits(
    repository: &Path,
    commit: &Oid,
    with: &Oid,
    cancel: &CancellationToken,
) -> Result<(u64, u64), String> {
    if !crate::device::is_remote() {
        return compare(repository, commit, with, cancel);
    }
    match ask(
        &Request::Compare {
            repository: repository.to_owned(),
            commit: commit.clone(),
            with: with.clone(),
        },
        cancel,
    )? {
        Reply::Compared { ahead, behind } => Ok((ahead, behind)),
        reply => unexpected(reply).map_err(String::from),
    }
}

pub fn trust_setup(
    primary: PathBuf,
    plan: SetupPlan,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if !crate::device::is_remote() {
        return trust(&primary, &plan, cancel);
    }
    match ask(&Request::Trust { primary, plan }, cancel)? {
        Reply::Trusted => Ok(()),
        reply => unexpected(reply).map_err(String::from),
    }
}

pub fn resolve_input(
    input: WorktreeInput,
    consent: Option<PrWorktreeCreationConsent>,
    cancel: &CancellationToken,
) -> Result<CreateWorktreeRequest, Refusal> {
    if !crate::device::is_remote() {
        return resolve(&input, consent.as_ref(), cancel);
    }
    let other = |error: Unanswered| Refusal::Other(error.to_string());
    match ask(&Request::Resolve { input, consent }, cancel).map_err(other)? {
        Reply::Resolved(resolved) => resolved.map(|request| *request),
        reply => unexpected(reply).map_err(other),
    }
}

/// Sets up the worktree `operation` created, unless a device says that
/// another window has. `cancel` stops the copying between two files, or within
/// a large one, and the answer still says how it ended. One left
/// [`Unanswered::Unreached`] is open: the device may have copied its files, but
/// nobody has heard which commands to run.
pub fn prepare_created_setup(
    operation: OperationId,
    primary: PathBuf,
    worktree: PathBuf,
    plan: SetupPlan,
    cancel: &CancellationToken,
) -> Result<SetupPreparation, Unanswered> {
    if !crate::device::is_remote() {
        return prepare_setup(&primary, &worktree, &plan, cancel).map_err(Unanswered::Refused);
    }
    let request = Request::PrepareSetup {
        operation,
        primary,
        worktree,
        plan,
    };
    // Never hung up on: the device takes that for a lost connection, and has
    // the next window set the worktree up.
    let answer = withdrawing(
        cancel,
        |answered| drop(ask(&Request::Cancel { operation }, answered)),
        || ask(&request, &CancellationToken::new()),
    );
    match answer? {
        Reply::SetupPrepared(prepared) => Ok(*prepared),
        reply => unexpected(reply),
    }
}

/// Runs `work`. Once `cancel` is, `withdraw` asks for its end over a
/// connection of its own, again and again until `work` has returned, which
/// cancels the token it is given.
fn withdrawing<T>(
    cancel: &CancellationToken,
    withdraw: impl Fn(&CancellationToken) + Sync,
    work: impl FnOnce() -> T,
) -> T {
    /// Lets the other thread go however `work` ends.
    struct Answered<'a>(&'a CancellationToken);
    impl Drop for Answered<'_> {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }

    let answered = CancellationToken::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (wake, woken) = mpsc::sync_channel(1);
            let _answered = answered.register_signal(wake.clone());
            let _cancelled = cancel.register_signal(wake);
            while !cancel.is_cancelled() && !answered.is_cancelled() {
                let _ = woken.recv();
            }
            let mut pause = CANCEL_AGAIN;
            while !answered.is_cancelled() {
                withdraw(&answered);
                // Whatever woke the wait above may still be in the channel.
                let _ = woken.recv_timeout(pause);
                pause = (pause * 2).min(CANCEL_AGAIN_AT_MOST);
            }
        });
        let _answered = Answered(&answered);
        work()
    })
}

pub fn prepare_pull_request(
    target: &CheckoutTarget,
    cancel: &CancellationToken,
) -> Result<PreparedCheckout, String> {
    if !crate::device::is_remote() {
        return pull_request::prepare(target, cancel);
    }
    match ask(&Request::PreparePullRequest(target.clone()), cancel) {
        Ok(Reply::PullRequest(prepared)) => Ok(*prepared),
        Ok(reply) => unexpected(reply).map_err(String::from),
        Err(Unanswered::Outdated(reason)) => Err(format!(
            "{reason} Until then, run \"gh pr checkout {}\" in a terminal there.",
            target.number
        )),
        Err(error) => Err(error.into()),
    }
}

/// Why [`reconcile_confirmed_pull_request`] runs to its end whatever is asked,
/// as the device said when the checkout was prepared, or nothing where it can
/// be cancelled.
pub fn checkout_runs_to_its_end() -> Option<String> {
    let device = crate::device::selected()?;
    (!repository_change::device_stops_changes()).then(|| runs_to_its_end(&device.name))
}

/// Said while the checkout runs, which updating `device` could cut short.
fn runs_to_its_end(device: &str) -> String {
    format!(
        "{device} runs an older cagents that can't cancel a checkout, so this one runs to its end. \
         Once it's done, run `cagents device update {device}`."
    )
}

/// Checks out what `plan` was confirmed for. Cancelling it leaves the checkout
/// as it was, or lets it finish where it had begun to change that.
pub fn reconcile_confirmed_pull_request(
    plan: &ExistingPrCheckoutPlan,
    cancel: &CancellationToken,
) -> Result<VerifiedPrCheckout, String> {
    if !crate::device::is_remote() {
        return reconcile_pull_request(plan, cancel);
    }
    repository_change::check_out(plan, cancel).map_err(checkout_failure)
}

/// Only its answer says how far a checkout got.
fn checkout_failure(failure: repository_change::Failure) -> String {
    match failure {
        repository_change::Failure::Failed(reason) => reason,
        repository_change::Failure::Unknown(reason) => {
            format!("{reason} The checkout may or may not have finished.")
        }
    }
}

/// The creations the selected device's journal remembers; without `settled`,
/// only those that still need a window or a person.
pub fn device_operations(settled: bool) -> Result<Vec<Operation>, Unanswered> {
    match ask(&Request::Operations { settled }, &CancellationToken::new())? {
        Reply::Operations(operations) => Ok(operations),
        reply => unexpected(reply),
    }
}

/// Starts `request` on the selected device and follows it to its end. One
/// left [`Unanswered::Unreached`] is open: the device may never have heard of
/// it, or be carrying it out still, which [`follow_on_device`] finds out once
/// the device answers again.
pub fn create_on_device(
    request: &CreateWorktreeRequest,
    consent: Option<PrWorktreeCreationConsent>,
    issue: Option<Issue>,
    generation: u64,
    cancel: &CancellationToken,
    progress: impl FnMut(WorktreeProgressStage),
) -> Result<WorktreeOperationReport, Unanswered> {
    let mut steps = Steps::default();
    create_with(
        &mut |request, cancel| ask_in(&mut steps, request, cancel),
        request,
        consent,
        issue,
        generation,
        cancel,
        progress,
    )
}

/// Follows a creation the selected device may be running to its end.
pub fn follow_on_device(
    request: &CreateWorktreeRequest,
    generation: u64,
    cancel: &CancellationToken,
    progress: impl FnMut(WorktreeProgressStage),
) -> Result<WorktreeOperationReport, Unanswered> {
    let mut steps = Steps::default();
    follow_with(
        &mut |request, cancel| ask_in(&mut steps, request, cancel),
        Progress::Running(None),
        request,
        generation,
        cancel,
        progress,
    )
}

type Ask<'a> = dyn FnMut(&Request, &CancellationToken) -> Result<Reply, Unanswered> + 'a;

fn create_with(
    ask: &mut Ask<'_>,
    request: &CreateWorktreeRequest,
    consent: Option<PrWorktreeCreationConsent>,
    issue: Option<Issue>,
    generation: u64,
    cancel: &CancellationToken,
    progress: impl FnMut(WorktreeProgressStage),
) -> Result<WorktreeOperationReport, Unanswered> {
    // Answered as soon as the device has taken it on. Hanging up on it would
    // leave open whether it starts after a cancellation has been answered.
    let started = match ask(
        &Request::Start {
            request: Box::new(request.clone()),
            consent,
            issue,
        },
        &CancellationToken::new(),
    ) {
        Ok(Reply::Progress(started)) => started,
        Ok(reply) => return unexpected(reply),
        Err(error @ Unanswered::Unreached(_)) => return Err(error),
        Err(Unanswered::Outdated(reason) | Unanswered::Refused(reason)) => {
            return Ok(not_created(request, generation, reason));
        }
    };
    follow_with(ask, started, request, generation, cancel, progress)
}

fn follow_with(
    ask: &mut Ask<'_>,
    mut progress: Progress,
    request: &CreateWorktreeRequest,
    generation: u64,
    cancel: &CancellationToken,
    mut report: impl FnMut(WorktreeProgressStage),
) -> Result<WorktreeOperationReport, Unanswered> {
    let operation = request.operation_id;
    let never = CancellationToken::new();
    let mut withdrawn = false;
    let mut seen = None;
    loop {
        match progress {
            Progress::Finished(finished) => return Ok(*finished),
            Progress::Unknown => {
                return Ok(not_created(
                    request,
                    generation,
                    format!(
                        "The request never reached {}, so nothing was created.",
                        crate::device::selected()
                            .map_or("the device", |device| device.name.as_str())
                    ),
                ));
            }
            Progress::Running(stage) => {
                if let Some(stage) = stage
                    && seen < Some(stage)
                {
                    seen = Some(stage);
                    report(stage);
                }
            }
        }
        // The cancellation closed the connection the last answer was to come
        // on, so it is passed on over a new one, and the ending awaited.
        let cancelling = !withdrawn && cancel.is_cancelled();
        withdrawn |= cancelling;
        let step = if cancelling {
            Request::Cancel { operation }
        } else {
            Request::Follow { operation, seen }
        };
        progress = match ask(&step, if withdrawn { &never } else { cancel }) {
            Ok(Reply::Progress(progress)) => progress,
            Ok(reply) => return unexpected(reply),
            Err(_) if !withdrawn && cancel.is_cancelled() => Progress::Running(seen),
            Err(error) => return Err(error),
        };
    }
}

fn not_created(
    request: &CreateWorktreeRequest,
    generation: u64,
    detail: String,
) -> WorktreeOperationReport {
    WorktreeOperationReport {
        operation_id: request.operation_id,
        generation,
        request: Some(request.clone()),
        state: WorktreeOperationState::NotCreated,
        outcome: None,
        detail,
        created_at_unix_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::{BaseRevision, ValidatedBranchName};
    use std::collections::VecDeque;

    fn request() -> CreateWorktreeRequest {
        CreateWorktreeRequest {
            repository: "/repository".into(),
            managed_root: "/repository/.worktrees".into(),
            managed_ignore_root: None,
            destination: "/repository/.worktrees/feature".into(),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::object_id("a".repeat(40)).unwrap(),
            track: false,
            operation_id: OperationId::new(),
            setup_intent: None,
            resolution_warnings: Vec::new(),
            replaces_missing: false,
        }
    }

    fn finished(request: &CreateWorktreeRequest, state: WorktreeOperationState) -> Reply {
        let mut report = not_created(request, 1, "done".into());
        report.state = state;
        Reply::Progress(Progress::Finished(Box::new(report)))
    }

    fn running(stage: WorktreeProgressStage) -> Reply {
        Reply::Progress(Progress::Running(Some(stage)))
    }

    /// Answers each step with the next of `replies`, keeping what was asked.
    struct Device {
        asked: Vec<Request>,
        replies: VecDeque<Result<Reply, Unanswered>>,
    }

    impl Device {
        fn answering(replies: impl IntoIterator<Item = Result<Reply, Unanswered>>) -> Self {
            Self {
                asked: Vec::new(),
                replies: replies.into_iter().collect(),
            }
        }

        fn ask(&mut self, request: &Request) -> Result<Reply, Unanswered> {
            self.asked.push(request.clone());
            self.replies.pop_front().expect("no further step expected")
        }
    }

    /// The older device would let an update cut the running checkout short.
    #[test]
    fn a_running_checkout_is_not_to_be_interrupted_by_an_update() {
        assert_eq!(
            runs_to_its_end("laptop"),
            "laptop runs an older cagents that can't cancel a checkout, so this one runs to its \
             end. Once it's done, run `cagents device update laptop`."
        );
    }

    #[test]
    fn a_cancelled_setup_is_withdrawn_until_the_device_answers() {
        let cancel = CancellationToken::new();
        let (withdrawn, heard) = mpsc::channel();
        let withdraw = |_: &CancellationToken| withdrawn.send(()).unwrap();
        // The device hadn't begun when the first arrived.
        let answer = withdrawing(&cancel, withdraw, || {
            assert_eq!(heard.try_recv(), Err(mpsc::TryRecvError::Empty));
            cancel.cancel();
            for _ in 0..2 {
                heard.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            "answered"
        });
        assert_eq!(answer, "answered");

        // One that nobody cancels is left alone.
        while heard.try_recv().is_ok() {}
        assert_eq!(withdrawing(&CancellationToken::new(), withdraw, || 1), 1);
        assert_eq!(heard.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn a_creation_reports_each_stage_once_and_ends_with_the_devices_report() {
        let request = request();
        let mut device = Device::answering([
            Ok(Reply::Progress(Progress::Running(None))),
            Ok(running(WorktreeProgressStage::ResolvingBase)),
            Ok(running(WorktreeProgressStage::ResolvingBase)),
            Ok(running(WorktreeProgressStage::RunningGit)),
            Ok(finished(&request, WorktreeOperationState::Created)),
        ]);
        let mut stages = Vec::new();
        let report = create_with(
            &mut |request, _| device.ask(request),
            &request,
            None,
            None,
            1,
            &CancellationToken::new(),
            |stage| stages.push(stage),
        )
        .unwrap();
        assert_eq!(report.state, WorktreeOperationState::Created);
        assert_eq!(
            stages,
            [
                WorktreeProgressStage::ResolvingBase,
                WorktreeProgressStage::RunningGit
            ]
        );
        // Each wait names what is known, so the device answers only news.
        assert_eq!(
            device.asked.last(),
            Some(&Request::Follow {
                operation: request.operation_id,
                seen: Some(WorktreeProgressStage::RunningGit),
            })
        );
    }

    #[test]
    fn cancelling_reaches_the_device_once_and_waits_for_how_it_ended() {
        let request = request();
        let operation = request.operation_id;
        let cancel = CancellationToken::new();
        let mut device = Device::answering([
            Ok(Reply::Progress(Progress::Running(None))),
            // What a wait returns once the cancellation hangs up on it.
            Err(Unanswered::Unreached("connection closed".into())),
            Ok(running(WorktreeProgressStage::RunningGit)),
            Ok(finished(&request, WorktreeOperationState::NotCreated)),
        ]);
        let mut tokens = Vec::new();
        let report = create_with(
            &mut |step, token| {
                if matches!(step, Request::Follow { seen: None, .. }) {
                    cancel.cancel();
                }
                tokens.push(token.is_cancelled());
                device.ask(step)
            },
            &request,
            None,
            None,
            1,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(report.state, WorktreeOperationState::NotCreated);
        assert_eq!(
            device.asked[2..],
            [
                Request::Cancel { operation },
                Request::Follow {
                    operation,
                    seen: Some(WorktreeProgressStage::RunningGit),
                },
            ]
        );
        // The steps after the cancellation are not hung up on by it.
        assert_eq!(tokens, [false, true, false, false]);
    }

    #[test]
    fn a_lost_connection_leaves_the_creation_open_until_the_device_answers() {
        let request = request();
        let lost = || Err(Unanswered::Unreached("lost the connection".into()));
        for replies in [
            vec![lost()],
            vec![Ok(Reply::Progress(Progress::Running(None))), lost()],
        ] {
            let mut device = Device::answering(replies);
            let ended = create_with(
                &mut |request, _| device.ask(request),
                &request,
                None,
                None,
                1,
                &CancellationToken::new(),
                |_| {},
            );
            assert_eq!(
                ended.unwrap_err(),
                Unanswered::Unreached("lost the connection".into())
            );
        }
    }

    #[test]
    fn a_refused_or_unheard_creation_settles_as_not_created() {
        let request = request();
        let mut device = Device::answering([Err(Unanswered::Refused("stopping".into()))]);
        let refused = create_with(
            &mut |request, _| device.ask(request),
            &request,
            None,
            None,
            1,
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(refused.state, WorktreeOperationState::NotCreated);
        assert_eq!(refused.detail, "stopping");

        let mut device = Device::answering([Ok(Reply::Progress(Progress::Unknown))]);
        let unheard = follow_with(
            &mut |request, _| device.ask(request),
            Progress::Running(None),
            &request,
            1,
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(unheard.state, WorktreeOperationState::NotCreated);
        assert_eq!(unheard.request.as_ref(), Some(&request));
    }

    #[test]
    fn requests_and_replies_survive_the_wire() {
        let request = request();
        let start = Request::Start {
            request: Box::new(request.clone()),
            consent: None,
            issue: Some(Issue {
                id: "2b498c52-7dc7-4c76-ad59-dfc488c40111".into(),
                identifier: "ENG-123".into(),
            }),
        };
        assert_eq!(Request::decode(&start.encode().unwrap()), Ok(start));
        let reply = finished(&request, WorktreeOperationState::Created);
        assert_eq!(Reply::decode(&reply.encode().unwrap()), Ok(reply));
        let refused = Reply::Resolved(Err(Refusal::Invalid(ValidationError::DestinationOccupied)));
        assert_eq!(Reply::decode(&refused.encode().unwrap()), Ok(refused));
    }
}
