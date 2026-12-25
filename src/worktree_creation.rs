//! Creating a worktree, and what a window asks about one, on the computer the
//! window works with.
//!
//! A window on this computer runs the creation itself, against the journal in
//! its own session. A device window hands the same steps to the device's
//! daemon, which keeps the journal there: a creation belongs to the computer
//! it runs on, so it outlives the window, the link and a restart of the
//! daemon, and any window on that computer can find out how it ended.
//!
//! [`Request`] and [`Reply`] cross the wire as JSON inside
//! [`WorktreeCreation`](crate::terminal_ipc::named::WorktreeCreation), like
//! [`crate::device_service::Operation::Repository`] does: these types omit
//! optional fields, which the frames' own encoding cannot.

use crate::{
    git_lock,
    linear::IssuePreview,
    model::OperationId,
    process::{ProcessFailure, ProcessFailureKind},
    pull_request_checkout::{self as pull_request, CheckoutTarget, PreparedCheckout},
    repository::{
        CancellationToken, CreateWorktreeRequest, ExistingPrCheckoutPlan, Oid,
        PrWorktreeCreationConsent, RepositoryError, RepositoryService, ValidationError,
        VerifiedPrCheckout, WorktreeCreationOutcome, WorktreeInput, WorktreeOperationReport,
        WorktreeProgressStage, WorktreeRefs,
    },
    worktree_setup::{self, SetupPlan, SetupPreparation},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(feature = "ui")]
mod window;
#[cfg(feature = "ui")]
pub use window::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// What the creation dialog shows about a repository before anything is
    /// typed. Changes nothing.
    Project {
        repository: PathBuf,
    },
    /// The branches the dialog says what a request would create from. Asks no
    /// remote, and changes nothing.
    Branches {
        repository: PathBuf,
    },
    /// How far one commit of a repository is from another.
    Compare {
        repository: PathBuf,
        commit: Oid,
        with: Oid,
    },
    /// Records that the person, or an agent with Full approvals, approved this
    /// exact setup plan.
    Trust {
        primary: PathBuf,
        plan: SetupPlan,
    },
    /// Withdraws what [`Request::Trust`] recorded.
    Untrust {
        primary: PathBuf,
    },
    /// Turns what a person typed into an exact request, without starting it.
    /// The daemon's own setting replaces the input's managed directory.
    Resolve {
        input: WorktreeInput,
        consent: Option<PrWorktreeCreationConsent>,
    },
    /// Starts a resolved creation. Asking again for one already started
    /// answers how it is going, so a lost reply can be asked for again.
    Start {
        request: Box<CreateWorktreeRequest>,
        consent: Option<PrWorktreeCreationConsent>,
        /// The Linear issue to link the worktree to once it exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue: Option<Issue>,
    },
    /// Answers once the creation gets past `seen` or finishes, or after
    /// [`FOLLOW`] without either.
    Follow {
        operation: OperationId,
        seen: Option<WorktreeProgressStage>,
    },
    Cancel {
        operation: OperationId,
    },
    /// The creations this computer's journal remembers, the running ones and
    /// those that need a person first.
    Operations {
        /// Also those that are over and need nobody.
        settled: bool,
    },
    /// Copies the files a plan names into the worktree `operation`
    /// created. Whoever asks first gets to run a trusted plan's commands: later
    /// ones are told that the setup was skipped.
    PrepareSetup {
        operation: OperationId,
        primary: PathBuf,
        worktree: PathBuf,
        plan: SetupPlan,
    },
    /// What checking a pull request out would do. It adds the pull request's
    /// source as a remote where none names it. If an earlier checkout of it was
    /// interrupted, it first finishes updating that worktree's files and
    /// unlocks it. It changes no other checkout.
    PreparePullRequest(CheckoutTarget),
    /// Brings a confirmed existing checkout to the pull request's head.
    ReconcilePullRequest(Box<ExistingPrCheckoutPlan>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Project(Box<Project>),
    Branches(Box<WorktreeRefs>),
    Compared {
        ahead: u64,
        behind: u64,
    },
    Trusted,
    Untrusted {
        /// Whether any approval was recorded.
        revoked: bool,
    },
    Resolved(Result<Box<CreateWorktreeRequest>, Refusal>),
    Progress(Progress),
    Operations(Vec<Operation>),
    SetupPrepared(Box<SetupPreparation>),
    PullRequest(Box<PreparedCheckout>),
    Reconciled(Box<VerifiedPrCheckout>),
}

/// The Linear issue a worktree is made for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// Linear's own ID, which outlasts a move to another team.
    pub id: String,
    /// What a person calls it, such as `ENG-123`.
    pub identifier: String,
}

impl From<&IssuePreview> for Issue {
    fn from(issue: &IssuePreview) -> Self {
        Self {
            id: issue.id.clone(),
            identifier: issue.identifier.clone(),
        }
    }
}

