//! `cagents work new`: makes a worktree as the New worktree dialog does.
//!
//! The daemon makes it, as it does for a window on another computer: it keeps
//! the journal that settles a creation cut short and knows where worktrees
//! go, and it finishes one whose command was stopped. A command stopped
//! midway so leaves a whole worktree, at most without its setup.
use super::super::format::{plain, program, shell_word};
use super::*;
use cagents::{
    model::{OperationId, ProjectKind},
    process::ProcessFailure,
    repository::{
        CreateWorktreeRequest, ValidationError, WorktreeCreationOutcome, WorktreeInput,
        WorktreeOperationReport, WorktreeOperationState, WorktreeRecord, WorktreeSetupIntent,
    },
    workspace_model::{ModelProject, primary_checkout},
    worktree_creation::{FOLLOW, Progress, Refusal, Reply, Request as Step, Setup},
    worktree_setup::SkippedCopy,
};

/// What the daemon answers from the repository alone.
const STEP_TIMEOUT: Duration = Duration::from_secs(45);
/// Looks for the branch on each remote.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// Copies up to ten thousand files.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

pub(super) fn new(
    arguments: NewArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    // An unset variable, say, which must not quietly mean the default branch.
    if arguments
        .base
        .as_ref()
        .is_some_and(|base| base.trim().is_empty())
    {
        return Err(AppError::new(
            "usage",
            "--base is empty. Name what the branch starts from, or leave --base out for the default branch",
        ));
    }
    let mut daemon = Daemon::connect(context, true)?;
    let repository = project(&mut daemon, arguments.project)?;
    let client = &mut daemon.client;
    let setup = if arguments.no_setup {
        None
    } else {
        configured_setup(client, &repository)?
    };
    let input = WorktreeInput {
        repository: repository.clone(),
        input: arguments.branch,
        base: arguments.base.unwrap_or_default(),
        // The daemon's own setting says where.
        managed_directory: String::new(),
        destination: String::new(),
        operation_id: OperationId::new(),
    };
    let mut request = resolve(client, input)?;
    request.setup_intent = match &setup {
        Some(setup) => Some(WorktreeSetupIntent {
            primary: Some(setup.primary.clone()),
            plan: Some(setup.plan.clone()),
            ..Default::default()
        }),
        None => arguments.no_setup.then(|| WorktreeSetupIntent {
            skip: true,
            ..Default::default()
        }),
    };
    let report = create(client, &request)?;
    let (worktree, warnings) = made(report, request.branch.as_str())?;
    let warnings: Vec<_> = warnings.iter().map(warning).collect();
    // Standard output is the path's alone.
    if human_output() {
        for warning in &warnings {
            eprintln!("cagents: {}", plain(warning));
        }
    }
    let outcome = match &setup {
        Some(setup) => set_up(client, request.operation_id, setup, &worktree.path),
        None if arguments.no_setup => SetupOutcome::of(SetupStatus::Skipped),
        None => SetupOutcome::of(SetupStatus::None),
    };
    // Whether the branch is new, and what it started from, are left out: the
    // daemon doesn't say, and the request can't, as `origin/x` checks out a
    // local `x` with commits of its own.
    let data = json!({
        "path": worktree.path,
        "branch": request.branch.as_str(),
        "head": worktree.head_oid,
        "project": repository,
        "warnings": warnings,
        "setup": outcome,
    });
    let primary = setup.as_ref().map(|setup| setup.primary.as_path());
    let next = outcome.next(&worktree.path, primary.unwrap_or(&repository), context);
    if outcome.status == SetupStatus::Failed {
        return Err(AppError {
            kind: "work_new_setup_failed",
            message: format!(
                "Created {}, but its setup failed: {}",
                plain(&worktree.path.display().to_string()),
                next.unwrap_or_default()
            ),
            details: Some(data),
        });
    }
    if human_output() {
        if let (Some(copied), Some(left_out)) = (&outcome.copied, &outcome.left_out)
            && !left_out.is_empty()
        {
            eprintln!(
                "cagents: Setup copied {} files and left out {}; `--json` says which and why",
                copied.len(),
                left_out.len()
            );
        }
        if let Some(next) = next {
            eprintln!("cagents: {next}");
        }
    }
    Ok(CommandOutput {
        command: "work.new",
        human: worktree.path.display().to_string(),
        data,
    })
}

