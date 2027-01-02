//! Running a saved command from the palette: in the selected project, on the
//! open pull request or issue when the command takes one, asking inline for
//! anything else it needs, and saying where the run went or why it could not
//! start, with the way forward.
use super::super::{command_ui::send, request_failure::Failure};
use super::*;
use crate::{
    account::AccountId,
    agent_execution::State as RunState,
    command_ui::{account_label, routing_line},
    commands::{
        Accepts, Command, MAX_INPUT_BYTES, Request, Response, RunError, RunOutcome, RunRequest,
        RunSummary, RunWait, Session, Subject, SubjectKind, Summary, UnsentRun,
    },
    model::{AgentId, RunId},
};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

const SUBJECT_FIELD: &str = "palette.command.subject";
const INPUT_FIELD: &str = "palette.command.input";
const PRIMARY: &str = "palette.command.primary";

/// How long after hearing that a run waits the palette asks about it again.
/// Nothing announces that a run got its slot.
const WAIT_READ_DELAY: Duration = Duration::from_secs(2);
/// Said of a run that waited to start when the service lost track of it.
const LOST: &str = "This run can't be read anymore, so whether it started is unknown.";
/// Why, where its record is at fault. The service's own words are for the log.
const DAMAGED: &str = "Its record is missing or damaged.";

#[derive(Debug, Clone)]
pub enum Action {
    /// Runs the saved command, or asks first for what it needs.
    Choose(Uuid),
    /// Shows what the saved command would run on, to change it first.
    Ask(Uuid),
    New,
    Manage,
    /// Reads the saved commands again, after that failed.
    LoadAgain,
    Subject(String),
    Input(String),
    Submit,
    /// Returns to the list of commands.
    Back,
    Finished {
        key: Uuid,
        result: Arc<Result<Response, Failure>>,
    },
    /// Runs again on an account the routing turned down, as the user chose.
    RunAnyway(AccountId),
    /// Runs again in one of the projects that share the repository.
    InProject(PathBuf),
    OpenProject,
    OpenAccounts,
    Edit,
    /// Opens a saved command's page in the Commands view, from its row.
    EditCommand(Uuid),
    /// Runs the command as it is now, after it changed.
    RunUpdated(u64),
    /// The changed command, read to run it as it is now, for the run whose
    /// request had `key`: a reply for an earlier run, or for one gone back
    /// from, is ignored.
    Reread {
        key: Uuid,
        result: Arc<Result<Response, Failure>>,
    },
    /// Closes the palette on a run that started.
    Done,
    /// Sends the same request again, which runs it at most once.
    Retry,
    OpenAgent(AgentId),
    /// It is time to ask whether the run on screen still waits to start.
    WaitDue(RunId),
    /// The run on screen, read again while it waited to start.
    WaitRead {
        run: RunId,
        result: Arc<Result<Response, Failure>>,
    },
}

/// Where a command run from here runs, and the pull request or issue it
/// takes: the one open in the focused pane, or else the pull request of the
/// worktree.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::app) struct Context {
    pub(in crate::app) project: Option<PathBuf>,
    /// The repository `project` is a checkout of, when the sidebar has it.
    pub(in crate::app) repository: Option<PathBuf>,
    pub(in crate::app) label: Option<String>,
    pub(in crate::app) subject: Option<Subject>,
}

/// The folder a person knows the project at `repository` by, not its key.
fn project_folder(repository: &Path) -> std::borrow::Cow<'_, str> {
    crate::ui_controls::display_path(crate::workspace_model::primary_checkout(repository))
}

/// `subject` as typed for a run: a number in the project it runs in, or a
/// link.
fn typed_subject(subject: &Subject) -> String {
    subject.url().unwrap_or_else(|| subject.number.to_string())
}

/// Whether `typed` names an item only within the project it runs in.
fn is_bare_number(typed: &str) -> bool {
    typed
        .trim()
        .trim_start_matches('#')
        .bytes()
        .all(|byte| byte.is_ascii_digit())
}

fn kind_taken(accepts: Accepts) -> Option<SubjectKind> {
    match accepts {
        Accepts::Nothing => None,
        Accepts::PullRequest => Some(SubjectKind::PullRequest),
        Accepts::Issue => Some(SubjectKind::Issue),
    }
}

impl Context {
    /// What it has for a command to run on.
    fn subject_for(&self, accepts: Accepts) -> Option<&Subject> {
        self.subject
            .as_ref()
            .filter(|subject| kind_taken(accepts) == Some(subject.kind))
    }

    /// What a bare pull request or issue number belongs to, which every
    /// worktree of a project shares.
    fn numbers(&self) -> Option<&PathBuf> {
        self.repository.as_ref().or(self.project.as_ref())
    }
}

/// Which command a run is of, and how far it has got.
pub(super) type Step = (Uuid, std::mem::Discriminant<Stage>);

#[derive(Debug)]
pub(super) enum Stage {
    Asking(Option<String>),
    Running,
    /// Started, with where it went and why, named when it arrived.
    Done(Box<RunOutcome>, Option<String>),
    Refused(RunError),
    Failed(Failure),
}

/// What the palette needs of a command to run it, from the list or from a
/// definition read in full. Kept apart from both, so that neither's other
/// fields matter here.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Chosen {
    id: Uuid,
    revision: u64,
    name: String,
    accepts: Accepts,
    input_label: Option<String>,
}

impl Chosen {
    pub(in crate::app) fn from_summary(summary: &Summary) -> Self {
        Self {
            id: summary.id,
            revision: summary.revision,
            name: summary.name.clone(),
            accepts: summary.accepts,
            input_label: summary.input_label.clone(),
        }
    }

    pub(in crate::app) fn from_command(command: &Command) -> Self {
        Self {
            id: command.id,
            revision: command.revision,
            name: command.definition.name.clone(),
            accepts: command.definition.accepts,
            input_label: command.definition.input_label.clone(),
        }
    }
}

#[derive(Debug)]
pub(in crate::app) struct Flow {
    command: Chosen,
    context: Context,
    subject: String,
    input: String,
    account: Option<AccountId>,
    project: Option<PathBuf>,
    /// The request in flight, or last sent, with its idempotency key.
    last: Option<RunRequest>,
    stage: Stage,
    /// The last request, when nobody knows whether it was recorded: sent
    /// again unchanged, it runs at most once.
    unconfirmed: Option<RunRequest>,
    /// Refused for want of a project, so the one chosen next is where it
    /// runs.
    seeks_project: bool,
    /// It is on a link nobody typed, kept until its project is opened.
    held_link: bool,
    /// The agent Open agent was pressed for before this window heard of it,
    /// to open as soon as it does.
    awaited: Option<AgentId>,
    /// The next look at a run that waits to start, called off with the flow.
    wait_read: Option<iced::task::Handle>,
    /// Why the service can say no more of the run on screen, which was
    /// waiting to start when last heard of.
    lost: Option<String>,
}

impl Flow {
    pub(super) fn step(&self) -> Step {
        (self.command.id, std::mem::discriminant(&self.stage))
    }

    pub(super) fn command_id(&self) -> uuid::Uuid {
        self.command.id
    }

    /// Whether it still asks what the command needs, so that nothing has been
    /// sent for it.
    pub(super) fn is_asking(&self) -> bool {
        matches!(self.stage, Stage::Asking(_))
    }

    /// What the subject starts as: the context's, for a command that takes
    /// one of its kind.
    fn first_subject(command: &Chosen, context: &Context) -> String {
        context
            .subject_for(command.accepts)
            .map(typed_subject)
            .unwrap_or_default()
    }

    /// Whether something was typed for it and it has not started, so that
    /// leaving the palette must not lose what was typed.
    fn typed(&self) -> bool {
        !matches!(self.stage, Stage::Done(..))
            && (!self.input.is_empty()
                || self.subject != Self::first_subject(&self.command, &self.context)
                || self.holds_link())
    }

    /// Whether it is on a link that was open when it was chosen, and whose
    /// project has to be opened first. It is kept as what was typed is: the
    /// pane it came from may not be the focused one by then.
    fn holds_link(&self) -> bool {
        self.held_link
            || self.lacks_project()
                && self.is_linked()
                && self.subject == Self::first_subject(&self.command, &self.context)
    }

