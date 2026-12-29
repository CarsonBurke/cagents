//! CLI for daemon-owned saved commands. The daemon decides caller authority,
//! proposal consent, target placement and whether a run was already accepted.

use super::*;
use cagents::agent_execution::mailbox::Message;
use cagents::commands::{
    Accepts, Change, Command, CreatedBy, Definition, Followers, HistoryCursor, ProposalState,
    Request, Response, Run, RunError, RunOutcome, RunRequest, Subject, SubjectKind,
};
use uuid::Uuid;

trait Transport {
    fn send(&mut self, request: Request, deadline: Option<Instant>) -> Result<Response, AppError>;

    fn read_wait_mail(&mut self, deadline: Instant) -> Result<Vec<Message>, AppError>;

    /// What the automations that run `command` are called, or `None` when
    /// that can't be told here.
    fn automations_running(&mut self, command: Uuid) -> Option<Vec<String>>;
}

struct Connection<'a> {
    client: Option<ControlClient>,
    context: &'a ServiceRequestContext,
}

impl Connection<'_> {
    fn client(&mut self) -> Result<&mut ControlClient, AppError> {
        if self.client.is_none() {
            self.client = Some(self.context.connect()?);
        }
        Ok(self.client.as_mut().expect("connected above"))
    }

    fn client_before(&mut self, deadline: Instant) -> Result<&mut ControlClient, AppError> {
        if self.client.is_none() {
            self.client = Some(super::patience::connect_before(deadline).map_err(request_error)?);
        }
        Ok(self.client.as_mut().expect("connected above"))
    }
}

impl Transport for Connection<'_> {
    fn send(&mut self, request: Request, deadline: Option<Instant>) -> Result<Response, AppError> {
        let authority = self.context.authority.clone();
        let scoped = self.context.scoped();
        // Reading a run is what a wait repeats, so it outlasts the daemon.
        if matches!(request, Request::ShowRun { .. })
            && let Some(wait_deadline) = deadline
        {
            let client = self.client_before(wait_deadline)?;
            return super::patience::patiently(client, deadline, |client| {
                client.command_before(authority.clone(), request.clone(), deadline)
            })
            .map_err(request_error);
        }
        let client = self.client()?;
        // What a key keeps from happening twice is asked again of the daemon
        // that takes over. A session's command starts none, so it looks longer.
        if deadline.is_none() && has_key(&request) {
            let mut lost = false;
            let search = if scoped {
                super::patience::CHANGE
            } else {
                takeover_time()
            };
            let until = Some(Instant::now() + search);
            let answer = super::patience::patiently(client, until, |client| {
                let sent = client.command_before(authority.clone(), request.clone(), None);
                lost |= sent
                    .as_ref()
                    .is_err_and(ControlError::may_have_been_carried_out);
                sent
            });
            return keyed_answer(answer, lost);
        }
        client
            .command_before(authority, request, deadline)
            .map_err(request_error)
    }

    fn read_wait_mail(&mut self, deadline: Instant) -> Result<Vec<Message>, AppError> {
        if !self.context.scoped() {
            return Ok(Vec::new());
        }
        let authority = self.context.authority.clone();
        let client = self.client_before(deadline)?;
        let result = super::agents::read_wait_mail(client, &authority, deadline);
        if let Err(error) = &result
            && (is_timeout_error(error)
                || error.may_have_been_carried_out()
                || matches!(error, ControlError::Frame(_)))
        {
            // A timed-out or broken poll may still have an unanswered reply in
            // flight on this socket; retire it so the next ShowRun opens a fresh
            // connection instead of hitting RequestIdMismatch.
            self.client = None;
        }
        result.map_err(request_error)
    }

    fn automations_running(&mut self, command: Uuid) -> Option<Vec<String>> {
        let authority = self.context.authority.clone();
        let mut commands = self.client().ok()?.automations_by_command(authority).ok()?;
        Some(commands.remove(&command).unwrap_or_default())
    }
}

fn has_key(request: &Request) -> bool {
    matches!(
        request,
        Request::Create { .. } | Request::Edit { .. } | Request::Run(_)
    )
}