/// The repository key of the open Git project `given` names, or else of the
/// one containing the current directory.
fn project(daemon: &mut Daemon, given: Option<PathBuf>) -> Result<PathBuf, AppError> {
    let refused = |message: String| AppError::new("target", message);
    let Some(given) = given else {
        return daemon.here()?.ok_or_else(|| {
            refused(if cagents::device::is_remote() {
                "Say with --project which of the device's projects to make the worktree in".into()
            } else {
                format!(
                    "No open Git project contains this directory. Open it with `{} project open .`, or pass --project",
                    program()
                )
            })
        });
    };
    let given = super::super::project_argument(given)?;
    let (_, projects) = daemon
        .client
        .read_workspace_projects()
        .map_err(protocol_error)?;
    named(&projects, &given, !cagents::device::is_remote()).map_err(refused)
}

/// The open Git project `given` names: by its name, its repository key, or a
/// path in it. A path on another computer can only be matched by its text.
fn named(projects: &[ModelProject], given: &Path, local: bool) -> Result<PathBuf, String> {
    let repository = if projects.iter().any(|project| project.repository == given) {
        Some(given.to_owned())
    } else if given.is_relative() {
        Some(cagents::project_location::named(projects, given)?)
    } else if local {
        cagents::project_location::place_among(given, projects).project
    } else {
        projects
            .iter()
            .map(|project| &project.repository)
            .filter(|repository| given.starts_with(primary_checkout(repository)))
            .max_by_key(|repository| primary_checkout(repository).components().count())
            .cloned()
    };
    let project = repository
        .and_then(|repository| {
            projects
                .iter()
                .find(|project| project.repository == repository)
        })
        .ok_or_else(|| format!("No open project contains {}", given.display()))?;
    if project.kind != ProjectKind::Git {
        return Err(format!("{} is not a Git project", project.name));
    }
    Ok(project.repository.clone())
}

/// Why a step has no usable answer.
#[derive(Debug)]
enum Failure {
    /// The daemon refused it or never got it, so it did nothing.
    Refused(AppError),
    /// It may have been carried out.
    Lost(AppError),
}

impl From<Failure> for AppError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Refused(error) | Failure::Lost(error) => error,
        }
    }
}

/// Asks the daemon for one step.
fn ask(client: &mut ControlClient, step: &Step, within: Duration) -> Result<Reply, Failure> {
    let step = step
        .encode()
        .map_err(|error| Failure::Refused(AppError::new("work_new_refused", error)))?;
    answer(client.worktree_creation(step, within))
}

fn answer(reply: Result<Option<String>, ControlError>) -> Result<Reply, Failure> {
    match reply {
        Ok(Some(reply)) => {
            Reply::decode(&reply).map_err(|error| Failure::Lost(AppError::new("protocol", error)))
        }
        Ok(None) => Err(Failure::Refused(AppError::new(
            "unsupported",
            "The running background service is older than this command. Restart cagents to update it",
        ))),
        Err(ControlError::NotSent(error)) => Err(Failure::Refused(protocol_error(*error))),
        Err(error) => {
            // A fault inside the daemon says nothing about how far it got.
            let refused = matches!(
                &error,
                ControlError::Remote { code, .. } if *code != ProtocolErrorCode::Internal
            );
            let error = protocol_error(error);
            Err(if refused {
                Failure::Refused(error)
            } else {
                Failure::Lost(error)
            })
        }
    }
}