    /// Whether it was refused for want of an open project.
    fn lacks_project(&self) -> bool {
        self.seeks_project
            || matches!(
                self.stage,
                Stage::Refused(
                    RunError::NoFocusedProject
                        | RunError::ProjectClosed { .. }
                        | RunError::UnknownRepository { .. }
                )
            )
    }

    /// What was typed for it, for the window to save and for a later run of
    /// its command to start from.
    fn unsent(&self) -> UnsentRun {
        let subject = (self.holds_link()
            || self.subject != Self::first_subject(&self.command, &self.context))
        .then(|| Some((self.subject_kind()?, self.subject.clone())))
        .flatten();
        UnsentRun {
            subject,
            input: self.input.clone(),
            held: self.holds_link(),
            project: self.context.numbers().cloned(),
            unconfirmed: match &self.stage {
                // Its answer may never come to a window that closes.
                Stage::Running | Stage::Failed(_) | Stage::Refused(RunError::Unavailable(_)) => {
                    self.last.clone()
                }
                _ => self.unconfirmed.clone(),
            },
        }
    }

    /// Fills in what was typed for an earlier run of the command that never
    /// started, as far as the command, as it now is, still takes it. A bare
    /// number names something else in another project, and a link nobody typed
    /// gives way to what is open here, which the command's row named. Returns
    /// what it doesn't take, if anything.
    fn take_up(&mut self, mut unsent: UnsentRun) -> Option<UnsentRun> {
        if self.command.input_label.is_some() {
            self.input = std::mem::take(&mut unsent.input);
        }
        let here = unsent.project.as_ref() == self.context.numbers();
        let gives_way = unsent.held && !self.subject.is_empty();
        if let Some((_, subject)) = unsent.subject.take_if(|(kind, subject)| {
            self.subject_kind() == Some(*kind)
                && (here || !is_bare_number(subject))
                && (!gives_way || *subject == self.subject)
        }) {
            self.held_link = unsent.held && subject != self.subject;
            self.subject = subject;
        }
        // A request goes with the subject it was for.
        if unsent.subject.is_none() {
            self.unconfirmed = unsent.unconfirmed.take();
        }
        (unsent.subject.is_some() || !unsent.input.is_empty()).then_some(unsent)
    }

    /// Whether it waits for the answer to the request `key` names.
    fn awaits(&self, key: Uuid) -> bool {
        matches!(self.stage, Stage::Running)
            && self
                .last
                .as_ref()
                .is_some_and(|last| last.idempotency_key == key)
    }

    /// Goes back to what was typed for it, to run afresh: the account or
    /// project chosen to get past a refusal was for that attempt.
    fn ask_again(&mut self) {
        self.held_link = self.holds_link();
        self.seeks_project = self.lacks_project();
        if matches!(
            self.stage,
            Stage::Failed(_) | Stage::Refused(RunError::Unavailable(_))
        ) {
            self.unconfirmed = self.last.clone();
        }
        self.account = None;
        self.project = None;
        self.stage = Stage::Asking(None);
    }

    /// Where the keyboard goes as it comes on screen.
    fn focus(&self) -> &'static str {
        match self.stage {
            Stage::Asking(_) => self.field(),
            _ => PRIMARY,
        }
    }

    /// Whether it still asks what it did in `now`: from the same project
    /// and, for a command on a pull request or issue, with the same one at
    /// hand, whatever else, such as the worktree's label, changed since.
    fn still_applies(&self, now: &Context) -> bool {
        self.context.project == now.project
            && self.context.subject_for(self.command.accepts)
                == now.subject_for(self.command.accepts)
    }

    /// Whether choosing its command in `now` goes on with it. One refused for
    /// want of a project does in any other, but a link nobody typed doesn't
    /// take the place of what is open there, which the command's row named.
    fn goes_on_in(&self, now: &Context) -> bool {
        if self.holds_link() {
            now.subject_for(self.command.accepts)
                .is_none_or(|open| typed_subject(open) == self.subject)
        } else {
            self.seeks_project || self.still_applies(now)
        }
    }

    fn new(command: Chosen, context: Context) -> Self {
        let subject = Self::first_subject(&command, &context);
        // Nothing is sent yet: one that needs nothing more is sent at once,
        // which takes it from here to Running.
        Self {
            command,
            context,
            subject,
            input: String::new(),
            account: None,
            project: None,
            last: None,
            stage: Stage::Asking(None),
            unconfirmed: None,
            seeks_project: false,
            held_link: false,
            awaited: None,
            wait_read: None,
            lost: None,
        }
    }

    /// Whether it needs anything the context does not give.
    fn asks(&self) -> bool {
        self.command.input_label.is_some()
            || self.command.accepts != Accepts::Nothing
                && self.context.subject_for(self.command.accepts).is_none()
    }

    fn subject_kind(&self) -> Option<SubjectKind> {
        kind_taken(self.command.accepts)
    }

    /// Whether what it runs on names its own repository, whose project the
    /// daemon finds.
    fn is_linked(&self) -> bool {
        self.subject_kind()
            .and_then(|kind| Subject::parse(kind, &self.subject).ok())
            .is_some_and(|subject| subject.repository.is_some())
    }

    /// The request for what was entered, with a new idempotency key.
    fn request(&self) -> Result<RunRequest, String> {
        let subject = self
            .subject_kind()
            .map(|kind| {
                let value = self.subject.trim();
                if value.is_empty() {
                    return Err(match kind {
                        SubjectKind::PullRequest => "Enter a pull request number or link",
                        SubjectKind::Issue => "Enter an issue number or link",
                    }
                    .to_owned());
                }
                Subject::parse(kind, value)
            })
            .transpose()?;
        let input = match &self.command.input_label {
            Some(label) => {
                let input = self.input.trim();
                if input.is_empty() {
                    return Err(format!("Enter {}", label.to_lowercase()));
                }
                if input.len() > MAX_INPUT_BYTES {
                    return Err(format!("Keep it under {} KiB", MAX_INPUT_BYTES / 1024));
                }
                Some(input.to_owned())
            }
            None => None,
        };
        // A link names its own repository, whose project the daemon finds;
        // sending the selected one with it would run it in, and remember,
        // the wrong place. Only a project the reader chose goes with it.
        let project = match &subject {
            Some(subject) if subject.repository.is_some() => self.project.clone(),
            _ => self
                .project
                .clone()
                .or_else(|| self.context.project.clone()),
        };
        Ok(RunRequest {
            command: self.command.id,
            revision: self.command.revision,
            subject,
            input,
            project,
            agent: None,
            idempotency_key: Uuid::new_v4(),
            account: self.account.clone(),
        })
    }

    /// The field it asks in first: the subject until one is entered.
    fn field(&self) -> &'static str {
        if self.subject_kind().is_some()
            && (self.subject.is_empty() || self.command.input_label.is_none())
        {
            SUBJECT_FIELD
        } else {
            INPUT_FIELD
        }
    }

    fn subject_phrase(&self) -> Option<String> {
        let subject = self.last.as_ref()?.subject.as_ref()?;
        Some(match subject.kind {
            SubjectKind::PullRequest => format!("pull request #{}", subject.number),
            SubjectKind::Issue => format!("issue #{}", subject.number),
        })
    }

    /// The run on screen, while the palette says that it waits to start.
    fn waiting_run(&mut self) -> Option<&mut RunSummary> {
        match &mut self.stage {
            _ if self.lost.is_some() => None,
            Stage::Done(outcome, _) => Some(run_of_mut(outcome)).filter(|run| run.waits.is_some()),
            _ => None,
        }
    }

    /// Asks about the run on screen again in a moment, if it waits to start.
    /// Closing the palette, or anything else that drops this flow, calls
    /// that off.
    fn read_wait_soon(&mut self) -> Task<Message> {
        let Some(run) = self.waiting_run().map(|run| run.id) else {
            self.wait_read = None;
            return Task::none();
        };
        let (task, handle) = cosmic::task::future(async move {
            tokio::time::sleep(WAIT_READ_DELAY).await;
            Message::Palette(super::Action::SavedCommand(Action::WaitDue(run)))
        })
        .abortable();
        self.wait_read = Some(handle.abort_on_drop());
        task
    }
}