/// How long the daemon holds a [`Request::Follow`] with nothing to say. One
/// idle exchange a minute costs a slow link nothing, and notices a link that
/// died without saying so.
pub const FOLLOW: std::time::Duration = std::time::Duration::from_secs(60);

/// The most creations [`Request::Operations`] answers with, and about how
/// many bytes of them.
pub const MAX_OPERATIONS: usize = 256;
pub const MAX_OPERATIONS_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Progress {
    Running(Option<WorktreeProgressStage>),
    Finished(Box<WorktreeOperationReport>),
    /// This computer never started the creation.
    Unknown,
}

/// A creation in a computer's journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Running {
        request: Box<CreateWorktreeRequest>,
        generation: u64,
        stage: Option<WorktreeProgressStage>,
    },
    Finished {
        report: Box<WorktreeOperationReport>,
        /// The setup its request asks for has not begun: the window that
        /// started it went away.
        setup_waits: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// Where this computer's settings put a new worktree, relative to the
    /// repository unless absolute.
    pub managed_directory: String,
    /// The repository's `.cagents/worktree.toml`, or why it can't be used.
    pub setup: Result<Option<Setup>, String>,
}

/// What `.cagents/worktree.toml` resolved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    pub primary: PathBuf,
    pub plan: SetupPlan,
    pub trusted: bool,
}

/// Why a creation could not be resolved, keeping apart what a person can
/// correct in the field they typed it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    Invalid(ValidationError),
    Other(String),
}

impl From<RepositoryError> for Refusal {
    fn from(error: RepositoryError) -> Self {
        match error {
            RepositoryError::Validation(invalid) => Self::Invalid(invalid),
            error => Self::Other(error.to_string()),
        }
    }
}

impl From<ValidationError> for Refusal {
    fn from(error: ValidationError) -> Self {
        Self::Invalid(error)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Worded as the error it came from.
            Self::Invalid(error) => error.fmt(formatter),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

impl Request {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(unencodable)
    }

    pub fn decode(request: &str) -> Result<Self, String> {
        serde_json::from_str(request).map_err(|error| error.to_string())
    }

    /// Whether carrying it out writes to a repository on this computer.
    pub fn changes(&self) -> bool {
        match self {
            Self::Project { .. }
            | Self::Branches { .. }
            | Self::Compare { .. }
            | Self::Resolve { .. }
            | Self::Follow { .. }
            | Self::Operations { .. } => false,
            Self::Trust { .. }
            | Self::Untrust { .. }
            | Self::Start { .. }
            | Self::Cancel { .. }
            | Self::PrepareSetup { .. }
            // Adds a remote, and finishes an interrupted checkout.
            | Self::PreparePullRequest(_)
            | Self::ReconcilePullRequest(_) => true,
        }
    }
}

impl Reply {
    /// The reply with each [`ProcessFailure::without_credentials`]: what a
    /// program printed goes to the window as the window would show it.
    pub fn without_credentials(self) -> Self {
        match self {
            Self::Resolved(resolved) => {
                Self::Resolved(resolved.map(|request| Box::new(request.without_credentials())))
            }
            Self::Progress(progress) => Self::Progress(progress.without_credentials()),
            Self::Operations(operations) => Self::Operations(
                operations
                    .into_iter()
                    .map(Operation::without_credentials)
                    .collect(),
            ),
            reply @ (Self::Project(_)
            | Self::Branches(_)
            | Self::Compared { .. }
            | Self::Trusted
            | Self::Untrusted { .. }
            | Self::SetupPrepared(_)
            | Self::PullRequest(_)
            | Self::Reconciled(_)) => reply,
        }
    }

    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(unencodable)
    }

    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }
}

impl Progress {
    fn without_credentials(self) -> Self {
        match self {
            Self::Finished(report) => Self::Finished(Box::new(report.without_credentials())),
            progress @ (Self::Running(_) | Self::Unknown) => progress,
        }
    }
}

impl Operation {
    fn without_credentials(self) -> Self {
        match self {
            Self::Running {
                request,
                generation,
                stage,
            } => Self::Running {
                request: Box::new(request.without_credentials()),
                generation,
                stage,
            },
            Self::Finished {
                report,
                setup_waits,
            } => Self::Finished {
                report: Box::new(report.without_credentials()),
                setup_waits,
            },
        }
    }
}

/// JSON is text, so the one thing it can't carry is a path that isn't.
fn unencodable(error: serde_json::Error) -> String {
    format!("A path here isn't valid UTF-8, which cagents can't send to another computer: {error}")
}