fn unexpected() -> AppError {
    AppError::new("protocol", "Unexpected answer about the new worktree")
}

/// What `.cagents/worktree.toml` asks for. One that can't be read is refused
/// before anything is made.
fn configured_setup(
    client: &mut ControlClient,
    repository: &Path,
) -> Result<Option<Setup>, AppError> {
    let step = Step::Project {
        repository: repository.to_owned(),
    };
    let Reply::Project(project) = ask(client, &step, STEP_TIMEOUT)? else {
        return Err(unexpected());
    };
    project.setup.map_err(|error| {
        AppError::new(
            "work_setup",
            format!("{error}. Nothing was created. Fix it, or leave setup out with --no-setup"),
        )
    })
}

fn resolve(
    client: &mut ControlClient,
    input: WorktreeInput,
) -> Result<CreateWorktreeRequest, AppError> {
    let step = Step::Resolve {
        input,
        consent: None,
    };
    let Reply::Resolved(resolved) = ask(client, &step, RESOLVE_TIMEOUT)? else {
        return Err(unexpected());
    };
    resolved.map(|request| *request).map_err(refusal)
}

/// Why nothing was started. A branch that has a worktree already says where
/// in the details too, for a script that wants to go there.
fn refusal(refusal: Refusal) -> AppError {
    let message = refusal.to_string();
    match refusal {
        Refusal::Invalid(ValidationError::BranchCheckedOut {
            branch,
            path,
            missing,
        }) => AppError {
            kind: "work_new_checked_out",
            message,
            details: Some(json!({ "branch": branch, "path": path, "missing": missing })),
        },
        _ => AppError::new("work_new_refused", message),
    }
}

/// Starts the creation and waits for its end.
fn create(
    client: &mut ControlClient,
    request: &CreateWorktreeRequest,
) -> Result<WorktreeOperationReport, AppError> {
    let mut within = STEP_TIMEOUT;
    let mut step = Step::Start {
        request: Box::new(request.clone()),
        consent: None,
        issue: None,
    };
    let mut started = false;
    loop {
        let progress = match ask(client, &step, within) {
            Ok(Reply::Progress(progress)) => progress,
            Ok(_) => return Err(unanswered(unexpected())),
            Err(failure) => return Err(interrupted(failure, started)),
        };
        started = true;
        let seen = match progress {
            Progress::Finished(report) => return Ok(*report),
            Progress::Unknown => {
                return Err(AppError::new(
                    "work_new_failed",
                    "The background service has no record of the request, so nothing was created",
                ));
            }
            Progress::Running(seen) => seen,
        };
        within = FOLLOW + Duration::from_secs(30);
        step = Step::Follow {
            operation: request.operation_id,
            seen,
        };
    }
}

/// A creation whose request failed. Only a start that was refused is known to
/// have made nothing: one that has `started` goes on without this command.
fn interrupted(failure: Failure, started: bool) -> AppError {
    match failure {
        Failure::Refused(error) if !started => error,
        Failure::Refused(error) | Failure::Lost(error) => unanswered(error),
    }
}

fn unanswered(error: AppError) -> AppError {
    AppError::new(
        "work_new_unanswered",
        format!(
            "{}. The worktree may still be created. Look for it in `{} work list` before you try again",
            error.message.trim_end_matches('.'),
            program()
        ),
    )
}