fn run_of_mut(outcome: &mut RunOutcome) -> &mut RunSummary {
    match outcome {
        RunOutcome::Started(run)
        | RunOutcome::AlreadyRunning(run)
        | RunOutcome::Replayed(run)
        | RunOutcome::ContinuedInBackground(run)
        | RunOutcome::AwaitingConfirmation(run) => run,
    }
}

fn run_of(outcome: &RunOutcome) -> &RunSummary {
    match outcome {
        RunOutcome::Started(run)
        | RunOutcome::AlreadyRunning(run)
        | RunOutcome::Replayed(run)
        | RunOutcome::ContinuedInBackground(run)
        | RunOutcome::AwaitingConfirmation(run) => run,
    }
}

/// Whether the run ended without doing what it was for, perhaps before it
/// started.
fn ended_short(outcome: &RunOutcome) -> bool {
    matches!(
        run_of(outcome).state,
        RunState::Failed | RunState::Cancelled
    )
}

fn done_headline(outcome: &RunOutcome, subject: Option<&str>) -> String {
    match run_of(outcome).state {
        RunState::Failed => return "The run failed.".to_owned(),
        RunState::Cancelled => return "The run was cancelled.".to_owned(),
        _ => {}
    }
    match outcome {
        RunOutcome::AwaitingConfirmation(_) => "Waiting for your confirmation.".to_owned(),
        RunOutcome::AlreadyRunning(run) => match (run.waits, subject) {
            (Some(RunWait::Slot), Some(subject)) => {
                format!("Already queued on {subject}, waiting for an agent slot.")
            }
            (Some(RunWait::Slot), None) => "Already queued, waiting for an agent slot.".to_owned(),
            (Some(RunWait::Agent), Some(subject)) => {
                format!("Already queued on {subject}, waiting for its agent to finish.")
            }
            (Some(RunWait::Agent), None) => {
                "Already queued, waiting for its agent to finish.".to_owned()
            }
            (Some(RunWait::Other), Some(subject)) => format!("Already waiting on {subject}."),
            (Some(RunWait::Other), None) => "Already waiting.".to_owned(),
            (None, Some(subject)) => format!("Already running on {subject}."),
            (None, None) => "Already running.".to_owned(),
        },
        RunOutcome::Started(run)
        | RunOutcome::Replayed(run)
        | RunOutcome::ContinuedInBackground(run) => {
            let background = matches!(outcome, RunOutcome::ContinuedInBackground(_))
                || run.session == Session::Background;
            match (run.waits, background, subject) {
                (Some(RunWait::Slot), true, _) => {
                    "Waiting for an agent slot. It runs in the background once one is free, and you'll be notified when it finishes."
                        .to_owned()
                }
                (Some(RunWait::Slot), false, Some(subject)) => {
                    format!("Waiting for an agent slot. It starts on {subject} once one is free.")
                }
                (Some(RunWait::Slot), false, None) => {
                    "Waiting for an agent slot. It starts once one is free.".to_owned()
                }
                (Some(RunWait::Agent), true, _) => {
                    "Waiting for the agent to finish its current turn. You'll be notified when the command finishes."
                        .to_owned()
                }
                (Some(RunWait::Agent), false, Some(subject)) => {
                    format!(
                        "Waiting for the agent to finish its current turn. It starts on {subject} after that."
                    )
                }
                (Some(RunWait::Agent), false, None) => {
                    "Waiting for the agent to finish its current turn.".to_owned()
                }
                (Some(RunWait::Other), true, _) => {
                    "Waiting to start in the background. You'll be notified when it finishes."
                        .to_owned()
                }
                (Some(RunWait::Other), false, Some(subject)) => {
                    format!("Waiting to start on {subject}.")
                }
                (Some(RunWait::Other), false, None) => "Waiting to start.".to_owned(),
                (None, true, _) => {
                    "Started in the background. You'll be notified when it finishes.".to_owned()
                }
                (None, false, Some(subject)) => format!("Started on {subject}."),
                (None, false, None) => "Started.".to_owned(),
            }
        }
    }
}

fn slot_caption(outcome: &RunOutcome) -> Option<String> {
    let run = run_of(outcome);
    if run.waits != Some(RunWait::Slot) {
        return None;
    }
    run.slots.and_then(|slots| slots.interrupted_note())
}

fn closed_palette_notice(outcome: &RunOutcome) -> TransientNotice {
    let run = run_of(outcome);
    match run.waits {
        Some(RunWait::Slot) => match run.slots.and_then(|slots| slots.interrupted_note()) {
            Some(detail) => {
                TransientNotice::warning(Raised::Asked, "Command waiting for an agent slot.")
                    .with_details(detail)
            }
            None => TransientNotice::success(Raised::Asked, "Command waiting for an agent slot."),
        },
        Some(RunWait::Agent) => TransientNotice::success(
            Raised::Asked,
            "Command waiting for the agent to finish its current turn.",
        ),
        Some(RunWait::Other) => {
            TransientNotice::success(Raised::Asked, "Command waiting to start.")
        }
        None => TransientNotice::success(Raised::Asked, "Command started."),
    }
}

/// What the palette row says beside a saved command: what it will run on and
/// what it will ask for, or else what it does. A pull request of another
/// project than the one selected, `here`, is named with its project.
pub(super) fn detail(command: &Summary, context: &Context, here: &Context) -> String {
    let target = match (command.accepts, context.subject_for(command.accepts)) {
        (_, Some(subject)) => {
            let kind = match subject.kind {
                SubjectKind::PullRequest => "PR",
                SubjectKind::Issue => "Issue",
            };
            let repository = subject
                .repository
                .as_ref()
                .map(|repository| format!("{}/{}", repository.owner, repository.name))
                .unwrap_or_default();
            let target = format!("{kind} {repository}#{}", subject.number);
            Some(match &context.label {
                Some(label) if context.numbers() != here.numbers() => {
                    format!("{target} · {label}")
                }
                _ => target,
            })
        }
        (Accepts::PullRequest, None) => Some("Needs a pull request".into()),
        (Accepts::Issue, None) => Some("Needs an issue".into()),
        (Accepts::Nothing, None) if context.project.is_none() => Some("Needs a project".into()),
        (Accepts::Nothing, None) => context.label.clone(),
    };
    let asks = command
        .input_label
        .as_ref()
        .map(|label| format!("Asks for \u{201c}{label}\u{201d}"));
    match (target, asks) {
        (Some(target), Some(asks)) => format!("{target} · {asks}"),
        (Some(part), None) | (None, Some(part)) => part,
        (None, None) => command.description.clone(),
    }
}