/// The answer to a request with a key. Where one before it was `lost`,
/// whatever refuses the request now, it may have been done then: it fails as a
/// lost connection does, which is told with its key.
fn keyed_answer(answer: Result<Response, ControlError>, lost: bool) -> Result<Response, AppError> {
    let answer = answer.map_err(request_error);
    if !lost {
        return answer;
    }
    answer.and_then(checked).map_err(|error| {
        if matches!(error.kind, "connection" | "timeout") {
            return error;
        }
        AppError {
            kind: "connection",
            message: format!(
                "The background service went away before it answered, so this may have been done. ({})",
                error.message
            ),
            details: error.details,
        }
    })
}

fn request_error(error: ControlError) -> AppError {
    if is_timeout_error(&error) {
        AppError::new("timeout", error)
    } else {
        protocol_error(error)
    }
}

pub(super) fn execute(
    command: CommandCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    execute_with(
        command,
        |path| absolute_working_directory(path).map_err(|error| AppError::new("project", error)),
        &mut Connection {
            client: None,
            context,
        },
    )
}

fn execute_with(
    command: CommandCommand,
    project_path: impl FnOnce(Option<PathBuf>) -> Result<PathBuf, AppError>,
    transport: &mut impl Transport,
) -> Result<CommandOutput, AppError> {
    let (name, request, page) = match command {
        CommandCommand::List { after, limit } => {
            let page = Page::of(String::from("list"), limit);
            let limit = page.size;
            ("command.list", Request::List { after, limit }, Some(page))
        }
        CommandCommand::Show { command } => {
            let details = command_details(&command, transport)?;
            return output("command.show", Response::Command(details), None);
        }
        CommandCommand::Create {
            definition,
            request_id,
        } => {
            let request = request_id.unwrap_or_else(Uuid::new_v4);
            (
                "command.create",
                Request::Create {
                    request,
                    definition: definition_from(&definition, |definition| {
                        if let Some(fields) = definition.as_object_mut() {
                            fields
                                .entry("accepts")
                                .or_insert_with(|| json!(Accepts::Nothing));
                        }
                    })?,
                },
                None,
            )
        }
        CommandCommand::Edit {
            command,
            revision,
            definition,
            request_id,
        } => {
            let request = request_id.unwrap_or_else(Uuid::new_v4);
            // Filled in, a field left out would change what is saved.
            let definition = definition_from(&definition, |_| {})?;
            (
                "command.edit",
                Request::Edit {
                    request,
                    id: command_id(&command, transport)?,
                    revision,
                    definition,
                },
                None,
            )
        }
        CommandCommand::Remove { command, revision } => (
            "command.remove",
            Request::Remove {
                id: command_id(&command, transport)?,
                revision,
            },
            None,
        ),
        CommandCommand::History {
            command,
            before_ms,
            before_run,
            limit,
        } => {
            let id = command_id(&command, transport)?;
            // A name clap would read as a flag is named by its UUID.
            let named = if command.starts_with('-') {
                id.to_string()
            } else {
                format::shell_word(&command)
            };
            let page = Page::of(format!("history {named}"), limit);
            (
                "command.history",
                Request::History {
                    command: id,
                    before: before_ms
                        .zip(before_run)
                        .map(|(accepted_ms, run)| HistoryCursor { accepted_ms, run }),
                    limit: page.size,
                },
                Some(page),
            )
        }
        CommandCommand::Proposals { id: Some(id), .. } => {
            ("command.proposals", Request::Proposal { id }, None)
        }
        CommandCommand::Proposals {
            id: None,
            after,
            limit,
        } => {
            let page = Page::of(String::from("proposals"), limit);
            let limit = page.size;
            (
                "command.proposals",
                Request::Proposals { after, limit },
                Some(page),
            )
        }
        CommandCommand::Approve { id, revision } => (
            "command.approve",
            Request::ResolveProposal {
                id,
                revision,
                approved: true,
            },
            None,
        ),
        CommandCommand::Reject { id, revision } => (
            "command.reject",
            Request::ResolveProposal {
                id,
                revision,
                approved: false,
            },
            None,
        ),
        CommandCommand::Run {
            command,
            revision,
            pr,
            issue,
            input,
            project,
            agent,
            account,
            idempotency_key,
            wait,
        } => {
            let subject = pr
                .map(|value| (SubjectKind::PullRequest, value))
                .or_else(|| issue.map(|value| (SubjectKind::Issue, value)))
                .map(|(kind, value)| Subject::parse(kind, &value))
                .transpose()
                .map_err(|error| AppError::new("command_subject", error))?;
            if input
                .as_ref()
                .is_some_and(|input| input.len() > cagents::commands::MAX_INPUT_BYTES)
            {
                return Err(AppError::new("command_input", "Input exceeds 4 KiB"));
            }
            let has_repo = subject
                .as_ref()
                .is_some_and(|subject| subject.repository.is_some());
            let project = if project.is_some() || (agent.is_none() && !has_repo) {
                Some(project_path(project)?)
            } else {
                None
            };
            let (command, revision) = match (Uuid::parse_str(&command), revision) {
                (Ok(id), Some(revision)) => (id, revision),
                _ => {
                    let details = command_details(&command, transport)?;
                    (details.id, revision.unwrap_or(details.revision))
                }
            };
            let request = RunRequest {
                command,
                revision,
                subject,
                input,
                project,
                agent,
                idempotency_key: idempotency_key.unwrap_or_else(Uuid::new_v4),
                // The command's provider is chosen when it runs, so a name is
                // looked up among every provider's accounts.
                account: super::accounts::reference::resolve_optional(account, None)?,
            };
            return run(request, wait, transport);
        }
    };
    let retry = match &request {
        Request::Create { request, .. } => Some((*request, None)),
        Request::Edit {
            request,
            id,
            revision,
            ..
        } => Some((*request, Some((*id, *revision)))),
        _ => None,
    };
    let response = transport.send(request, None).map_err(|error| {
        let Some((key, edit)) = retry else { return error };
        let (hint, details) = match edit {
            Some((id, revision)) => (
                format!(
                    "Retry with {} command edit {id} --revision {revision} --request-id {key} and the same definition",
                    format::program(),
                ),
                json!({"request_id": key, "command": id, "revision": revision}),
            ),
            None => (
                format!("Retry the same request with --request-id {key}"),
                json!({"request_id": key}),
            ),
        };
        retry_error(error, &hint, details)
    })?;
    // Whoever weighs an agent's change is told where it goes on by itself.
    let changes = match &response {
        Response::Proposal(proposal) => match (proposal.change, proposal.state) {
            (
                Change::Edit { command, .. },
                ProposalState::Pending | ProposalState::Approved { .. },
            ) => Some(command),
            _ => None,
        },
        _ => None,
    };
    let mut output = output(name, response, page.as_ref())?;
    if let Some(command) = changes {
        let automations = transport.automations_running(command);
        if let Some(warning) = Followers::of(automations.as_deref()).unattended() {
            output.human.push('\n');
            output.human.push_str(&warning);
        }
        // Null where it can't be told.
        output.data["automations"] = json!(automations);
    }
    Ok(output)
}