/// Links the worktree `report` says was created to `issue`, before anything
/// starts in it. One that can't be linked exists all the same, so that is a
/// warning beside it.
pub fn link(report: &mut WorktreeOperationReport, issue: &Issue) {
    let Some(WorktreeCreationOutcome::Created { worktree, warnings }) = &mut report.outcome else {
        return;
    };
    if let Err(error) = crate::linear::context::link_at(&worktree.path, &issue.id, None) {
        warnings.push(ProcessFailure {
            kind: ProcessFailureKind::Io,
            program: "cagents".into(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: format!("It isn't linked to {}: {error}", issue.identifier),
            started: false,
        });
    }
}

/// The dialog's facts about `repository` on this computer.
pub fn project(
    repository: &Path,
    managed_directory: String,
    cancel: &CancellationToken,
) -> Project {
    Project {
        managed_directory,
        setup: setup(repository, cancel),
    }
}

pub fn branches(repository: &Path, cancel: &CancellationToken) -> Result<WorktreeRefs, String> {
    RepositoryService::system("git")
        .worktree_refs(repository, cancel)
        .map_err(|error| error.to_string())
}

/// How many commits `commit` has that `with` lacks, and the other way around.
pub fn compare(
    repository: &Path,
    commit: &Oid,
    with: &Oid,
    cancel: &CancellationToken,
) -> Result<(u64, u64), String> {
    RepositoryService::system("git")
        .ahead_behind_here(repository, commit, with, cancel)
        .map_err(|error| error.to_string())
}

fn setup(repository: &Path, cancel: &CancellationToken) -> Result<Option<Setup>, String> {
    if !repository.exists() {
        return Ok(None);
    }
    let Some(primary) = git_lock::primary_checkout(repository, cancel)? else {
        return Ok(None);
    };
    let Some(plan) = worktree_setup::load(&primary).map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let trusted =
        worktree_setup::is_trusted(&primary, &plan, cancel).map_err(|error| error.to_string())?;
    Ok(Some(Setup {
        primary,
        plan,
        trusted,
    }))
}

pub fn trust(primary: &Path, plan: &SetupPlan, cancel: &CancellationToken) -> Result<(), String> {
    worktree_setup::trust(primary, plan, cancel).map_err(|error| error.to_string())
}

pub fn untrust(primary: &Path, cancel: &CancellationToken) -> Result<bool, String> {
    worktree_setup::untrust(primary, cancel).map_err(|error| error.to_string())
}

pub fn resolve(
    input: &WorktreeInput,
    consent: Option<&PrWorktreeCreationConsent>,
    cancel: &CancellationToken,
) -> Result<CreateWorktreeRequest, Refusal> {
    if !has_repository(&input.repository) {
        return Err(Refusal::Other(
            "This project has no Git repository to add a worktree to.".into(),
        ));
    }
    pull_request::resolve_request(input, consent, cancel).map_err(Refusal::from)
}

/// Whether `folder` still has a repository. Git would find the one around a
/// folder whose `.git` just went, and add the worktree to that.
fn has_repository(folder: &Path) -> bool {
    match crate::project_location::recorded_repository(folder) {
        Ok(Some(_)) => true,
        // A linked worktree's, or one kept elsewhere.
        Ok(None) => crate::project_location::git_directories(folder).is_some(),
        Err(_) => false,
    }
}

pub fn prepare_setup(
    primary: &Path,
    worktree: &Path,
    plan: &SetupPlan,
    cancel: &CancellationToken,
) -> Result<SetupPreparation, String> {
    worktree_setup::prepare(primary, worktree, plan, false, cancel)
        .map_err(|error| error.to_string())
}

pub fn reconcile_pull_request(
    plan: &ExistingPrCheckoutPlan,
    cancel: &CancellationToken,
) -> Result<VerifiedPrCheckout, String> {
    RepositoryService::system("git")
        .reconcile_existing_pr_checkout(plan, cancel)
        .map_err(|error| error.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::WorktreeId,
        repository::{
            BaseRevision, DestinationResidualState, ValidatedBranchName, WorktreeLock,
            WorktreeOperationState, WorktreeRecord, WorktreeResidualState,
        },
        worktree_setup::{TrustReply, TrustRequest},
    };

    /// Every reply that carries a process's failure, each place it can be.
    fn replies(stderr: &[u8]) -> Vec<Reply> {
        let failure = || ProcessFailure {
            kind: ProcessFailureKind::Exit,
            program: "git".into(),
            exit_code: Some(128),
            signal: None,
            stdout: Vec::new(),
            stderr: stderr.to_vec(),
            message: "process exited with status 128".into(),
            started: true,
        };
        let operation_id: OperationId =
            serde_json::from_str("\"2b498c52-7dc7-4c76-ad59-dfc488c40111\"").unwrap();
        let request = CreateWorktreeRequest {
            repository: "/repository".into(),
            managed_root: "/repository/.worktrees".into(),
            managed_ignore_root: None,
            destination: "/repository/.worktrees/feature".into(),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::object_id("a".repeat(40)).unwrap(),
            track: false,
            operation_id,
            setup_intent: None,
            resolution_warnings: vec![failure(), failure()],
            replaces_missing: false,
        };
        let report = |state, outcome| {
            Box::new(WorktreeOperationReport {
                operation_id,
                generation: 1,
                request: Some(request.clone()),
                state,
                outcome: Some(outcome),
                detail: "done".into(),
                created_at_unix_ms: 0,
            })
        };
        let created = || {
            report(
                WorktreeOperationState::Created,
                WorktreeCreationOutcome::Created {
                    worktree: WorktreeRecord {
                        id: serde_json::from_str::<WorktreeId>(
                            "\"2b498c52-7dc7-4c76-ad59-dfc488c40112\"",
                        )
                        .unwrap(),
                        path: request.destination.clone(),
                        created_at_unix_ms: None,
                        head_oid: None,
                        branch: Some("refs/heads/feature".into()),
                        detached: false,
                        bare: false,
                        lock: WorktreeLock {
                            locked: false,
                            reason: None,
                        },
                        prunable_reason: None,
                    },
                    warnings: vec![failure()],
                },
            )
        };
        let not_created = report(
            WorktreeOperationState::NotCreated,
            WorktreeCreationOutcome::NotCreated { failure: failure() },
        );
        let unknown = report(
            WorktreeOperationState::OutcomeUnknown,
            WorktreeCreationOutcome::OutcomeUnknown {
                failure: failure(),
                residual: WorktreeResidualState {
                    branch_exists: true,
                    registered_worktree: None,
                    destination: DestinationResidualState::Absent,
                },
            },
        );
        vec![
            Reply::Resolved(Ok(Box::new(request.clone()))),
            Reply::Progress(Progress::Finished(created())),
            Reply::Progress(Progress::Finished(not_created)),
            Reply::Progress(Progress::Finished(unknown)),
            Reply::Operations(vec![
                Operation::Running {
                    request: Box::new(request.clone()),
                    generation: 1,
                    stage: None,
                },
                Operation::Finished {
                    report: created(),
                    setup_waits: true,
                },
            ]),
        ]
    }

    #[test]
    fn every_reply_quotes_a_process_as_a_window_shows_it() {
        let printed =
            b"From \xff\nfatal: unable to access 'https://user:made-up@example.invalid/a.git/'\n";
        let shown =
            b"From \xff\nfatal: unable to access 'https://[redacted]@example.invalid/a.git/'\n";
        for (printed, shown) in replies(printed).into_iter().zip(replies(shown)) {
            assert_eq!(printed.without_credentials(), shown);
        }
        for ordinary in replies(b"Receiving: 10%\rdone\tin \xff\n\nfatal: no such ref\nno end") {
            assert_eq!(ordinary.clone().without_credentials(), ordinary);
        }
    }

    #[test]
    fn a_folder_without_a_repository_gets_no_worktree_of_the_one_around_it() {
        let directory = tempfile::tempdir().unwrap();
        let around = directory.path().canonicalize().unwrap();
        let folder = around.join("notes");
        std::fs::create_dir(&folder).unwrap();
        let init = |path: &Path| {
            let status = std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(path)
                .status()
                .unwrap();
            assert!(status.success());
        };
        init(&around);
        let input = WorktreeInput {
            repository: folder.clone(),
            input: "topic".into(),
            base: "HEAD".into(),
            managed_directory: ".worktrees".into(),
            destination: String::new(),
            operation_id: OperationId::new(),
        };
        assert!(matches!(
            resolve(&input, None, &CancellationToken::new()),
            Err(Refusal::Other(reason)) if reason.contains("no Git repository")
        ));
        init(&folder);
        assert!(has_repository(&folder));
    }

    /// The command line builds without this module and sends its own types.
    #[test]
    fn the_command_line_asks_for_trust_in_the_same_words() {
        let primary = PathBuf::from("/project");
        let plan = SetupPlan {
            copy: vec![".env".into()],
            commands: vec!["make setup".into()],
            fingerprint: "abc".into(),
        };
        for (sent, request) in [
            (
                TrustRequest::Trust {
                    primary: primary.clone(),
                    plan: plan.clone(),
                },
                Request::Trust {
                    primary: primary.clone(),
                    plan,
                },
            ),
            (
                TrustRequest::Untrust {
                    primary: primary.clone(),
                },
                Request::Untrust { primary },
            ),
        ] {
            assert_eq!(sent.encode().unwrap(), request.encode().unwrap());
        }
        for (reply, read) in [
            (Reply::Trusted, TrustReply::Trusted),
            (
                Reply::Untrusted { revoked: true },
                TrustReply::Untrusted { revoked: true },
            ),
        ] {
            assert_eq!(TrustReply::decode(&reply.encode().unwrap()).unwrap(), read);
        }
    }
}