/// What a refusal means to the reader, and the ways forward from it.
fn refusal(
    error: &RunError,
    accounts: &[crate::automation_ui::AccountChoice],
) -> (String, Option<String>, Vec<(String, Action)>) {
    let back = || ("Back".to_owned(), Action::Back);
    match error {
        RunError::NoEligibleAccount { earliest } => {
            // Running past an account's limit is a choice to make, not what
            // Enter does: the accounts come first.
            let mut options = vec![("Accounts".to_owned(), Action::OpenAccounts)];
            let detail = earliest.as_ref().map(|reset| {
                let label = account_label(accounts, &reset.account);
                options.push((
                    format!("Run on {label} anyway"),
                    Action::RunAnyway(reset.account.clone()),
                ));
                let when = crate::ui_controls::timestamp_ms(reset.reset_ms).map_or_else(
                    || "soon".to_owned(),
                    |at| crate::ui_controls::Calendar::now().moment(at),
                );
                format!(
                    "The first to free up is {} · {label}, {when}.",
                    reset.provider.label()
                )
            });
            options.push(back());
            // Without a reset, a provider may have turned its account down
            // for another reason than its usage, so none is given.
            let summary = match earliest {
                Some(_) => "None of its accounts has usage to spare right now.",
                None => "None of its accounts can take work right now.",
            };
            (summary.into(), detail, options)
        }
        RunError::LoginNeeded { provider, .. } => (
            format!("Sign in to {} to run this command.", provider.label()),
            None,
            vec![("Accounts".into(), Action::OpenAccounts), back()],
        ),
        RunError::ModelNotOffered { provider, model } => (
            format!(
                "{} doesn't offer {model}. Edit the command to choose another model.",
                provider.label()
            ),
            None,
            vec![("Edit command".into(), Action::Edit), back()],
        ),
        RunError::CommandChanged { current_revision } => (
            "This command changed since the palette listed it.".into(),
            None,
            vec![
                (
                    "Run the updated command".into(),
                    Action::RunUpdated(*current_revision),
                ),
                ("Edit command".into(), Action::Edit),
                back(),
            ],
        ),
        RunError::CommandUnavailable { .. } => {
            ("This command was removed.".into(), None, vec![back()])
        }
        RunError::UnknownRepository { repository } => (
            format!(
                "Open a project for {}/{} to run this.",
                repository.owner, repository.name
            ),
            None,
            vec![("Open project".into(), Action::OpenProject), back()],
        ),
        RunError::AmbiguousRepository {
            repository,
            projects,
        } => (
            format!(
                "More than one open project is {}/{}. Choose where to run it.",
                repository.owner, repository.name
            ),
            None,
            projects
                .iter()
                .map(|project| {
                    (
                        project_folder(project).into_owned(),
                        Action::InProject(project.clone()),
                    )
                })
                .chain(std::iter::once(back()))
                .collect(),
        ),
        RunError::ProjectClosed { project } => (
            format!("{} isn't open in cagents.", project_folder(project)),
            None,
            vec![("Open project".into(), Action::OpenProject), back()],
        ),
        RunError::NoFocusedProject => (
            "Open or select a project first, then run it again.".into(),
            None,
            vec![("Open project".into(), Action::OpenProject), back()],
        ),
        RunError::ContextUnavailable(reason) => (
            "Couldn't read it from GitHub.".into(),
            Some(reason.clone()),
            vec![
                (CommonAction::TryAgain.label().into(), Action::Submit),
                back(),
            ],
        ),
        RunError::Unsupported => (
            crate::device_service::selected_outdated("can't run commands"),
            None,
            vec![back()],
        ),
        RunError::Unavailable(reason) => (
            "cagents couldn't start it.".into(),
            Some(reason.clone()),
            // The same request: it may have been recorded before it failed.
            vec![
                (CommonAction::TryAgain.label().into(), Action::Retry),
                back(),
            ],
        ),
        RunError::RunUnreadable(_) => (
            "It was already sent, but its run can't be read.".into(),
            Some(DAMAGED.into()),
            vec![back()],
        ),
        RunError::InvalidRequest(reason) | RunError::PermissionDenied(reason) => {
            (reason.clone(), None, vec![back()])
        }
        // A new attempt gets a new request, so this one is not repeated.
        RunError::IdempotencyConflict => (
            "This run was already sent with other details.".into(),
            None,
            vec![("Run again".into(), Action::Submit), back()],
        ),
        RunError::CommandNameTaken { .. } => (error.to_string(), None, vec![back()]),
    }
}

/// `typed` with what it lacks of what an earlier run of its command couldn't
/// take up.
fn with_left(mut typed: UnsentRun, left: Option<&UnsentRun>) -> UnsentRun {
    if let Some(left) = left {
        // A link nobody typed doesn't cost what they did type.
        let lacks = typed.subject.is_none() || typed.held && !left.held;
        if lacks && left.subject.is_some() {
            typed.subject.clone_from(&left.subject);
            typed.unconfirmed = typed.unconfirmed.or_else(|| left.unconfirmed.clone());
            typed.project.clone_from(&left.project);
            typed.held = left.held;
        }
        if typed.input.is_empty() {
            typed.input.clone_from(&left.input);
        }
    }
    typed
}

impl State {
    /// What was typed for saved commands' runs that have not started, for the
    /// window to save.
    pub(in crate::app) fn unsent_runs(&self) -> BTreeMap<Uuid, UnsentRun> {
        let mut unsent = self.unsent_runs.clone();
        unsent.extend(
            self.runs_aside
                .iter()
                .chain(self.command_run.as_ref().filter(|flow| flow.typed()))
                .map(|flow| {
                    let id = flow.command.id;
                    (id, with_left(flow.unsent(), self.unsent_runs.get(&id)))
                }),
        );
        unsent
    }

    pub(in crate::app) fn restore_unsent_runs(&mut self, unsent: BTreeMap<Uuid, UnsentRun>) {
        self.unsent_runs = unsent;
    }

    /// Takes what was typed for a run of `command` that has not started.
    fn take_unsent_run(&mut self, command: Uuid) -> Option<UnsentRun> {
        let saved = self.unsent_runs.remove(&command);
        self.runs_aside
            .iter()
            .position(|flow| flow.command.id == command)
            .map(|index| with_left(self.runs_aside.remove(index).unsent(), saved.as_ref()))
            .or(saved)
    }
}

/// `number` of `project`'s pull requests, in its worktree if it has one.
fn pull_request_context(project: &SidebarProject, number: u64) -> Context {
    let worktree = project.worktrees.iter().find(|worktree| {
        worktree
            .pull_request()
            .is_some_and(|pull_request| pull_request.number == number)
    });
    Context {
        project: Some(worktree.map_or_else(
            || project.repository.clone(),
            |worktree| worktree.path.clone(),
        )),
        repository: Some(project.repository.clone()),
        label: Some(match worktree {
            Some(worktree) => format!("{} · {}", project.name, worktree.label()),
            None => project.name.clone(),
        }),
        subject: Some(Subject {
            kind: SubjectKind::PullRequest,
            repository: None,
            number,
        }),
    }
}

fn lists_pull_request(project: &SidebarProject, subject: &Subject) -> bool {
    subject.kind == SubjectKind::PullRequest
        && project.display_pull_requests().iter().any(|pull_request| {
            pull_request.number == subject.number
                && Subject::parse(subject.kind, pull_request.url.as_str()).as_ref() == Ok(subject)
        })
}

impl Cagents {
    /// Where a command that `accepts` runs from here, and on what.
    pub(in crate::app) fn command_context(&self, accepts: Accepts) -> Context {
        kind_taken(accepts)
            .and_then(|kind| self.open_item_context(kind))
            .unwrap_or_else(|| self.place_context())
    }

    /// The selected workspace or, with none, where the pull request open in
    /// the focused pane is, or the project whose pull requests that lists.
    fn place_context(&self) -> Context {
        let here = self.workspace_context();
        if here.project.is_some() || self.active_workspace_destination().is_some() {
            return here;
        }
        let place = self
            .open_item_context(SubjectKind::PullRequest)
            .or_else(|| self.listed_project_context());
        match place {
            Some(place) => Context {
                subject: None,
                ..place
            },
            None => here,
        }
    }