/// The command definition in the file at `path`, refusing a field commands
/// don't have: a misspelled `permission_mode` would otherwise be dropped and
/// the command would run in its default mode. `complete` fills in what it may
/// leave out.
fn definition_from(path: &Path, complete: impl FnOnce(&mut Value)) -> Result<Definition, AppError> {
    let invalid =
        |error: serde_json::Error| invalid_definition("command_definition", "command", error);
    let read = || -> Result<Definition, AppError> {
        let bytes = definition_bytes(path, "command_definition", "command")?;
        let definition: Definition = parse_definition(&bytes, complete).map_err(invalid)?;
        let known = serde_json::to_value(&definition).map_err(invalid)?;
        refuse_unknown_fields(&bytes, &known, "command_definition")?;
        Ok(definition)
    };
    read().map_err(|error| in_definition(path, error))
}

/// A page of a listing: how many rows it asked for, and the command that
/// lists it, with the `--limit` it was given, for a hint to add the next
/// page's cursor to, such as "cagents command history deploy --limit 5".
struct Page {
    size: u32,
    again: String,
    width: usize,
}

impl Page {
    /// The page `cagents command LISTING` reads given `limit`.
    fn of(listing: String, limit: Option<u32>) -> Self {
        let mut again = format!("{} command {listing}", format::program());
        if let Some(limit) = limit {
            again.push_str(&format!(" --limit {limit}"));
        }
        Self {
            // A page is at most 100 rows, as `--limit` is parsed.
            size: super::budget::page_size(limit.map(|limit| limit as usize)) as u32,
            again,
            width: super::budget::line_width(),
        }
    }

    /// Whether `rows` fill this page, so more may follow it: the daemon says
    /// nothing of what follows.
    fn full(&self, rows: usize) -> bool {
        rows >= self.size as usize
    }

    /// The hint that lists the page after this one, from `cursor`.
    fn next(&self, cursor: &str, what: &str) -> String {
        format::hint(&[(format!("{} {cursor}", self.again), what)])
    }
}