/// The worktree a finished creation made, and what went wrong beside it.
fn made(
    report: WorktreeOperationReport,
    branch: &str,
) -> Result<(WorktreeRecord, Vec<ProcessFailure>), AppError> {
    let WorktreeOperationReport {
        state,
        outcome,
        detail,
        ..
    } = report;
    match (state, outcome) {
        (
            WorktreeOperationState::Created,
            Some(WorktreeCreationOutcome::Created { worktree, warnings }),
        ) => Ok((worktree, warnings)),
        // A request refused before it was written down is malformed, too.
        (WorktreeOperationState::NotCreated | WorktreeOperationState::MalformedPayload, _) => {
            Err(AppError::new(
                "work_new_failed",
                format!("No worktree was created for {branch}: {detail}"),
            ))
        }
        // Refused before it did anything. The journal still holds an earlier
        // one, which may be under way or have made a worktree that exists.
        (WorktreeOperationState::LeaseConflict, _) => Err(AppError::new(
            "work_new_failed",
            format!(
                "Nothing was created for {branch}. An earlier creation of the same worktree hasn't ended, or its worktree still exists. Look for it in `{} work list`",
                program()
            ),
        )),
        _ => Err(AppError::new(
            "work_new_unconfirmed",
            format!(
                "It isn't known whether the worktree for {branch} was created: {detail}. Look for it in `{} work list` before you try again",
                program()
            ),
        )),
    }
}