    /// The project whose pull requests the focused pane lists.
    fn listed_project_context(&self) -> Option<Context> {
        let CardKind::PullRequests(view) = &self.card_state(self.workspace.focused()?)?.kind else {
            return None;
        };
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == view.repository)?;
        Some(Context {
            project: Some(project.repository.clone()),
            repository: Some(project.repository.clone()),
            label: Some(project.name.clone()),
            subject: None,
        })
    }

    /// The pull request or issue open in the focused pane: its number and
    /// project from a pull requests pane, or its link from a browser.
    fn open_item_context(&self, kind: SubjectKind) -> Option<Context> {
        match &self.card_state(self.workspace.focused()?)?.kind {
            CardKind::PullRequests(view) if kind == SubjectKind::PullRequest => {
                let number = view.selected_number?;
                let project = self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|project| project.repository == view.repository);
                // Of a project that was closed, it is asked for: the
                // worktree's own pull request is not the one on screen.
                Some(project.map_or_else(
                    || Context {
                        subject: None,
                        ..self.workspace_context()
                    },
                    |project| pull_request_context(project, number),
                ))
            }
            CardKind::Browser(session) => {
                #[cfg(target_os = "linux")]
                let session = self
                    .browser_own_session(self.workspace.focused()?)
                    .unwrap_or(session);
                let subject = Subject::parse(kind, session.current_url.as_str()).ok()?;
                let here = self.workspace_context();
                // One of an open project's own pull requests runs in it, and
                // in the selected one of several clones.
                let mut listing = self
                    .sidebar_model
                    .projects
                    .iter()
                    .filter(|project| lists_pull_request(project, &subject));
                let project = listing
                    .clone()
                    .find(|project| Some(&project.repository) == here.repository.as_ref())
                    .or_else(|| listing.next().filter(|_| listing.next().is_none()));
                Some(match project {
                    Some(project) => pull_request_context(project, subject.number),
                    None => Context {
                        subject: Some(subject),
                        ..here
                    },
                })
            }
            _ => None,
        }
    }

    /// The selected workspace, with the pull request of its worktree.
    pub(super) fn workspace_context(&self) -> Context {
        let path = match self.active_workspace_destination() {
            Some(WorkspaceDestination::Channel(id)) => self.channel_directory(id),
            _ => self.active_workspace.clone(),
        };
        let Some(path) = path else {
            return Context::default();
        };
        for project in &self.sidebar_model.projects {
            if let Some(worktree) = project.worktrees.iter().find(|row| row.path == path) {
                return Context {
                    label: Some(format!("{} · {}", project.name, worktree.label())),
                    subject: worktree.pull_request().map(|pull_request| Subject {
                        kind: SubjectKind::PullRequest,
                        repository: None,
                        number: pull_request.number,
                    }),
                    repository: Some(project.repository.clone()),
                    project: Some(path),
                };
            }
            if project.repository == path {
                return Context {
                    label: Some(project.name.clone()),
                    subject: None,
                    repository: Some(project.repository.clone()),
                    project: Some(path),
                };
            }
        }
        Context {
            label: None,
            subject: None,
            repository: None,
            project: Some(path),
        }
    }

    /// Runs `command`, from the palette or the Commands pane, opening the
    /// palette on the run.
    pub(in crate::app) fn start_command_run(&mut self, command: Chosen) -> Task<Message> {
        self.open_command_run(command, false)
    }

    /// Opens the palette on a run of `command`, which starts at once unless
    /// it needs something or the reader wants to `review` what it runs on.
    fn open_command_run(&mut self, command: Chosen, review: bool) -> Task<Message> {
        // The palette is where the run shows, so only a dialog over it holds
        // the run back; a header popup closes for it.
        if self.modal_is_open() {
            return Task::none();
        }
        let opens = !self.window_overlay_open();
        if self.palette.query.is_none() {
            self.chrome_ui.close();
            self.palette.open_page("/".into());
            self.palette.reset_mode();
            self.refresh_palette();
        }
        self.remember_palette_recent(format!("saved-command:{}", command.id));
        let save = if self.settings_path.is_some() {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        self.set_command_run_aside();
        let unsent = self.palette.take_unsent_run(command.id);
        let context = self.command_context(command.accepts);
        let mut flow = Flow::new(command, context);
        if let Some(left) = unsent.and_then(|unsent| flow.take_up(unsent)) {
            self.palette.unsent_runs.insert(flow.command.id, left);
        }
        // What was typed for it earlier is looked over before it is sent.
        let asking = flow.asks() || flow.typed();
        let focus = flow.field();
        self.palette.command_run = Some(flow);
        let next = if review && self.command_run_takes_subject() {
            let field = widget::Id::new(SUBJECT_FIELD);
            self.focus_command_run(field.clone(), opens)
                .chain(iced::widget::operation::select_all(field).map(cosmic::Action::App))
        } else if asking {
            self.focus_command_run(widget::Id::new(focus), opens)
        } else {
            if opens {
                self.enter_window_overlay_unfocused();
            }
            self.submit_command_run()
        };
        Task::batch([next, save])
    }

    /// The kind of thing open here that `command` runs on without asking.
    pub(super) fn command_subject(&self, command: Uuid) -> Option<SubjectKind> {
        let accepts = self.commands.find(command)?.accepts;
        self.command_context(accepts)
            .subject_for(accepts)
            .map(|subject| subject.kind)
    }

    fn command_run_takes_subject(&self) -> bool {
        self.palette
            .command_run
            .as_ref()
            .is_some_and(|flow| flow.subject_kind().is_some())
    }

    /// Gives the keyboard to `field` of the run on screen, noting where the
    /// palette takes it from if it `opens` for the run.
    fn focus_command_run(&mut self, field: widget::Id, opens: bool) -> Task<Message> {
        if opens {
            self.enter_window_overlay(field)
        } else {
            iced::widget::operation::focus(field).map(cosmic::Action::App)
        }
    }

    /// Leaves the run on screen, if any: one with something typed for it
    /// that has not started is set aside for the commands' page to open on
    /// again, as Ctrl+P closing the palette, Ctrl+Shift+P going to its other
    /// page, or leaving to settle why it was refused, would otherwise drop
    /// what was typed.
    pub(super) fn set_command_run_aside(&mut self) {
        if let Some(mut flow) = self.palette.command_run.take()
            && flow.typed()
        {
            // What refused it may be settled by then.
            if matches!(flow.stage, Stage::Refused(_)) {
                flow.ask_again();
            }
            let runs = &mut self.palette.runs_aside;
            runs.retain(|run| run.command.id != flow.command.id);
            runs.push(flow);
        }
    }

    /// Opens the palette on the run last set aside, of `command` when given,
    /// as it was left, while it still runs what it did: the same revision of
    /// the command, from the same project, and on the same pull request for
    /// one that takes it, or once the project it waited for may be open. One
    /// that doesn't stays aside, for what was typed.
    pub(super) fn resume_command_run(&mut self, command: Option<Uuid>) -> Option<Task<Message>> {
        let index = self.palette.runs_aside.iter().rposition(|flow| {
            command.is_none_or(|command| flow.command.id == command)
                && self
                    .commands
                    .find(flow.command.id)
                    .is_some_and(|current| current.revision == flow.command.revision)
                && {
                    let now = self.command_context(flow.command.accepts);
                    match command {
                        Some(_) => flow.goes_on_in(&now),
                        None => flow.seeks_project || flow.still_applies(&now),
                    }
                }
        })?;
        let mut flow = self.palette.runs_aside.remove(index);
        let context = self.command_context(flow.command.accepts);
        // A pull request filled in for it was the old worktree's.
        if !flow.is_linked() && flow.subject == Flow::first_subject(&flow.command, &flow.context) {
            flow.subject = Flow::first_subject(&flow.command, &context);
        }
        flow.context = context;
        let opens = !self.window_overlay_open();
        self.chrome_ui.close();
        self.palette.open_page("/".into());
        self.palette.reset_mode();
        self.refresh_palette();
        let field = widget::Id::new(flow.focus());
        self.palette.command_run = Some(flow);
        Some(
            self.focus_command_run(field.clone(), opens)
                .chain(widget::text_input::move_cursor_to_end(field).map(cosmic::Action::App)),
        )
    }

    /// The field a run asks in, or its primary button, focused again as the
    /// overlay that shows it opens.
    #[cfg(target_os = "linux")]
    pub(super) fn command_run_focus(&self) -> Option<Task<Message>> {
        let flow = self.palette.command_run.as_ref()?;
        let id = match flow.stage {
            Stage::Asking(_) => flow.field(),
            Stage::Running => return Some(Task::none()),
            _ => PRIMARY,
        };
        Some(iced::widget::operation::focus(widget::Id::new(id)).map(cosmic::Action::App))
    }

    /// Text typed before the overlay showing a run opened goes to the field
    /// it asks in, rather than to the hidden search.
    #[cfg(target_os = "linux")]
    pub(in crate::app) fn command_run_type_ahead(&mut self, text: &str) -> Option<Task<Message>> {
        let flow = self.palette.command_run.as_mut()?;
        if matches!(flow.stage, Stage::Asking(_)) {
            if flow.field() == SUBJECT_FIELD {
                flow.subject.push_str(text);
                flow.held_link = false;
            } else {
                flow.input.push_str(text);
            }
        }
        Some(Task::none())
    }

    /// Sends what was entered as a new run. Nothing is sent while one is
    /// starting: its reply decides what comes next.
    fn submit_command_run(&mut self) -> Task<Message> {
        let Some(flow) = &mut self.palette.command_run else {
            return Task::none();
        };
        if matches!(flow.stage, Stage::Running) {
            return Task::none();
        }
        match flow.request() {
            Ok(mut request) => {
                if matches!(flow.stage, Stage::Refused(RunError::IdempotencyConflict)) {
                    flow.unconfirmed = None;
                }
                if let Some(unconfirmed) = &flow.unconfirmed {
                    let key = std::mem::replace(
                        &mut request.idempotency_key,
                        unconfirmed.idempotency_key,
                    );
                    if request != *unconfirmed {
                        request.idempotency_key = key;
                    }
                }
                flow.seeks_project = false;
                flow.last = Some(request.clone());
                flow.stage = Stage::Running;
                self.send_command_run(request)
            }
            Err(error) => {
                flow.stage = Stage::Asking(Some(error));
                Task::none()
            }
        }
    }

    fn send_command_run(&mut self, request: RunRequest) -> Task<Message> {
        if self.refuse_workspace_write() {
            if let Some(flow) = &mut self.palette.command_run {
                flow.stage = Stage::Asking(None);
            }
            return Task::none();
        }
        let key = request.idempotency_key;
        send(Request::Run(request)).map(move |result| {
            cosmic::Action::App(Message::Palette(super::Action::SavedCommand(
                Action::Finished {
                    key,
                    result: Arc::new(result),
                },
            )))
        })
    }

    pub(super) fn update_command_run(&mut self, action: Action) -> Task<Message> {
        let task = self.apply_command_run(action);
        Task::batch([task, self.save_unsent_text_soon()])
    }

    fn apply_command_run(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Choose(id) => {
                // Chosen again, a run set aside comes back as it was left.
                if let Some(resumed) = self.resume_command_run(Some(id)) {
                    return resumed;
                }
                match self.commands.find(id).cloned() {
                    Some(command) => self.start_command_run(Chosen::from_summary(&command)),
                    None => self.unavailable_palette_result(),
                }
            }
            Action::Ask(id) => match self.commands.find(id).cloned() {
                Some(command) => self.open_command_run(Chosen::from_summary(&command), true),
                None => self.unavailable_palette_result(),
            },
            Action::New => {
                self.close_command_palette();
                self.new_command()
            }
            Action::LoadAgain => {
                let read = self.command_pane_effect(Some(crate::command_ui::Effect::Reload));
                self.refresh_palette();
                read
            }
            Action::Manage => {
                self.close_command_palette();
                self.show_commands()
            }
            Action::Subject(value) => {
                if let Some(flow) = &mut self.palette.command_run {
                    flow.subject = value;
                    flow.held_link = false;
                }
                Task::none()
            }
            Action::Input(value) => {
                if let Some(flow) = &mut self.palette.command_run {
                    flow.input = value;
                }
                Task::none()
            }
            Action::Submit => self.submit_command_run(),
            Action::Retry => {
                let Some(flow) = &mut self.palette.command_run else {
                    return Task::none();
                };
                if matches!(flow.stage, Stage::Running) {
                    return Task::none();
                }
                let Some(request) = flow.last.clone() else {
                    return Task::none();
                };
                flow.stage = Stage::Running;
                self.send_command_run(request)
            }
            Action::RunAnyway(account) => {
                if let Some(flow) = &mut self.palette.command_run {
                    flow.account = Some(account);
                }
                self.submit_command_run()
            }
            Action::InProject(project) => {
                if let Some(flow) = &mut self.palette.command_run {
                    flow.project = Some(project);
                }
                self.submit_command_run()
            }
            Action::RunUpdated(revision) => {
                let Some(flow) = &mut self.palette.command_run else {
                    return Task::none();
                };
                if matches!(flow.stage, Stage::Running) {
                    return Task::none();
                }
                let id = flow.command.id;
                if let Some(current) = self
                    .commands
                    .find(id)
                    .filter(|current| current.revision == revision)
                    .map(Chosen::from_summary)
                {
                    return self.run_updated(current);
                }
                // What it takes may have changed with it: read it first.
                let Some(key) = flow.last.as_ref().map(|last| last.idempotency_key) else {
                    return Task::none();
                };
                flow.stage = Stage::Running;
                send(Request::Show { id }).map(move |result| {
                    cosmic::Action::App(Message::Palette(super::Action::SavedCommand(
                        Action::Reread {
                            key,
                            result: Arc::new(result),
                        },
                    )))
                })
            }
            Action::Reread { key, result } => {
                // Closed meanwhile: what was typed waits to be run again.
                if let Some(flow) = self
                    .palette
                    .runs_aside
                    .iter_mut()
                    .find(|flow| flow.awaits(key))
                {
                    flow.ask_again();
                    return Task::none();
                }
                // Nothing starts while an update is being prepared.
                if self.window_exit.update_prepared
                    && let Some(flow) = &mut self.palette.command_run
                    && flow.awaits(key)
                {
                    flow.ask_again();
                    return Task::none();
                }
                let Some(flow) = &mut self.palette.command_run else {
                    return Task::none();
                };
                if !matches!(flow.stage, Stage::Running)
                    || flow.last.as_ref().map(|last| last.idempotency_key) != Some(key)
                {
                    return Task::none();
                }
                match &*result {
                    Ok(Response::Command(command)) if command.id == flow.command.id => {
                        self.run_updated(Chosen::from_command(command))
                    }
                    Ok(Response::Refused(error)) => {
                        flow.stage = Stage::Refused(error.clone());
                        Task::none()
                    }
                    Ok(_) => {
                        flow.stage = Stage::Failed(
                            "The background service answered with something unexpected.".into(),
                        );
                        Task::none()
                    }
                    Err(error) => {
                        flow.stage = Stage::Failed(error.clone());
                        Task::none()
                    }
                }
            }
            Action::Back => {
                // From an answer, back is what was typed for it; from there,
                // the list.
                if let Some(flow) = &mut self.palette.command_run
                    && matches!(flow.stage, Stage::Refused(_) | Stage::Failed(_))
                    && flow.typed()
                {
                    // Its key would only find the same unreadable run. The
                    // person has just read that it was sent, so what they
                    // send next is meant as another run.
                    if matches!(flow.stage, Stage::Refused(RunError::RunUnreadable(_))) {
                        flow.unconfirmed = None;
                    }
                    flow.ask_again();
                    let field = widget::Id::new(flow.field());
                    return iced::widget::operation::focus(field).map(cosmic::Action::App);
                }
                self.palette.command_run = None;
                self.refresh_palette();
                self.capture_first_palette_entry();
                iced::widget::operation::focus(widget::Id::new("palette.query"))
                    .map(cosmic::Action::App)
            }
            Action::Finished { key, result } => self.finish_command_run(key, &result),
            Action::Done => {
                self.close_command_palette();
                Task::none()
            }
            Action::OpenProject => {
                self.close_command_palette();
                self.dispatch(Message::Sidebar(SidebarAction::OpenRepositoryPicker))
            }
            Action::OpenAccounts => {
                self.close_command_palette();
                self.dispatch(Message::AccountUi(account_ui::Action::OpenPane))
            }
            Action::Edit => {
                let id = self
                    .palette
                    .command_run
                    .as_ref()
                    .map(|flow| flow.command.id);
                self.close_command_palette();
                id.map_or_else(Task::none, |id| self.edit_command(id))
            }
            Action::EditCommand(id) => {
                self.close_command_palette();
                self.edit_command(id)
            }
            Action::OpenAgent(agent) => {
                // The daemon answers before this window hears of the agent;
                // until it has, the palette stays to say so.
                if !self.knows_agent(agent) {
                    if let Some(flow) = &mut self.palette.command_run {
                        flow.awaited = Some(agent);
                    }
                    return Task::none();
                }
                self.close_command_palette();
                self.open_agent_tab(&agent.to_string())
            }
            Action::WaitDue(run) => {
                // A request may start the background service, which an update
                // being prepared is about to replace.
                let held = self.window_exit.update_prepared || self.window_exit.exit.is_some();
                let Some(flow) = self.flow_waiting_on(run) else {
                    return Task::none();
                };
                if held {
                    return flow.read_wait_soon();
                }
                let (task, handle) = send(Request::ShowRun { id: run })
                    .map(move |result| {
                        cosmic::Action::App(Message::Palette(super::Action::SavedCommand(
                            Action::WaitRead {
                                run,
                                result: Arc::new(result),
                            },
                        )))
                    })
                    .abortable();
                flow.wait_read = Some(handle.abort_on_drop());
                task
            }
            Action::WaitRead { run, result } => {
                let Some(flow) = self.flow_waiting_on(run) else {
                    return Task::none();
                };
                match &*result {
                    Ok(Response::RunStatus(read)) if read.summary.id == run => {
                        if let Some(waiting) = flow.waiting_run() {
                            *waiting = read.summary.clone();
                        }
                    }
                    // What it last heard stands until the service can read
                    // the run.
                    Err(_) | Ok(Response::Refused(RunError::Unavailable(_))) => {}
                    // It can't be told about this run, now or later.
                    Ok(answer) => {
                        // Its agent would have opened by now if this window
                        // had heard of it.
                        flow.awaited = None;
                        flow.lost = Some(match answer {
                            Response::Refused(RunError::RunUnreadable(reason)) => {
                                tracing::warn!(%run, reason, "a waiting command's run can't be read");
                                DAMAGED.into()
                            }
                            Response::Refused(error) => error.to_string(),
                            _ => "The background service sent an unexpected answer".into(),
                        });
                    }
                }
                flow.read_wait_soon()
            }
        }
    }

    /// The run on screen, if it is `run` and still said to wait to start.
    fn flow_waiting_on(&mut self, run: RunId) -> Option<&mut Flow> {
        let flow = self.palette.command_run.as_mut()?;
        (flow.waiting_run()?.id == run).then_some(flow)
    }

    fn knows_agent(&self, agent: AgentId) -> bool {
        self.workspace_model
            .agents
            .iter()
            .any(|known| known.id == agent)
    }

    /// Opens the agent Open agent was pressed for once this window has heard
    /// of it, while the palette still shows its run.
    pub(in crate::app) fn open_awaited_agent(&mut self) -> Task<Message> {
        let Some(agent) = self
            .palette
            .command_run
            .as_ref()
            .and_then(|flow| flow.awaited)
            .filter(|agent| self.knows_agent(*agent))
        else {
            return Task::none();
        };
        if let Some(flow) = &mut self.palette.command_run {
            flow.awaited = None;
        }
        cosmic::task::message(Message::Palette(super::Action::SavedCommand(
            Action::OpenAgent(agent),
        )))
    }

    /// Runs the command as it now is, asking first if it now takes more.
    fn run_updated(&mut self, current: Chosen) -> Task<Message> {
        let Some(flow) = &mut self.palette.command_run else {
            return Task::none();
        };
        flow.command = current;
        flow.stage = Stage::Asking(None);
        if flow.asks() {
            let field = flow.field();
            return iced::widget::operation::focus(widget::Id::new(field)).map(cosmic::Action::App);
        }
        self.submit_command_run()
    }

    fn close_command_palette(&mut self) {
        self.set_command_run_aside();
        self.palette.query = None;
        self.palette.reset_mode();
        self.palette.selected = None;
        self.refresh_palette();
    }

    fn finish_command_run(
        &mut self,
        key: Uuid,
        result: &Result<Response, Failure>,
    ) -> Task<Message> {
        if let Ok(Response::Refused(RunError::RunUnreadable(reason))) = result {
            tracing::warn!(request = %key, reason, "a command was already sent, but its run can't be read");
        }
        let accounts = &self.automation_account_choices();
        let models = self.automation_models();
        let current = self
            .palette
            .command_run
            .as_mut()
            .filter(|flow| flow.awaits(key));
        let Some(flow) = current else {
            // The palette closed while it started: say how it went instead,
            // and keep what was typed for one that didn't.
            let runs = &mut self.palette.runs_aside;
            if let Some(index) = runs.iter().position(|flow| flow.awaits(key)) {
                let flow = &mut runs[index];
                match result {
                    Ok(Response::Run(_)) => {
                        runs.remove(index);
                    }
                    Ok(Response::Refused(error)) => {
                        flow.stage = Stage::Refused(error.clone());
                        flow.ask_again();
                    }
                    Ok(_) => {
                        flow.stage = Stage::Failed(
                            "The background service answered with something unexpected.".into(),
                        );
                    }
                    Err(error) => flow.stage = Stage::Failed(error.clone()),
                }
            }
            self.status = Some(match result {
                Ok(Response::Run(outcome)) => closed_palette_notice(outcome),
                Ok(Response::Refused(RunError::RunUnreadable(_))) => TransientNotice::warning(
                    Raised::Asked,
                    "The command was already sent, but its run can't be read.",
                )
                .with_details(DAMAGED),
                Ok(Response::Refused(error)) => TransientNotice::warning(
                    Raised::Asked,
                    format!("The command didn't start. {error}"),
                ),
                Ok(_) => TransientNotice::warning(
                    Raised::Asked,
                    "The command's start couldn't be confirmed.",
                ),
                Err(failure) => TransientNotice::error(Raised::Asked, "The command didn't start.")
                    .with_details(failure.cause()),
            });
            return Task::none();
        };
        flow.stage = match result {
            Ok(Response::Run(outcome)) => {
                let routing = run_of(outcome).routing.as_ref().map(|routing| {
                    let account = account_label(accounts, &routing.account);
                    routing_line(routing, &account, &models)
                });
                Stage::Done(outcome.clone(), routing)
            }
            Ok(Response::Refused(RunError::InvalidRequest(reason))) if flow.asks() => {
                Stage::Asking(Some(reason.clone()))
            }
            Ok(Response::Refused(error)) => Stage::Refused(error.clone()),
            Ok(_) => {
                Stage::Failed("The background service answered with something unexpected.".into())
            }
            Err(error) => Stage::Failed(error.clone()),
        };
        if matches!(flow.stage, Stage::Asking(_)) {
            return Task::none();
        }
        Task::batch([
            flow.read_wait_soon(),
            iced::widget::operation::focus(widget::Id::new(PRIMARY)).map(cosmic::Action::App),
        ])
    }

    /// The action Enter takes in the run on screen.
    fn command_run_primary(&self) -> Option<Action> {
        let flow = self.palette.command_run.as_ref()?;
        match &flow.stage {
            Stage::Asking(_) => Some(Action::Submit),
            Stage::Running => None,
            Stage::Done(outcome, _) => self.open_action(flow, outcome),
            Stage::Refused(error) => refusal(error, &[])
                .2
                .into_iter()
                .next()
                .map(|(_, action)| action),
            Stage::Failed(_) => Some(Action::Retry),
        }
    }

    /// Opening the agent: a new foreground run's, or the one already
    /// running, which is what the reader came for either way. The agent of a
    /// run the service lost track of may be gone too, so it has to be one this
    /// window knows.
    fn open_action(&self, flow: &Flow, outcome: &RunOutcome) -> Option<Action> {
        if flow.lost.is_some() && !self.knows_agent(run_of(outcome).agent) {
            return None;
        }
        match outcome {
            RunOutcome::AlreadyRunning(run) => Some(Action::OpenAgent(run.agent)),
            RunOutcome::Started(run) | RunOutcome::Replayed(run)
                if run.session == Session::Foreground =>
            {
                Some(Action::OpenAgent(run.agent))
            }
            _ => None,
        }
    }

    /// Answers a key while the palette shows a run: Escape steps back, or
    /// closes once it started; Enter takes the primary action.
    pub(super) fn command_run_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        let flow = self.palette.command_run.as_ref()?;
        if is_escape_press(event) {
            let task = match flow.stage {
                Stage::Asking(_) | Stage::Refused(_) | Stage::Failed(_) => {
                    self.update_command_run(Action::Back)
                }
                Stage::Running | Stage::Done(..) => self.update_palette(super::Action::Close),
            };
            return Some((task, Projection::Full));
        }
        // A focused button or field answers Enter itself; acting on it here
        // as well would take a second action, on whatever the first left.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modifiers,
            ..
        } = event
            && modifiers.is_empty()
            && !captured
        {
            // An Enter held from the step before, which may have been the
            // palette entry that started the run, takes no action here.
            let page = self.palette.page();
            if !self
                .input_focus
                .held_key
                .admits(event, held_key::Surface::Palette(page))
            {
                return Some((Task::none(), Projection::Unchanged));
            }
            let task = match self.command_run_primary() {
                Some(action) => self.update_command_run(action),
                None if matches!(flow.stage, Stage::Done(..)) => {
                    self.update_palette(super::Action::Close)
                }
                None => Task::none(),
            };
            return Some((task, Projection::Full));
        }
        Some((Task::none(), Projection::Unchanged))
    }

    pub(super) fn command_run_surface(&self) -> Option<Element<'_, Message>> {
        let flow = self.palette.command_run.as_ref()?;
        let run = |action: Action| Message::Palette(super::Action::SavedCommand(action));
        let mut heading = vec![design::heading(flow.command.name.as_str()).into()];
        let place = flow
            .project
            .as_deref()
            .map(|path| project_folder(path).into_owned())
            .or_else(|| {
                // A link runs in its own repository's project, which is
                // known once the run starts.
                if !flow.is_linked() {
                    return flow.context.label.clone();
                }
                let Stage::Done(outcome, _) = &flow.stage else {
                    return None;
                };
                let run = run_of(outcome);
                self.sidebar_model
                    .projects
                    .iter()
                    .find(|project| project.repository == run.project)
                    .map(|project| project.name.clone())
            });
        if let Some(place) = place {
            heading.push(design::caption(format!("In {place}")).into());
        }
        let mut column: Vec<Element<'_, Message>> = vec![
            widget::column::with_children(heading)
                .spacing(space::XXS)
                .into(),
        ];
        let primary = |label: String, action: Option<Action>| -> Element<'_, Message> {
            crate::ui_controls::button::primary(label)
                .id(widget::Id::new(PRIMARY))
                .on_press_maybe(action.map(run))
                .into()
        };
        let secondary = |label: String, action: Action| -> Element<'_, Message> {
            crate::ui_controls::button::secondary(label)
                .on_press(run(action))
                .into()
        };
        let error = |text: String| -> Element<'_, Message> {
            design::body(text)
                .class(cosmic::theme::Text::Custom(design::destructive_text))
                .into()
        };
        let hints: Element<'_, Message> = match &flow.stage {
            Stage::Asking(problem) => {
                if let Some(kind) = flow.subject_kind() {
                    let label = match kind {
                        SubjectKind::PullRequest => "Pull request number or link",
                        SubjectKind::Issue => "Issue number or link",
                    };
                    column.push(
                        widget::column::with_children(vec![
                            design::caption(label).into(),
                            crate::ui_controls::field::text(label, &flow.subject)
                                .id(widget::Id::new(SUBJECT_FIELD))
                                .on_input(move |value| run(Action::Subject(value)))
                                .on_submit(move |_| run(Action::Submit))
                                .into(),
                        ])
                        .spacing(space::XS)
                        .into(),
                    );
                }
                if let Some(label) = &flow.command.input_label {
                    column.push(
                        widget::column::with_children(vec![
                            design::caption(label.as_str()).into(),
                            crate::ui_controls::field::text(label.as_str(), &flow.input)
                                .id(widget::Id::new(INPUT_FIELD))
                                .on_input(move |value| run(Action::Input(value)))
                                .on_submit(move |_| run(Action::Submit))
                                .into(),
                        ])
                        .spacing(space::XS)
                        .into(),
                    );
                }
                if let Some(problem) = problem {
                    column.push(error(problem.clone()));
                }
                column.push(
                    widget::row::with_children(vec![
                        secondary("Back".into(), Action::Back),
                        primary("Run".into(), Some(Action::Submit)),
                    ])
                    .spacing(space::S)
                    .into(),
                );
                crate::interaction::key_hints([(&["Enter"][..], "run"), (&["Escape"][..], "back")])
            }
            Stage::Running => {
                let what = match flow.subject_phrase() {
                    Some(subject) => format!("Starting on {subject}…"),
                    None => "Starting…".into(),
                };
                column.push(
                    widget::row::with_children(vec![
                        crate::ui_controls::activity_spinner(14.0, design::muted_color),
                        design::body(what).into(),
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
                );
                crate::interaction::key_hints([(&["Escape"][..], "close")])
            }
            Stage::Done(outcome, routing) => {
                let headline = match &flow.lost {
                    Some(_) => LOST.to_owned(),
                    None => done_headline(outcome, flow.subject_phrase().as_deref()),
                };
                let waiting = run_of(outcome).waits.is_some();
                let headline_widget = if waiting || ended_short(outcome) {
                    design::body(headline)
                } else {
                    design::body(headline).class(cosmic::theme::Text::Custom(design::success_text))
                };
                column.push(headline_widget.into());
                if let Some(note) = flow.lost.clone().or_else(|| slot_caption(outcome)) {
                    column.push(design::caption(note).into());
                }
                if let Some(routing) = routing {
                    column.push(design::caption(routing.as_str()).into());
                }
                if let Some(note) = &run_of(outcome).unlisted {
                    column.push(design::caption(note.as_str()).into());
                }
                if flow.awaited.is_some() {
                    column.push(
                        design::caption("It's still opening. Its tab will open when it's ready.")
                            .into(),
                    );
                }
                let mut buttons = Vec::new();
                let open = self.open_action(flow, outcome);
                let enter = if open.is_some() { "open" } else { "done" };
                match open {
                    Some(open) => {
                        buttons.push(secondary("Done".into(), Action::Done));
                        buttons.push(primary("Open agent".into(), Some(open)));
                    }
                    None => buttons.push(primary("Done".into(), Some(Action::Done))),
                }
                column.push(widget::row::with_children(buttons).spacing(space::S).into());
                crate::interaction::key_hints([(&["Enter"][..], enter), (&["Escape"][..], "close")])
            }
            Stage::Refused(refused) => {
                let accounts = self.automation_account_choices();
                let (message, detail, options) = refusal(refused, &accounts);
                column.push(error(message));
                if let Some(detail) = detail {
                    column.push(design::caption(detail).into());
                }
                let mut options = options.into_iter();
                let mut buttons = Vec::new();
                if let Some((label, action)) = options.next() {
                    buttons.push(primary(label, Some(action)));
                }
                buttons.extend(options.map(|(label, action)| secondary(label, action)));
                column.push(
                    widget::row::with_children(buttons)
                        .spacing(space::S)
                        .wrap()
                        .into(),
                );
                crate::interaction::key_hints([
                    (&["Enter"][..], "choose"),
                    (&["Escape"][..], "back"),
                ])
            }
            Stage::Failed(reason) => {
                column.push(error(
                    "cagents couldn't confirm the command started.".into(),
                ));
                column.push(design::caption(reason.cause()).into());
                column.push(
                    widget::row::with_children(vec![
                        secondary("Back".into(), Action::Back),
                        primary(CommonAction::TryAgain.label().into(), Some(Action::Retry)),
                    ])
                    .spacing(space::S)
                    .into(),
                );
                crate::interaction::key_hints([
                    (&["Enter"][..], "try again"),
                    (&["Escape"][..], "back"),
                ])
            }
        };
        column.push(hints);
        // Tab keeps to the run page's controls: past its last one is the
        // window behind, whose focused button would answer Enter while the
        // palette stays open.
        Some(crate::interaction::form_focus_scope(
            widget::container(widget::column::with_children(column).spacing(space::M))
                .padding(space::L)
                .width(PALETTE_WIDTH)
                .class(super::overlay_card()),
        ))
    }
}

#[cfg(test)]
mod tests;