fn command_id(reference: &str, transport: &mut impl Transport) -> Result<Uuid, AppError> {
    match Uuid::parse_str(reference) {
        Ok(id) => Ok(id),
        Err(_) => Ok(command_details(reference, transport)?.id),
    }
}

fn command_details(
    reference: &str,
    transport: &mut impl Transport,
) -> Result<Box<Command>, AppError> {
    let id = Uuid::parse_str(reference);
    let by_name = id.is_err();
    let request = match id {
        Ok(id) => Request::Show { id },
        Err(_) => Request::Find {
            name: reference.to_owned(),
        },
    };
    let response = transport.send(request, None)?;
    if by_name
        && matches!(
            &response,
            Response::Refused(RunError::CommandUnavailable { command }) if command.is_nil()
        )
    {
        return Err(AppError {
            kind: "command_unavailable",
            message: format!(
                "No saved command is named {reference:?}; `{} command list` lists them",
                format::program()
            ),
            details: Some(json!({ "name": reference })),
        });
    }
    let Response::Command(command) = checked(response)? else {
        return Err(unexpected("the saved command"));
    };
    Ok(command)
}

fn output(
    name: &'static str,
    response: Response,
    page: Option<&Page>,
) -> Result<CommandOutput, AppError> {
    let (data, human) = render(checked(response)?, page)?;
    Ok(CommandOutput {
        command: name,
        data,
        human,
    })
}

fn unexpected(expected: &str) -> AppError {
    AppError::new(
        "protocol",
        format!("The background service did not return {expected}"),
    )
}

fn checked(response: Response) -> Result<Response, AppError> {
    match response {
        Response::Refused(error) => {
            // A refusal names an account by ID; say what it is called.
            let named = match &error {
                RunError::NoEligibleAccount {
                    earliest: Some(reset),
                } => super::accounts::reference::name_of(&reset.account),
                _ => None,
            };
            Err(refusal(error, named))
        }
        response => Ok(response),
    }
}

/// `error` as the CLI reports it, naming the account it concerns as `named`
/// where that is known.
fn refusal(error: RunError, named: Option<String>) -> AppError {
    let mut message = error.to_string();
    let kind = match &error {
        RunError::Unsupported => "command_unsupported",
        RunError::InvalidRequest(_) => "invalid_request",
        RunError::CommandUnavailable { .. } => "command_unavailable",
        RunError::CommandNameTaken { .. } => "command_name_taken",
        RunError::CommandChanged { .. } => "command_changed",
        RunError::UnknownRepository { .. } => "unknown_repository",
        RunError::AmbiguousRepository { projects, .. } => {
            message.push_str("\nPass one of these paths to --project:");
            for path in projects {
                let checkout = cagents::workspace_model::primary_checkout(path);
                message.push_str(&format!(
                    "\n  {}",
                    format::plain(&checkout.to_string_lossy())
                ));
            }
            "ambiguous_repository"
        }
        RunError::ProjectClosed { .. } => "project_closed",
        RunError::NoFocusedProject => "no_focused_project",
        RunError::NoEligibleAccount { earliest } => {
            if let Some(reset) = earliest {
                message.push_str(&format!(
                    " ({})",
                    named.unwrap_or_else(|| reset.account.to_string())
                ));
            }
            "no_eligible_account"
        }
        RunError::LoginNeeded { .. } => "login_needed",
        RunError::ModelNotOffered { .. } => "model_not_offered",
        RunError::ContextUnavailable(_) => "context_unavailable",
        RunError::PermissionDenied(_) => "permission_denied",
        RunError::IdempotencyConflict => "idempotency_conflict",
        RunError::Unavailable(_) => "unavailable",
        RunError::RunUnreadable(_) => "run_unreadable",
    };
    AppError {
        kind,
        message,
        details: Some(json!(error)),
    }
}

fn run_retry_hint(command: Uuid, revision: u64, key: Uuid, project: Option<&Path>) -> String {
    let project_arg = project.map_or_else(String::new, |path| {
        format!(" --project {}", format::shell_word(&path.to_string_lossy()))
    });
    format!(
        "Retry with {} command run {command} --revision {revision} --idempotency-key {key}{project_arg} and the same run options",
        format::program()
    )
}