/// Worded as the app's notice, which says first that a base couldn't be
/// fetched and the last copy of it was used.
fn warning(failure: &ProcessFailure) -> String {
    match failure.stderr_reason() {
        Some(reason) => format!("{}: {reason}", failure.message),
        None => failure.message.clone(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum SetupStatus {
    /// The project has no `.cagents/worktree.toml`.
    None,
    /// Left out with --no-setup.
    Skipped,
    /// Files copied, and commands run if there are any.
    Done,
    /// Files copied; the commands wait until the person trusts them.
    NeedsTrust,
    /// Files copied; the commands wait, as this can't run them on a device.
    NotRun,
    /// A cagents window took the setup on first.
    Elsewhere,
    Failed,
}

/// How a new worktree's setup went, as `--json` reports it.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct SetupOutcome {
    status: SetupStatus,
    /// This and the next two are unknown when copying failed or its answer
    /// was lost, as some files may be there.
    copied: Option<Vec<PathBuf>>,
    left_out: Option<Vec<SkippedCopy>>,
    /// Patterns that matched no file.
    missing: Option<Vec<String>>,
    /// The commands configured, run or not.
    commands: Vec<String>,
    /// What the commands printed, which a person sees as they run.
    stdout: Option<String>,
    stderr: Option<String>,
    error: Option<String>,
}

impl SetupOutcome {
    fn of(status: SetupStatus) -> Self {
        Self {
            status,
            copied: Some(Vec::new()),
            left_out: Some(Vec::new()),
            missing: Some(Vec::new()),
            commands: Vec::new(),
            stdout: None,
            stderr: None,
            error: None,
        }
    }

    /// What is left to do and how, if anything is. `work setup` works only on
    /// its own computer, so its commands here name no device.
    fn next(
        &self,
        worktree: &Path,
        primary: &Path,
        context: &ServiceRequestContext,
    ) -> Option<String> {
        let quoted = |path: &Path| shell_word(&path.to_string_lossy());
        let run = format!("`cagents work setup run {}`", quoted(worktree));
        match self.status {
            SetupStatus::None | SetupStatus::Skipped | SetupStatus::Done => None,
            SetupStatus::NeedsTrust => Some(needs_trust(
                &self.commands,
                &quoted(primary),
                &run,
                cagents::device::is_remote(),
                context.hosted_agent(),
            )),
            SetupStatus::NotRun => Some(format!(
                "Its setup commands didn't run, as this can't run them on another computer. In a terminal there, run {run}"
            )),
            SetupStatus::Elsewhere => {
                Some("A cagents window is doing its setup, so this left it alone".into())
            }
            SetupStatus::Failed => Some(set_up_again(
                self.error.as_deref().unwrap_or_default(),
                &run,
                cagents::device::is_remote(),
            )),
        }
    }
}

fn set_up_again(error: &str, run: &str, remote: bool) -> String {
    let place = if remote { " in a terminal there" } else { "" };
    format!("{error}. The worktree stays. To set it up again, run {run}{place}")
}

/// Names the commands that wait for trust, and what to run to have them run.
/// Trust is the person's to give, so an agent is told to ask.
fn needs_trust(commands: &[String], primary: &str, run: &str, remote: bool, agent: bool) -> String {
    let mut text = "Its setup commands didn't run, because they aren't trusted:".to_owned();
    for command in commands {
        text.push_str(&format!("\n  {}", plain(command)));
    }
    let place = if remote { " in a terminal there" } else { "" };
    let steps = format!(
        "read them with `cagents work setup show --project {primary}`{place} and trust them with `cagents work setup trust --project {primary}`"
    );
    text.push_str(&if agent {
        format!("\nOnly the person can trust them. Ask them to {steps}, then run {run}")
    } else {
        format!("\nTo run them, {steps}, then run {run}")
    });
    text
}

/// Copies what `setup` names into the new worktree and runs its commands,
/// which the daemon hands over only if they are trusted.
fn set_up(
    client: &mut ControlClient,
    operation: OperationId,
    setup: &Setup,
    worktree: &Path,
) -> SetupOutcome {
    let mut outcome = SetupOutcome::of(SetupStatus::Done);
    outcome.commands.clone_from(&setup.plan.commands);
    let step = Step::PrepareSetup {
        operation,
        primary: setup.primary.clone(),
        worktree: worktree.to_owned(),
        plan: setup.plan.clone(),
    };
    let (mut outcome, recipe) = prepared(outcome, ask(client, &step, PREPARE_TIMEOUT));
    match recipe {
        Some(_) if cagents::device::is_remote() => {
            outcome.status = SetupStatus::NotRun;
            outcome
        }
        Some(recipe) => run(outcome, &recipe, worktree, human_output()),
        None => outcome,
    }
}

/// What copying the files came to, and the commands to run now, if any.
fn prepared(
    mut outcome: SetupOutcome,
    reply: Result<Reply, Failure>,
) -> (SetupOutcome, Option<String>) {
    let prepared = match reply {
        Ok(Reply::SetupPrepared(prepared)) => *prepared,
        reply => {
            let error = reply.map_or_else(AppError::from, |_| unexpected());
            outcome.copied = None;
            outcome.left_out = None;
            outcome.missing = None;
            return (failed(outcome, error.message), None);
        }
    };
    outcome.copied = Some(prepared.copied);
    outcome.left_out = Some(prepared.skipped_paths);
    outcome.missing = Some(prepared.missing_patterns);
    if prepared.skipped {
        outcome.status = SetupStatus::Elsewhere;
    } else if prepared.trust_required {
        outcome.status = SetupStatus::NeedsTrust;
    } else {
        return (outcome, prepared.command);
    }
    (outcome, None)
}

fn failed(outcome: SetupOutcome, error: String) -> SetupOutcome {
    SetupOutcome {
        status: SetupStatus::Failed,
        error: Some(error),
        ..outcome
    }
}

/// Runs the commands. With `live`, what they print goes to standard error as
/// it comes, since standard output is the path's; else it is kept. They get no
/// input: this command's may be the list a script's loop reads.
fn run(mut outcome: SetupOutcome, recipe: &str, worktree: &Path, live: bool) -> SetupOutcome {
    let mut command = setup_recipe(recipe, worktree);
    command.stdin(Stdio::null());
    let status = if live {
        command.stdout(io::stderr()).status()
    } else {
        command.output().map(|output| {
            let text = |bytes: &[u8]| Some(String::from_utf8_lossy(bytes).into_owned());
            outcome.stdout = text(&output.stdout);
            outcome.stderr = text(&output.stderr);
            output.status
        })
    };
    match status {
        Ok(status) if status.success() => outcome,
        Ok(status) => failed(outcome, format!("a setup command ended with {status}")),
        Err(error) => failed(outcome, format!("couldn't start its commands: {error}")),
    }
}

#[cfg(test)]
mod tests;