pub(super) fn retry_error(mut error: AppError, hint: &str, fields: Value) -> AppError {
    if !matches!(error.kind, "connection" | "timeout") {
        return error;
    }
    error.message.push_str(&format!(". {hint}"));
    let mut details = match error.details.take() {
        Some(Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    details.extend(
        fields
            .as_object()
            .expect("retry fields are an object")
            .clone(),
    );
    error.details = Some(Value::Object(details));
    error
}

fn run(
    request: RunRequest,
    wait: cagents::control::grammar::agents::WaitArgs,
    transport: &mut impl Transport,
) -> Result<CommandOutput, AppError> {
    let key = request.idempotency_key;
    let revision = request.revision;
    let command = request.command;
    let project = request.project.clone();
    // Sent with a link only when `--project` named it.
    let named = project.as_deref().filter(|_| {
        request
            .subject
            .as_ref()
            .is_some_and(|subject| subject.repository.is_some())
    });
    let retry_hint = || run_retry_hint(command, revision, key, project.as_deref());
    let response = transport
        .send(Request::Run(request), None)
        .map_err(|error| {
            let mut fields =
                json!({"command": command, "revision": revision, "idempotency_key": key});
            if let Some(project) = &project {
                fields["project"] = json!(project.to_string_lossy());
            }
            retry_error(error, &retry_hint(), fields)
        })?;
    let Response::Run(receipt) = checked(response)? else {
        return Err(unexpected("a command run"));
    };
    let needs_confirmation = matches!(&*receipt, RunOutcome::AwaitingConfirmation(_));
    let (disposition, confirmation, summary) = match *receipt {
        RunOutcome::Started(run) => ("started", "Accepted", run),
        RunOutcome::AlreadyRunning(run) => ("already_running", "Already running", run),
        RunOutcome::Replayed(run) => ("replayed", "Already accepted", run),
        RunOutcome::AwaitingConfirmation(run) => {
            ("awaiting_confirmation", "Confirm the run in cagents", run)
        }
        RunOutcome::ContinuedInBackground(run) => (
            "continued_in_background",
            "Accepted in the background because cagents has no open window",
            run,
        ),
    };
    let mut human = if needs_confirmation {
        format!("{confirmation}. Run {}", summary.id)
    } else {
        format!(
            "{confirmation}. Run {} · agent {}",
            summary.id, summary.agent
        )
    };
    // A pull request's or issue's URL can choose another project than the one
    // given or the caller's.
    human.push_str(&format!(
        "\nProject {}",
        format::project_location(&summary.project)
    ));
    match summary.waits {
        Some(cagents::commands::RunWait::Slot) => {
            human.push_str("\nWaiting for an agent slot.");
            if let Some(note) = summary.slots.and_then(|slots| slots.interrupted_note()) {
                human.push('\n');
                human.push_str(&note);
            }
        }
        Some(cagents::commands::RunWait::Agent) => {
            human.push_str("\nWaiting for the agent to finish its current turn.");
        }
        Some(cagents::commands::RunWait::Other) => {
            human.push_str("\nWaiting to start.");
        }
        None => {}
    }
    if let Some(note) = &summary.unlisted {
        human.push('\n');
        human.push_str(&cagents::hidden_text::shown_line(note));
    }
    let mut data = json!({
        "run": summary,
        "disposition": disposition,
        "idempotency_key": key,
    });
    let overridden = named.and_then(|named| overridden_project(named, &summary.project));
    let notice = overridden.as_deref().map(|named| {
        let used = format::project_location(&summary.project);
        format!(
            "The link belongs to {used}, not to {}, which --project named, so the run is in {used}",
            format::project_location(named)
        )
    });
    let project_from_link = json!({"named": overridden, "used": summary.project});
    if let Some(notice) = &notice {
        human.push_str(&format!("\n{notice}."));
        data["project_from_link"] = project_from_link.clone();
    }
    if wait.wait && needs_confirmation {
        data["ended_by"] = json!("confirmation");
        data["outcome"] = json!(WaitOutcome::Waiting);
    } else if wait.wait {
        let id = summary.id;
        let deadline = Instant::now() + Duration::from_secs_f64(wait.timeout);
        let waited = wait_for_run(id, deadline, transport).map_err(|mut error| {
            error
                .message
                .push_str(&format!(". Run {id} was accepted. {}", retry_hint()));
            if let Some(notice) = &notice {
                error.message.push_str(&format!(". {notice}"));
            }
            error.details = Some(json!({
                "run": id,
                "command": command,
                "revision": revision,
                "idempotency_key": key,
                "refusal": error.details,
            }));
            if let (Some(project), Some(details)) = (&project, &mut error.details) {
                details["project"] = json!(project.to_string_lossy());
            }
            if let (Some(_), Some(details)) = (&notice, &mut error.details) {
                details["project_from_link"] = project_from_link;
            }
            error
        })?;
        if let Some(run) = waited.run {
            let execution = &run.execution;
            data["run"] = json!(run.summary);
            data["execution"] = json!(execution);
            human.push_str(&format!(
                "\n{}",
                super::agents::state_label(execution.state)
            ));
            if let Some(diagnostic) = &execution.result.diagnostic {
                human.push_str(&format!("\n{}", format::daemon_diagnostic(diagnostic)));
            }
            if !execution.result.text.is_empty() {
                human.push('\n');
                human.push_str(&execution.result.text);
            }
            if waited.messages.is_empty() {
                data["ended_by"] = json!("runs");
                data["outcome"] = json!(super::agents::run_outcome(execution.state));
            } else {
                data["ended_by"] = json!("messages");
                data["outcome"] = json!(WaitOutcome::Waiting);
                data["messages"] = json!(waited.messages);
                human.push_str(&super::agents::arrived_lines(&waited.messages));
                human.push('\n');
                human.push_str(&format::hint(&[super::messages::reply_step(
                    &format::program(),
                    &waited.messages,
                )]));
            }
        } else {
            data["ended_by"] = json!("timeout");
            data["outcome"] = json!(WaitOutcome::TimedOut);
            human.push_str("\nTimed out waiting. The run can continue.");
        }
    }
    Ok(CommandOutput {
        command: "command.run",
        data,
        human,
    })
}

/// The project at `named`, when a link's run went to `used` instead. None when
/// they are one project, or when one is a fork of the other's repository as far
/// as their checkouts say: whoever named either then meant this work.
fn overridden_project(named: &Path, used: &Path) -> Option<PathBuf> {
    // A folder inside the project, such as a submodule, is the project too.
    let run_project = cagents::workspace_model::ModelProject {
        repository: used.to_path_buf(),
        name: String::new(),
        kind: cagents::model::ProjectKind::Git,
        ordinal: 0,
    };
    if named == used
        || cagents::project_location::place_among(named, std::slice::from_ref(&run_project))
            .project
            .is_some()
    {
        return None;
    }
    let named = super::resolve_project_at(named, None)
        .map_or_else(|_| named.to_path_buf(), |location| location.key);
    if named == used {
        return None;
    }
    let used = github_repositories(used);
    let related = github_repositories(&named)
        .iter()
        .any(|repository| used.iter().any(|other| other.same_repository(repository)));
    (!related).then_some(named)
}

/// The GitHub repositories the checkout of `project` names: its remotes', and
/// the one `gh repo set-default` chose, which for a fork may be a parent that no
/// remote has. None when they can't be read.
fn github_repositories(project: &Path) -> Vec<cagents::github_identity::GitHubRepoKey> {
    use cagents::{github::remote_repository_key, github_identity::GitHubRepoKey};
    let remotes = cagents::repository::RepositoryService::system("git")
        .remotes(project, &cagents::process::CancellationToken::new())
        .unwrap_or_default();
    remotes
        .iter()
        .filter_map(|remote| {
            let key = remote_repository_key(remote.fetch_url.as_deref()?)?;
            let default = remote
                .gh_resolved
                .as_deref()
                .and_then(|resolved| resolved.split_once('/'))
                .and_then(|(owner, name)| {
                    GitHubRepoKey::new(key.host.clone(), key.port, owner, name).ok()
                });
            Some(std::iter::once(key).chain(default))
        })
        .flatten()
        .collect()
}

#[derive(Default)]
struct Waited {
    run: Option<Box<Run>>,
    messages: Vec<Message>,
}

fn wait_for_run(
    id: cagents::model::RunId,
    deadline: Instant,
    transport: &mut impl Transport,
) -> Result<Waited, AppError> {
    let mut read_mail = true;
    while Instant::now() < deadline {
        let io_deadline = Instant::now() + io_timeout();
        let response = match transport.send(Request::ShowRun { id }, Some(deadline)) {
            Ok(response) => checked(response)?,
            Err(error)
                if error.kind == "timeout"
                    && (deadline <= io_deadline || Instant::now() >= deadline) =>
            {
                return Ok(Waited::default());
            }
            Err(error) => return Err(error),
        };
        let Response::RunStatus(run) = response else {
            return Err(unexpected("the command run status"));
        };
        if run.summary.id != id || run.execution.id != id {
            return Err(unexpected("the requested command run"));
        }
        if run.execution.state.wait_ready() {
            return Ok(Waited {
                run: Some(run),
                messages: Vec::new(),
            });
        }
        if Instant::now() >= deadline {
            return Ok(Waited::default());
        }
        if read_mail {
            match transport.read_wait_mail(deadline) {
                Ok(messages) if !messages.is_empty() => {
                    return Ok(Waited {
                        run: Some(run),
                        messages,
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind == "timeout" => {
                    if Instant::now() >= deadline {
                        return Ok(Waited::default());
                    }
                    tracing::debug!(
                        error = %error.message,
                        "timed out reading messages while waiting; continuing"
                    );
                }
                Err(error) if error.kind == "connection" && Instant::now() >= deadline => {
                    return Err(error);
                }
                Err(error) => {
                    tracing::debug!(error = %error.message, "cannot read messages while waiting");
                    read_mail = false;
                }
            }
        }
        thread::sleep(
            Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    Ok(Waited::default())
}

/// `response` as JSON and text. A listing's text ends, where it fills
/// `page`, with the command that lists the next.
fn render(response: Response, page: Option<&Page>) -> Result<(Value, String), AppError> {
    let full = |rows| page.filter(|page| page.full(rows));
    Ok(match response {
        Response::Listed(commands) => {
            let mut human = format::table(
                ["COMMAND", "REVISION", "NAME", "ACCEPTS"],
                commands
                    .iter()
                    .map(|command| {
                        [
                            command.id.to_string(),
                            command.revision.to_string(),
                            command.name.clone(),
                            match command.accepts {
                                Accepts::Nothing => "No context",
                                Accepts::PullRequest => "Pull request",
                                Accepts::Issue => "Issue",
                            }
                            .into(),
                        ]
                    })
                    .collect(),
                "No saved commands",
            );
            let next = commands
                .last()
                .zip(full(commands.len()))
                .map(|(command, page)| {
                    human.push('\n');
                    human.push_str(&page.next(
                        &format!("--after {}", command.id),
                        "lists the commands after these",
                    ));
                    command.id
                });
            (
                json!({ "commands": rows(&commands, command_words), "next": next }),
                human,
            )
        }
        Response::Command(command) => {
            let creator = match &command.created_by {
                CreatedBy::User => "the user".to_owned(),
                CreatedBy::Agent { lineage, name } => match format::shown(name) {
                    Some(name) => format!("{name} ({lineage})"),
                    None => lineage.to_string(),
                },
            };
            (
                json!({ "command": command }),
                format!(
                    "{} · revision {}\nCreated by {creator}\n{}",
                    command.id,
                    command.revision,
                    json_definition(&command.definition)?,
                ),
            )
        }
        Response::Removed => (
            json!({ "removed": true }),
            "Command removed. Its runs remain in history.".into(),
        ),
        Response::History(history) => {
            // An input can be 4 KiB, so each run's is cut to its line, then
            // its project's path; `--json` has them whole.
            let mut human = super::budget::fitted_table(
                ["RUN", "REVISION", "STATE", "PROJECT", "INPUT"],
                history
                    .iter()
                    .map(|run| {
                        [
                            run.id.to_string(),
                            run.provenance.revision.to_string(),
                            command_run_state_label(run).into(),
                            format::project_location(&run.project),
                            run.input.clone().unwrap_or_default(),
                        ]
                    })
                    .collect(),
                super::budget::Fit {
                    flex: 4,
                    paths: &[3],
                },
                page.map_or(super::budget::LINE_WIDTH, |page| page.width),
                "No command runs",
            );
            let next = history.last().zip(full(history.len())).map(|(last, page)| {
                human.push('\n');
                human.push_str(&page.next(
                    &format!("--before-ms {} --before-run {}", last.accepted_ms, last.id),
                    "lists earlier runs",
                ));
                HistoryCursor {
                    accepted_ms: last.accepted_ms,
                    run: last.id,
                }
            });
            (
                json!({ "runs": rows(&history, run_words), "next": next }),
                human,
            )
        }
        Response::Proposals(proposals) => {
            let mut human = format::table(
                ["PROPOSAL", "REVISION", "NAME", "STATE"],
                proposals
                    .iter()
                    .map(|proposal| {
                        [
                            proposal.id.to_string(),
                            proposal.revision.to_string(),
                            proposal.name.clone(),
                            proposal_state(proposal.state).into(),
                        ]
                    })
                    .collect(),
                "No pending proposals",
            );
            let next = proposals
                .last()
                .zip(full(proposals.len()))
                .map(|(proposal, page)| {
                    human.push('\n');
                    human.push_str(&page.next(
                        &format!("--after {}", proposal.id),
                        "lists the proposals after these",
                    ));
                    proposal.id
                });
            (
                json!({ "proposals": rows(&proposals, proposal_words), "next": next }),
                human,
            )
        }
        Response::Proposal(proposal) => {
            let change = match proposal.change {
                Change::Create => "Create a command".to_owned(),
                Change::Edit { command, revision } => {
                    format!("Edit command {command} at revision {revision}")
                }
            };
            let state = match proposal.state {
                ProposalState::Approved {
                    target: command,
                    revision,
                } => {
                    format!("Approved command {command} at revision {revision}")
                }
                state => proposal_state(state).into(),
            };
            let effective = json_definition(&proposal.definition)?;
            let definitions = if proposal.requested == proposal.definition {
                effective
            } else {
                format!(
                    "Requested definition\n{}\nDefinition with permission limits\n{effective}",
                    json_definition(&proposal.requested)?,
                )
            };
            (
                json!({ "proposal": proposal }),
                format!(
                    "{} · revision {} · {state}\n{change}\nSubmitted {}\n{definitions}",
                    proposal.id,
                    proposal.revision,
                    format::relative_time(proposal.created_ms, super::sessions::now_ms()),
                ),
            )
        }
        _ => return Err(unexpected("the command operation's result")),
    })
}

/// `items` as a listing's JSON rows, their enumerations respelled by `words`
/// as other listings name them.
fn rows<T: serde::Serialize>(items: &[T], words: fn(&mut Value)) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            let mut row = json!(item);
            words(&mut row);
            row
        })
        .collect()
}

fn command_words(row: &mut Value) {
    respell(row, "/created_by");
    if let Some(providers) = row["providers"].as_array_mut() {
        providers.iter_mut().for_each(provider_word);
    }
}

fn proposal_words(row: &mut Value) {
    respell(row, "/change");
    respell(row, "/state");
}

fn run_words(row: &mut Value) {
    respell(row, "/state");
    respell(row, "/origin");
    let Some(routing) = row
        .pointer_mut("/routing")
        .filter(|value| value.is_object())
    else {
        return;
    };
    routing_words(routing);
    if let Some(refused) = routing["refused"].as_array_mut() {
        refused.iter_mut().for_each(routing_words);
    }
}

/// The provider and reason of an account routing chose or refused.
fn routing_words(choice: &mut Value) {
    provider_word(&mut choice["provider"]);
    respell(choice, "/reason");
    respell(choice, "/reason/missing_usage/gap");
    respell(choice, "/reason/usage_unconfirmed/gap");
}

fn respell(row: &mut Value, field: &str) {
    if let Some(value) = row.pointer_mut(field) {
        *value = super::fields::word(value.take());
    }
}

fn provider_word(value: &mut Value) {
    if let Ok(provider) = serde_json::from_value::<cagents::agent::Provider>(value.clone()) {
        *value = json!(provider.executable());
    }
}

fn command_run_state_label(run: &cagents::commands::RunSummary) -> &'static str {
    use cagents::{agent_execution::State, commands::RunWait};
    match (run.state, run.waits) {
        (State::Accepted, Some(RunWait::Slot)) => "Waiting for an agent slot",
        (State::Accepted, Some(RunWait::Agent)) => "Waiting for agent",
        (State::Accepted, Some(RunWait::Other)) => "Waiting",
        _ => super::agents::state_label(run.state),
    }
}

fn proposal_state(state: ProposalState) -> &'static str {
    match state {
        ProposalState::Pending => "Awaiting user approval",
        ProposalState::Approved { .. } => "Approved",
        ProposalState::Declined => "Rejected",
    }
}

fn json_definition(definition: &Definition) -> Result<String, AppError> {
    serde_json::to_string_pretty(definition)
        .map_err(|error| AppError::new("command_definition", error))
}

#[cfg(test)]
mod tests;
