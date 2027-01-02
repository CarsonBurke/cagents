//! Explicit user management of daemon-owned schedules. Revision and request
//! identities make confirmations and retries independent of CLI process life.
use super::*;
use cagents::agent_execution::Surface;
use cagents::automations::{
    Automation, BotRef, Definition, HistoryCursor, Request, Response, SessionMode, StartProblem,
    Visibility,
};
use cagents::hidden_text;
use std::borrow::Cow;
use uuid::Uuid;

pub(in crate::control) mod devices;
mod facts;
mod images;
mod named;
mod proposals;
mod share;
mod triggers;

pub(super) fn execute(command: AutomationCommand) -> Result<CommandOutput, AppError> {
    execute_with_context(command, &ServiceRequestContext::capture())
}

pub(super) fn execute_with_context(
    command: AutomationCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut bots = named::Bots::new(context);
    let mut command = match command {
        AutomationCommand::Proposals { id: None } => return proposals::list(context),
        AutomationCommand::Proposals { id: Some(id) } => return proposals::show(id, context),
        AutomationCommand::Approve { id, revision } => {
            return proposals::resolve(id, revision, true, context);
        }
        AutomationCommand::Decline { id, revision } => {
            return proposals::resolve(id, revision, false, context);
        }
        AutomationCommand::Duplicate { id } => {
            return share::duplicate(bots.id(id)?, context);
        }
        AutomationCommand::Export { ids, output } => {
            let ids = ids.into_iter().map(|bot| bots.id(bot));
            return share::export(ids.collect::<Result<_, _>>()?, output.as_deref(), context);
        }
        AutomationCommand::Import {
            file,
            project,
            request_id,
        } => return share::import(&file, project, request_id, context),
        AutomationCommand::Trigger {
            id,
            input,
            stdin,
            source,
            request_id,
        } => {
            return execute_trigger(bots.id(id)?, input, stdin, source, request_id, context);
        }
        AutomationCommand::Devices {
            id,
            devices: chosen,
            every,
            none,
        } => {
            use devices::Choice;
            let choice = match (every, none, chosen) {
                (true, _, again) => Choice::Every(again),
                (_, true, _) => Choice::None,
                (_, _, chosen) if chosen.is_empty() => Choice::Read,
                (_, _, chosen) => Choice::These(chosen),
            };
            return devices::execute(bots.id(id)?, choice, context);
        }
        AutomationCommand::Triggers { id } => return triggers::list(bots.id(id)?, context),
        AutomationCommand::AddTrigger {
            id,
            revision,
            definition,
        } => return triggers::add(bots.id(id)?, revision, &definition, context),
        AutomationCommand::EditTrigger {
            id,
            trigger,
            revision,
            definition,
        } => return triggers::edit(bots.id(id)?, trigger, revision, &definition, context),
        AutomationCommand::RemoveTrigger {
            id,
            trigger,
            revision,
        } => return triggers::remove(bots.id(id)?, trigger, revision, context),
        command => command,
    };
    let authority = &context.authority;
    let wait = match &command {
        AutomationCommand::Propose {
            wait: true,
            wait_seconds,
            ..
        }
        | AutomationCommand::Proposal {
            wait: true,
            wait_seconds,
            ..
        } => Some(*wait_seconds),
        _ => None,
    };
    let limit = match &command {
        AutomationCommand::List { limit, .. }
        | AutomationCommand::History { limit, .. }
        | AutomationCommand::Audit { limit, .. } => *limit,
        _ => None,
    };
    let images = match &mut command {
        AutomationCommand::Propose { images, .. }
        | AutomationCommand::Create { images, .. }
        | AutomationCommand::Edit { images, .. } => std::mem::take(images),
        _ => Vec::new(),
    };
    // Saved as it is, a bot is read first for the definition to send.
    let unchanged = match &command {
        AutomationCommand::Edit {
            revision,
            definition: None,
            ..
        } => Some(*revision),
        _ => None,
    };
    let (name, mut request) = request(command, &mut |bot| bots.id(bot))?;
    let (again, page) = again(&request, limit, &super::format::program());
    let starts = match &request {
        Request::SetEnabled {
            id, enabled: true, ..
        }
        | Request::RunNow { id, .. } => Some(*id),
        _ => None,
    };
    // Where the first page of this computer's ends, a person is told of the
    // computers that may have more. An agent can't read those.
    let elsewhere = match &request {
        Request::List { after: None, .. }
            if !cagents::device::is_remote() && !context.hosted_agent() =>
        {
            elsewhere(&cagents::device::list().unwrap_or_default())
        }
        _ => None,
    };
    let proposed = match &request {
        Request::Propose { request, .. } => Some(*request),
        _ => None,
    };
    // The request may have arrived, and its ID have been made up here.
    let retryable = |error| match proposed {
        Some(key) => super::commands::retry_error(
            error,
            &format!("Retry the same request from this folder with --request-id {key}"),
            json!({"request_id": key}),
        ),
        None => error,
    };
    if unchanged.is_some() || !request.allowed_from_hosted_conversation() {
        person_only(
            context,
            if matches!(request, Request::PromptDecisions { .. }) {
                "Only the person can read what a bot decided"
            } else {
                "An agent can't change bots. `cagents bot propose` asks the person to approve one"
            },
        )?;
    }
    let images = images::keep(&images)?;
    let mut client = context.connect()?;
    if unchanged.is_none() && !images.is_empty() {
        let saved = match &request {
            Request::Edit { id, definition, .. } if definition.bot.images.is_none() => match client
                .automation_with_visibility(authority.clone(), Request::Show { id: *id })
                .map_err(protocol_error)?
            {
                Response::Automation(saved) => saved.definition.bot.images,
                _ => None,
            },
            _ => None,
        };
        if let Request::Propose { definition, .. }
        | Request::Create { definition, .. }
        | Request::Edit { definition, .. } = &mut request
        {
            let of = &mut definition.bot.images;
            of.get_or_insert_with(|| saved.unwrap_or_default())
                .extend(images.iter().cloned());
        }
    }
    let mut reply = match client.automation_with_visibility(authority.clone(), request) {
        Ok(reply) => reply,
        Err(error) => {
            let mut error = protocol_error(error);
            if let Some(id) =
                starts.filter(|_| StartProblem::folder_doubt(&error.message).is_some())
                && let Ok(Response::Automation(automation)) =
                    client.automation_with_visibility(authority.clone(), Request::Show { id })
            {
                error.message.push('\n');
                error.message.push_str(&confirm_folder_hint(&automation));
            }
            return Err(retryable(error));
        }
    };
    if let Some(revision) = unchanged {
        let Response::Automation(mut saved) = reply else {
            return Err(AppError::new(
                "protocol",
                "The background service did not return the saved bot",
            ));
        };
        if !images.is_empty() {
            let of = &mut saved.definition.bot.images;
            of.get_or_insert_default().extend(images);
        }
        reply = client
            .automation_with_visibility(
                authority.clone(),
                Request::Edit {
                    id: saved.id,
                    revision,
                    definition: saved.definition,
                },
            )
            .map_err(protocol_error)?;
    }
    if let Some(seconds) = wait {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while let Response::Proposal(proposal) = &reply {
            if proposal.state != cagents::automations::ProposalState::Pending
                || Instant::now() >= deadline
            {
                break;
            }
            let id = proposal.id;
            std::thread::sleep(
                Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
            );
            if Instant::now() >= deadline {
                break;
            }
            match poll_proposal(deadline, |request_deadline| {
                super::patience::patiently(&mut client, Some(deadline), |client| {
                    // A daemon that takes over gets a reply budget of its own.
                    let until = request_deadline.max(deadline.min(Instant::now() + io_timeout()));
                    client.automation_with_visibility_until(
                        authority.clone(),
                        Request::Proposal { id },
                        until,
                    )
                })
            })
            .map_err(retryable)?
            {
                Some(current) => reply = current,
                None => break,
            }
        }
    }
    let mut output = response_output(
        name,
        reply,
        wait.is_some(),
        unchanged.is_some(),
        context.hosted_agent(),
        &again,
        page,
        now_ms(),
    );
    if let Some(elsewhere) = elsewhere {
        output.human.push('\n');
        output.human.push_str(&elsewhere);
    }
    Ok(output)
}

/// That the `saved` computers have bots of their own, and how to list one's.
fn elsewhere(saved: &[cagents::device::Device]) -> Option<String> {
    let first = saved.first()?;
    let names: Vec<_> = saved
        .iter()
        .map(|device| super::format::visible(&device.name))
        .collect();
    Some(format!(
        "(bots on other computers aren't listed: {}; `{} bot list` lists one's)",
        names.join(", "),
        super::format::device_program(&first.name)
    ))
}

/// Formats a daemon `Response` into the CLI's JSON payload, human text, and
/// scriptable exit outcome.
fn response_output(
    command: &'static str,
    reply: Response,
    waited: bool,
    unchanged: bool,
    hosted: bool,
    again: &str,
    page: usize,
    now_ms: u64,
) -> CommandOutput {
    let outcome = match (&reply, waited) {
        (Response::Proposal(proposal), true) => Some(proposal_outcome(&proposal.state)),
        (Response::Firing(firing), _) => firing_outcome(firing.state),
        _ => None,
    };
    let (mut data, human) = match reply {
        Response::Proposal(proposal) => {
            let human = match &proposal.state {
                cagents::automations::ProposalState::Pending => format!(
                    "{}\tAwaiting user approval in cagents. No schedule is enabled.",
                    proposal.id
                ),
                cagents::automations::ProposalState::Approved {
                    target: automation,
                    revision: execution_revision,
                } => format!(
                    "{}\tApproved as bot {automation}, execution revision {execution_revision}",
                    proposal.id
                ),
                cagents::automations::ProposalState::Declined => {
                    format!("{}\tUser declined. No schedule was created.", proposal.id)
                }
            };
            (json!({"proposal":proposal}), human)
        }
        Response::Proposals(proposals) => (
            json!({"proposals":proposals}),
            "Requests to add bots".into(),
        ),
        Response::Listed(entries) => {
            let mut human = list_human(&entries, again, page, now_ms);
            if entries.is_empty() && hosted {
                human.push_str(" in this project");
            }
            (json!({"automations": entries}), human)
        }
        Response::Automation(automation) => {
            let mut human = automation_human(&automation, unchanged, hosted, now_ms);
            // Those of a saved command are there already.
            if command == "automation.show" && automation.definition.command.is_none() {
                human.push_str("\nInstructions:");
                human.push_str(&indented(&automation.definition.prompt));
            }
            (json!({"automation": automation}), human)
        }
        Response::Firing(firing) => {
            let human = firing_human(&firing, now_ms);
            (json!({"firing": firing}), human)
        }
        Response::History(history) => {
            let human = history_human(&history, again, now_ms);
            (json!({"history": history}), human)
        }
        Response::Audit(page) => {
            let human = audit_human(&page, again, now_ms);
            (json!({"audit": page}), human)
        }
        Response::Detail(detail) => {
            let human = detail_human(&detail, now_ms);
            (json!({"run": detail}), human)
        }
        Response::Removed => (
            json!({"removed": true}),
            "Bot removed. Past runs remain in history.".into(),
        ),
        Response::CancellationRequested => (
            json!({"cancellation_requested": true}),
            "Cancellation requested; inspect the run for its confirmed outcome.".into(),
        ),
        Response::PromptAnswering(status) => {
            let human = answering_human(&status);
            (json!({"answering": status}), human)
        }
        Response::PromptDecisions(decisions) => {
            let human = decisions_human(&decisions);
            (json!({"decisions": decisions}), human)
        }
    };
    if let Some(outcome) = outcome {
        data["outcome"] = json!(outcome);
    }
    CommandOutput {
        command,
        data,
        human,
    }
}

/// Refuses an agent what only the person may do, saying `refusal`.
fn person_only(context: &ServiceRequestContext, refusal: &str) -> Result<(), AppError> {
    if context.hosted_agent() {
        return Err(AppError::new("automation_authority", refusal));
    }
    Ok(())
}

fn when_human(when: &cagents::automations::When) -> String {
    match when {
        cagents::automations::When::Schedule(schedule) => format!(
            "{} ({})",
            schedule.pattern.phrase(),
            super::format::plain(&schedule.timezone)
        ),
        cagents::automations::When::PermissionPrompt { .. }
        | cagents::automations::When::PullRequestMerged { .. }
        | cagents::automations::When::StewardQueue { .. } => {
            when.event_summary().unwrap_or_default().to_owned()
        }
        cagents::automations::When::External { .. }
        | cagents::automations::When::ShellCommand { .. } => {
            let said = when
                .labeled_external()
                .unwrap_or_else(|| when.trigger_summary());
            super::format::plain(&said)
        }
    }
}

/// All of a trigger's command, with nothing hidden.
fn shell_trigger_human(command: &str, interval_seconds: u32, timeout_seconds: u32) -> String {
    let mut detail =
        format!("Shell trigger (every {interval_seconds}s, timeout {timeout_seconds}s):");
    for line in shown(command, hidden_text::reveal_command).lines() {
        detail.push_str("\n    ");
        detail.push_str(line);
    }
    detail
}

fn execute_trigger(
    id: Uuid,
    input: Option<String>,
    stdin: bool,
    source: Option<String>,
    request_id: Option<Uuid>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    use std::io::Read;
    person_only(context, "An agent can't trigger bots")?;
    let input = if stdin {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take((cagents::automations::MAX_TRIGGER_INPUT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| AppError::new("io", format!("Cannot read trigger input: {error}")))?;
        if bytes.len() > cagents::automations::MAX_TRIGGER_INPUT_BYTES {
            return Err(AppError::new(
                "invalid_request",
                format!(
                    "Trigger input exceeds {} bytes",
                    cagents::automations::MAX_TRIGGER_INPUT_BYTES
                ),
            ));
        }
        let buf = String::from_utf8(bytes)
            .map_err(|_| AppError::new("invalid_request", "Trigger input must be valid UTF-8"))?;
        Some(buf)
    } else {
        input
    };
    let external = cagents::automations::ExternalTrigger { input, source };
    external
        .validate()
        .map_err(|message| AppError::new("invalid_request", message))?;
    let mut client = context.connect()?;
    let saved = match client
        .automation_with_visibility(context.authority.clone(), Request::Show { id })
        .map_err(protocol_error)?
    {
        Response::Automation(saved) => saved,
        _ => {
            return Err(AppError::new(
                "protocol",
                "The daemon did not return the saved bot",
            ));
        }
    };
    if !saved.enabled {
        return Err(AppError::new(
            "invalid_request",
            "This bot is paused. Turn it on before triggering it externally.",
        ));
    }
    let req_id = request_id.unwrap_or_else(Uuid::new_v4);
    let reply = client
        .automation_with_visibility(
            context.authority.clone(),
            Request::RunNow {
                id,
                execution_revision: saved.execution_revision,
                request: req_id,
                confirmed: true,
                shown_command: saved
                    .definition
                    .command
                    .as_ref()
                    .and_then(|command| command.revision),
                external: Some(external),
            },
        )
        .map_err(|error| {
            let error = protocol_error(error);
            if request_id.is_none() {
                super::commands::retry_error(
                    error,
                    &format!("Retry with --request-id {req_id}"),
                    json!({"request_id": req_id}),
                )
            } else {
                error
            }
        })?;
    Ok(response_output(
        "automation.trigger",
        reply,
        false,
        false,
        context.hosted_agent(),
        "",
        0,
        now_ms(),
    ))
}

/// `automation`, its revisions and configuration, why it is paused, and what
/// turns it on again. One just saved `unchanged` has its folder. Only the
/// person can confirm one, so an agent `hosted` here isn't told how.
fn automation_human(automation: &Automation, unchanged: bool, hosted: bool, now_ms: u64) -> String {
    let mut lines = vec![
        format!(
            "{}\t{}\trevision {}\texecution revision {}",
            automation.id,
            if automation.enabled {
                "enabled"
            } else {
                "paused"
            },
            automation.revision,
            automation.execution_revision,
        ),
        cagents::hidden_text::shown_line(&automation.definition.name).into_owned(),
    ];
    lines.extend(triggers::starts(&automation.definition));
    if automation.definition.bot.pinned || automation.definition.bot.project_agnostic {
        let mut flags = Vec::new();
        if automation.definition.bot.pinned {
            flags.push("pinned");
        }
        if automation.definition.bot.project_agnostic {
            flags.push("project-agnostic");
        }
        lines.push(format!("Bot: {}", flags.join(", ")));
    }
    let agent = &automation.definition.agent;
    let mut agent_line = format!("Agent: {}", agent.provider.executable());
    if let Some(model) = &agent.model {
        agent_line.push_str(&format!(" · {}", super::format::plain(model)));
    }
    if let Some(effort) = &agent.reasoning_effort {
        agent_line.push_str(&format!(" · {}", super::format::plain(effort)));
    }
    if let Some(account) = &agent.account {
        agent_line.push_str(&format!(
            " · account {}",
            super::format::plain(&account.to_string())
        ));
    }
    lines.push(agent_line);
    lines.push(format!(
        "Directory: {}",
        super::format::plain(&agent.target.directory.to_string_lossy())
    ));
    if automation.enabled
        && let Some(next) = &automation.next
    {
        let when = super::format::relative_time(next.due_ms, now_ms);
        let local = super::format::plain(&next.local);
        if local.trim().is_empty() {
            lines.push(format!("Next run: {when}"));
        } else {
            lines.push(format!("Next run: {local} ({when})"));
        }
    }
    if let Some(command) = &automation.definition.command {
        let mut runs = format!(
            "runs the saved command {}",
            shown(&command.name, hidden_text::reveal_line)
        );
        if let Some(revision) = command.revision {
            runs.push_str(&format!(" at command revision {revision}"));
        }
        // What enabling or running it with that revision agrees to.
        runs.push_str(", which tells the agent:");
        runs.push_str(&indented(&automation.definition.prompt));
        lines.push(runs);
    }
    lines.extend(
        automation
            .definition
            .images()
            .iter()
            .map(|image| format!("{}: {}", image.label(), images::shown(image))),
    );
    let active: Vec<String> = automation.held().map(|id| id.to_string()).collect();
    match active.as_slice() {
        [] => {}
        [only] => lines.push(format!("Active run: {only}")),
        several => lines.push(format!("Active runs: {}", several.join(", "))),
    }
    let why = automation.paused_because.as_deref();
    if let Some(why) = why.or(automation.blocked.as_deref()) {
        lines.push(recorded(why));
    }
    if !hosted {
        if why.and_then(StartProblem::folder_doubt).is_some() {
            lines.push(confirm_folder_hint(automation));
        } else if unchanged && !automation.enabled {
            lines.push(super::format::hint(&[enabling(automation)]));
        }
    }
    lines.join("\n")
}

/// The step that turns on `automation` as it was just shown.
fn enabling(automation: &Automation) -> (String, &'static str) {
    let command = automation
        .definition
        .command
        .as_ref()
        .and_then(|command| command.revision)
        .map_or_else(String::new, |revision| {
            format!(" --command-revision {revision}")
        });
    (
        format!(
            "{} bot enable {} --revision {}{command} --confirm",
            super::format::program(),
            automation.id,
            automation.revision
        ),
        "turns it on",
    )
}

/// `text` with what it hides written out.
fn shown(text: &str, reveal: fn(&str) -> Option<String>) -> Cow<'_, str> {
    reveal(text).map_or(Cow::Borrowed(text), Cow::Owned)
}

/// The lines of `text`, each on one of its own below what names them.
fn indented(text: &str) -> String {
    shown(text, hidden_text::reveal)
        .lines()
        .flat_map(|line| ["\n    ", line])
        .collect()
}

/// What a run or its provider said, which can take several lines, with what
/// would hide in it or act on the terminal written out.
fn recorded(text: &str) -> String {
    shown(text, hidden_text::reveal).into_owned()
}

/// How to confirm the folder now at `automation`'s path from here.
fn confirm_folder_hint(automation: &Automation) -> String {
    super::format::hint(&[(
        format!(
            "{} bot edit {} --revision {}",
            super::format::program(),
            automation.id,
            automation.revision
        ),
        format!(
            "confirms the folder now at {}",
            super::format::plain(
                &automation
                    .definition
                    .agent
                    .target
                    .directory
                    .to_string_lossy()
            )
        )
        .as_str(),
    )])
}

/// Which automation answers each live session's prompts.
fn answering_human(status: &cagents::automations::prompts::Status) -> String {
    if status.sessions.is_empty() {
        return "No bot answers permission prompts in a live chat or terminal".into();
    }
    let mut lines = vec!["SESSION\tANSWERED BY\tSTATE".to_owned()];
    lines.extend(status.sessions.iter().map(|coverage| {
        format!(
            "{}\t{}\t{}",
            coverage.session,
            cagents::hidden_text::shown_line(&coverage.name),
            if coverage.on { "on" } else { "off" }
        )
    }));
    lines.join("\n")
}

fn decisions_human(decisions: &[cagents::automations::prompts::Decision]) -> String {
    if decisions.is_empty() {
        return "No decisions yet".into();
    }
    decisions
        .iter()
        .map(|decision| {
            // The session's ID means nothing here if it is on another device.
            let place = decision.device.as_deref().map_or_else(
                || decision.session.to_string(),
                |device| format!("on {}", cagents::hidden_text::shown_line(device)),
            );
            let mut line = format!(
                "{} {} {}: {}",
                place,
                decision.outcome.label(),
                hidden_text::shown_line(decision.asked()),
                hidden_text::shown_line(&decision.reason)
            );
            if let Some(action) = &decision.action {
                line.push_str(&format!(" [{}]", hidden_text::shown_line(action)));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The command that lists a page like the one `request` asks for, with the
/// `--limit` it was given, for a hint to add its cursor to, such as
/// "cagents bot history 0f3c… --limit 50"; and that page's size.
/// Empty for a command that lists nothing.
fn again(request: &Request, limit: Option<usize>, program: &str) -> (String, usize) {
    let (listing, page) = match request {
        Request::List { limit, .. } => ("list".to_owned(), *limit),
        Request::History { id, limit, .. } => (
            id.map_or_else(|| "history".to_owned(), |id| format!("history {id}")),
            *limit,
        ),
        Request::Audit { id, limit, .. } => (format!("audit {id}"), *limit),
        _ => return (String::new(), 0),
    };
    let mut again = format!("{program} bot {listing}");
    if let Some(limit) = limit {
        again.push_str(&format!(" --limit {limit}"));
    }
    (again, page)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// `page`, then how to read the events before it. `again` is the command
/// that listed it, as [`again`] gives it.
fn audit_human(page: &cagents::automations::LifecyclePage, again: &str, now_ms: u64) -> String {
    let mut human = super::format::table(
        ["SEQUENCE", "REVISION", "WHEN", "EVENT", "ACTOR", "STATE"],
        page.events
            .iter()
            .map(|event| {
                [
                    event.sequence.to_string(),
                    event.revision.to_string(),
                    super::format::relative_time(event.occurred_ms, now_ms),
                    event.cause.label().into(),
                    event.actor.label().into(),
                    if event.blocked {
                        "Blocked"
                    } else if event.enabled {
                        "Enabled"
                    } else {
                        "Paused"
                    }
                    .into(),
                ]
            })
            .collect(),
        "No recorded lifecycle events",
    );
    if page.earlier_events_unavailable {
        human.push_str(
            "\nEarlier lifecycle events are unavailable; their actor and cause are unknown.",
        );
    }
    if let Some(next) = page.next {
        human.push('\n');
        human.push_str(&super::format::hint(&[(
            format!("{again} --before {next}"),
            "lists earlier events",
        )]));
    }
    human
}

/// Whether an automation runs, how its newest or active run stands, and when it
/// runs next.
fn status_human(entry: &cagents::automations::Summary, now_ms: u64) -> String {
    let run_state: Option<&str> = match (&entry.waiting, entry.last_state) {
        (Some(why), _) => Some(why.as_str()),
        (None, Some(state)) => Some(state.label()),
        (None, None) if entry.active_firing.is_some() => Some("Running"),
        (None, None) => None,
    };
    let active = entry.waiting.is_some()
        || entry
            .last_state
            .is_some_and(cagents::automations::FiringState::is_active)
        || (entry.last_state.is_none() && entry.active_firing.is_some());

    let mut parts: Vec<String> = Vec::new();
    if let Some(why) = &entry.paused_because {
        parts.push(format!("Paused: {why}"));
        if active && let Some(state) = run_state {
            parts.push(state.to_owned());
        }
    } else if let Some(why) = &entry.blocked {
        parts.push(format!("Blocked: {why}"));
        if active && let Some(state) = run_state {
            parts.push(state.to_owned());
        }
    } else if !entry.enabled {
        parts.push("Paused".into());
        if let Some(state) = run_state {
            parts.push(state.to_owned());
        }
    } else {
        parts.push("Enabled".into());
        if let Some(state) = run_state {
            parts.push(state.to_owned());
        }
        if let Some(next) = &entry.next {
            parts.push(format!(
                "Next: {}",
                super::format::relative_time(next.due_ms, now_ms)
            ));
        }
    }
    cell(&parts.join(" · "))
}

/// `text` as one cell of a table, where a line break is a space and what else
/// would hide in it is written out.
fn cell(text: &str) -> String {
    hidden_text::shown_line(&super::format::plain(text)).into_owned()
}

/// `entries`, then, where they fill the `page` that `again` asked for, how
/// to list those after them.
fn list_human(
    entries: &[cagents::automations::Summary],
    again: &str,
    page: usize,
    now_ms: u64,
) -> String {
    let mut human = super::format::table(
        ["BOT", "NAME", "PROVIDER", "STATUS", "DIRECTORY"],
        entries
            .iter()
            .map(|entry| {
                [
                    entry.id.to_string(),
                    cagents::hidden_text::shown_line(&entry.name).into_owned(),
                    entry.provider.executable().into(),
                    status_human(entry, now_ms),
                    entry.directory.display().to_string(),
                ]
            })
            .collect(),
        "No bots",
    );
    // The daemon says nothing of what follows a page, so a full one may
    // have more after it.
    if let Some(last) = entries.last().filter(|_| entries.len() >= page) {
        human.push('\n');
        human.push_str(&super::format::hint(&[(
            format!("{again} --after {}", last.id),
            "lists those after these",
        )]));
    }
    human
}

/// `history`, then how to read the runs before it. `again` is the command that listed it,
/// as [`again`] gives it.
fn history_human(history: &cagents::automations::HistoryPage, again: &str, now_ms: u64) -> String {
    // Details are what a reader looks for, so none is cut to fit a line.
    let mut human = super::format::table(
        ["FIRING", "BOT", "NAME", "STATE", "CREATED", "DETAIL"],
        history
            .firings
            .iter()
            .map(|run| {
                // The diagnostic says it better than the reason it narrows.
                let mut detail = run
                    .skip
                    .as_ref()
                    .filter(|_| run.skipped_as().is_none())
                    .map_or("", |skip| skip.why().trim_end_matches('.'))
                    .to_owned();
                if let Some(note) = run.note() {
                    if !detail.is_empty() {
                        detail.push_str(": ");
                    }
                    detail.push_str(note);
                }
                if detail.is_empty()
                    && let Some(said) = &run.said
                {
                    detail.push_str(said);
                }
                // One whose subagents are at work says so.
                if run.release_pending && !run.awaits_subagents() {
                    if !detail.is_empty() {
                        detail.push_str("; ");
                    }
                    detail.push_str("its chat is still being released");
                }
                if let Some(skipped) = skipped_occurrences_human(run, now_ms) {
                    if !detail.is_empty() {
                        detail.push_str("; ");
                    }
                    detail.push_str(&skipped);
                }
                [
                    run.id.to_string(),
                    run.automation.to_string(),
                    cagents::hidden_text::shown_line(&run.name).into_owned(),
                    run.state_label().into(),
                    super::format::relative_time(run.created_ms, now_ms),
                    cell(&detail),
                ]
            })
            .collect(),
        "No runs yet",
    );
    if let Some(next) = &history.next {
        human.push('\n');
        human.push_str(&super::format::hint(&[(
            format!(
                "{again} --before-ms {} --before-id {}",
                next.created_ms, next.id
            ),
            "lists earlier runs",
        )]));
    }
    human
}

fn trigger_human(firing: &cagents::automations::Firing, now_ms: u64) -> String {
    use cagents::automations::Trigger;
    match &firing.trigger {
        // A group's skipped summary gives its time range.
        Trigger::Scheduled { .. } if firing.skipped_occurrences.is_some() => "Scheduled".into(),
        Trigger::Scheduled { occurrence } => format!(
            "Scheduled ({})",
            super::format::relative_time(occurrence.due_ms, now_ms)
        ),
        Trigger::Manual { .. } => match firing.trigger_source.as_deref() {
            Some(source) if !source.trim().is_empty() => {
                format!("Triggered ({})", super::format::plain(source))
            }
            _ => "Started by hand".into(),
        },
        Trigger::PermissionPrompts { prompts, .. } => {
            let plural = if *prompts == 1 { "" } else { "s" };
            let place = firing.asked_by().map_or_else(String::new, |device| {
                format!(" on {}", super::format::plain(device))
            });
            format!("{prompts} permission prompt{plural}{place}")
        }
        Trigger::PullRequestMerged {
            repository, number, ..
        } => format!("{}#{number} merged", super::format::plain(repository)),
        Trigger::StewardQueue { work, mode, .. } => {
            format!("{}: {}", mode.label(), super::format::plain(work))
        }
        Trigger::RetiredCandidateSteward { .. } => "Candidate steward".into(),
    }
}

/// Non-zero token usage and cost for a run, if any was recorded.
fn usage_human(usage: &cagents::chat::Usage) -> Option<String> {
    let mut parts = Vec::new();
    if usage.input_tokens > 0 || usage.output_tokens > 0 {
        parts.push(format!(
            "{} in / {} out",
            super::sessions::token_count(usage.input_tokens),
            super::sessions::token_count(usage.output_tokens)
        ));
    } else if usage.context_tokens > 0 {
        parts.push(format!(
            "{} context",
            super::sessions::token_count(usage.context_tokens)
        ));
    }
    if let Some(microusd) = usage.cost_microusd.filter(|&cost| cost > 0) {
        parts.push(cagents::usage::dollars(microusd));
    } else if let Some(estimate) = usage.cost_estimate.filter(|estimate| estimate.microusd > 0) {
        let dollars = cagents::usage::dollars(estimate.microusd);
        let amount = if dollars.starts_with('<') {
            dollars
        } else {
            format!("~{dollars}")
        };
        parts.push(if estimate.partial {
            format!("{amount} (partial estimate)")
        } else {
            format!("{amount} (est.)")
        });
    }
    (!parts.is_empty()).then(|| format!("Usage: {}", parts.join(" · ")))
}

/// One run's outcome, in the order the native run view shows it. A run that
/// failed to start has no result text, and its agent diagnostic usually repeats
/// the firing's; neither may hide the failure or print it twice.
fn detail_human(detail: &cagents::automations::RunDetail, now_ms: u64) -> String {
    use cagents::automations::{FiringState, Trigger};
    let firing = &detail.firing;
    let result = detail.run.as_ref().map(|run| &run.result);
    let name = cagents::hidden_text::shown_line(if !firing.name.is_empty() {
        firing.name.as_str()
    } else {
        detail.definition.name.as_str()
    });
    let header = if name.trim().is_empty() {
        format!("{}\t{}", firing.id, firing.state_label())
    } else {
        format!("{}\t{}\t{name}", firing.id, firing.state_label())
    };
    let mut lines = vec![header];

    let mut started = trigger_human(firing, now_ms);
    if let Some(trigger) = firing.trigger_id
        && !detail.definition.bot.extra_triggers.is_empty()
    {
        started.push_str(&format!(", trigger {trigger}"));
    }
    let mut facts = vec![started];
    if let Some(started) = firing.started_ms {
        facts.push(format!(
            "Started {}",
            super::format::relative_time(started, now_ms)
        ));
        if let Some(finished) = firing.finished_ms {
            // One that was cut off or cancelled is dated by when cagents
            // learned of it, which says nothing of how long it worked.
            facts.push(match firing.state {
                FiringState::Succeeded | FiringState::Failed => format!(
                    "Finished {} · Took {}",
                    super::format::relative_time(finished, now_ms),
                    cagents::automations::took(finished.saturating_sub(started))
                ),
                _ => format!("Ended {}", super::format::relative_time(finished, now_ms)),
            });
        }
    } else if firing.awaits_start() {
        facts.push(if now_ms >= firing.created_ms {
            format!(
                "Waiting {}",
                cagents::automations::took(now_ms - firing.created_ms)
            )
        } else {
            format!(
                "Requested {}",
                super::format::relative_time(firing.created_ms, now_ms)
            )
        });
    } else {
        if !matches!(firing.trigger, Trigger::Scheduled { .. }) {
            facts.push(format!(
                "Requested {}",
                super::format::relative_time(firing.created_ms, now_ms)
            ));
        }
        if firing.state != FiringState::Skipped
            && let Some(finished) = firing.finished_ms
        {
            facts.push(format!(
                "Ended {}",
                super::format::relative_time(finished, now_ms)
            ));
        }
    }
    let target = detail
        .agent
        .as_ref()
        .map_or(&detail.definition.agent.target, |agent| &agent.spec.target);
    if !target.directory.as_os_str().is_empty() {
        facts.push(super::format::plain(&target.directory.to_string_lossy()));
    }
    lines.push(facts.join(" · "));

    if detail.chat_detached && (firing.state.is_active() || firing.release_pending) {
        lines.push("This chat is now managed from its own pane.".into());
    }
    lines.extend(firing.describe_account(ToString::to_string));
    lines.extend(firing.unlisted().map(recorded));
    // Its diagnostic can say better what it was skipped for.
    let skip = firing
        .skip
        .as_ref()
        .filter(|_| firing.skipped_as().is_none());
    lines.extend(skip.map(|skip| skip.why().to_owned()));
    lines.extend(firing.note().map(recorded));
    if firing.release_pending && !firing.awaits_subagents() {
        let cut_off = firing.state == FiringState::Interrupted
            && !detail.chat_detached
            && !firing.trigger.outlives_interruption();
        lines.push(
            if cut_off {
                "The bot is paused because this run was cut off. Check what its chat got done, end that chat, then turn the bot on again."
            } else {
                "Its session hasn't closed yet, and the bot counts it as running until it has. Subagents that are still working keep it open."
            }
            .into(),
        );
    }
    if let Some(result) = result {
        lines.extend(usage_human(&result.usage));
        // Until its subagents are done, its diagnostic says so instead.
        if !result.text.is_empty() && !firing.awaits_subagents() {
            lines.push(recorded(&result.text));
            if result.truncated {
                lines.push("Only the start of this result was kept.".into());
            }
        }
        lines.extend(firing.also_reported(result).map(recorded));
    }
    lines.extend(skipped_occurrences_human(firing, now_ms));

    let program = super::format::program();
    let provider = detail
        .agent
        .as_ref()
        .map_or(detail.definition.agent.provider, |agent| {
            agent.spec.provider
        });
    let readable_chat = provider.conversation_can_be_read()
        && detail
            .agent
            .as_ref()
            .is_none_or(|agent| agent.session.is_some() || agent.console.is_some());
    let mut steps = Vec::new();
    if let Some(agent) = firing.agent {
        match firing.state {
            FiringState::Waiting => {
                steps.push((
                    format!("{program} agent requests {agent}"),
                    "lists what it asks",
                ));
                steps.push((
                    format!("{program} agent status {agent}"),
                    "shows its latest status",
                ));
                if readable_chat {
                    steps.push((format!("{program} transcript {agent}"), "reads its chat"));
                }
            }
            FiringState::Failed | FiringState::Interrupted | FiringState::Cancelled => {
                if readable_chat {
                    steps.push((format!("{program} transcript {agent}"), "reads its chat"));
                }
                steps.push((
                    format!("{program} agent status {agent}"),
                    "shows its latest status",
                ));
            }
            FiringState::Running | FiringState::Accepted => {
                steps.push((
                    format!("{program} agent status {agent}"),
                    "shows its latest status",
                ));
            }
            FiringState::Succeeded
                if result.is_some_and(|result| result.truncated) && readable_chat =>
            {
                steps.push((
                    format!("{program} transcript {agent}"),
                    "reads the full chat",
                ));
            }
            FiringState::Prechecking | FiringState::Succeeded | FiringState::Skipped => {}
        }
    }
    if firing.folder_doubt().is_some() {
        steps.push((
            format!("{program} bot show {}", firing.automation),
            "shows its folder, and the revision that `bot edit` confirms it at",
        ));
    }
    if !steps.is_empty() {
        lines.push(super::format::hint(&steps));
    }
    lines.join("\n")
}

/// A firing returned by `bot run-now`: its state, what holds or stopped
/// it, and how to inspect it when it has ended or waits for input.
fn firing_human(firing: &cagents::automations::Firing, now_ms: u64) -> String {
    use cagents::automations::FiringState;
    let mut lines = vec![format!("{}\t{}", firing.id, firing.state_label())];
    if let Some(source) = &firing.trigger_source {
        lines.push(format!("Trigger: {}", super::format::plain(source)));
    }
    if firing.waits_for().is_some() {
        lines.extend(firing.note().map(recorded));
    } else if !firing.state.is_active() {
        // Its diagnostic can say better what it was skipped for.
        let skip = firing
            .skip
            .as_ref()
            .filter(|_| firing.skipped_as().is_none());
        lines.extend(skip.map(|skip| skip.why().to_owned()));
        lines.extend(firing.note().map(recorded));
    }
    lines.extend(skipped_occurrences_human(firing, now_ms));
    let mut steps = Vec::new();
    if !firing.state.is_active() {
        steps.push((
            format!("{} bot run {}", super::format::program(), firing.id),
            "shows the run",
        ));
        if firing.folder_doubt().is_some() {
            steps.push((
                format!(
                    "{} bot show {}",
                    super::format::program(),
                    firing.automation
                ),
                "shows its folder, and the revision that `bot edit` confirms it at",
            ));
        }
    } else if let (FiringState::Waiting, Some(agent)) = (firing.state, firing.agent) {
        steps.push((
            format!("{} agent requests {agent}", super::format::program()),
            "lists what it asks",
        ));
    }
    if !steps.is_empty() {
        lines.push(super::format::hint(&steps));
    }
    lines.join("\n")
}

fn skipped_occurrences_human(firing: &cagents::automations::Firing, now_ms: u64) -> Option<String> {
    let skipped = firing.skipped_occurrences.as_ref()?;
    let span_ms = skipped
        .last_occurrence_ms
        .saturating_sub(skipped.first_occurrence_ms);
    let span = if span_ms % 60_000 == 0 {
        format!("{} min", span_ms / 60_000)
    } else if span_ms % 1_000 == 0 {
        format!("{} min {} sec", span_ms / 60_000, span_ms / 1_000 % 60)
    } else {
        format!(
            "{} min {}.{:03} sec",
            span_ms / 60_000,
            span_ms / 1_000 % 60,
            span_ms % 1_000,
        )
    };
    Some(format!(
        "{} skipped {} (first {}; last {}; span {span})",
        skipped.count,
        if skipped.count == 1 {
            "occurrence"
        } else {
            "occurrences"
        },
        super::format::relative_time(skipped.first_occurrence_ms, now_ms),
        super::format::relative_time(skipped.last_occurrence_ms, now_ms),
    ))
}

fn poll_proposal(
    deadline: Instant,
    request: impl FnOnce(Instant) -> Result<Response, ControlError>,
) -> Result<Option<Response>, AppError> {
    let io_deadline = Instant::now() + io_timeout();
    match request(deadline.min(io_deadline)) {
        Ok(reply) => Ok(Some(reply)),
        // The socket timeout can fire just before the monotonic deadline.
        Err(error)
            if is_timeout_error(&error)
                && (deadline <= io_deadline || Instant::now() >= deadline) =>
        {
            Ok(None)
        }
        Err(error) => Err(protocol_error(error)),
    }
}

fn proposal_outcome(state: &cagents::automations::ProposalState) -> WaitOutcome {
    match state {
        cagents::automations::ProposalState::Pending => WaitOutcome::TimedOut,
        cagents::automations::ProposalState::Declined => WaitOutcome::Failed,
        cagents::automations::ProposalState::Approved { .. } => WaitOutcome::Succeeded,
    }
}

fn firing_outcome(state: cagents::automations::FiringState) -> Option<WaitOutcome> {
    use cagents::automations::FiringState;
    match state {
        FiringState::Failed | FiringState::Interrupted | FiringState::Cancelled => {
            Some(WaitOutcome::Failed)
        }
        FiringState::Prechecking
        | FiringState::Accepted
        | FiringState::Running
        | FiringState::Waiting
        | FiringState::Succeeded
        | FiringState::Skipped => None,
    }
}

/// What `command` asks of the daemon, with `bot` to look up each bot it names.
fn request(
    command: AutomationCommand,
    bot: &mut impl FnMut(BotRef) -> Result<Uuid, AppError>,
) -> Result<(&'static str, Request), AppError> {
    Ok(match command {
        AutomationCommand::Propose {
            request_id,
            definition,
            ..
        } => (
            "automation.propose",
            Request::Propose {
                request: request_id.unwrap_or_else(Uuid::new_v4),
                definition: read_new_definition(&definition)?,
            },
        ),
        AutomationCommand::Proposal { id, .. } => ("automation.proposal", Request::Proposal { id }),
        AutomationCommand::Trigger { .. } => {
            unreachable!("trigger is handled before request()")
        }
        AutomationCommand::Triggers { .. }
        | AutomationCommand::AddTrigger { .. }
        | AutomationCommand::EditTrigger { .. }
        | AutomationCommand::RemoveTrigger { .. } => {
            unreachable!("a bot's triggers are read before one is changed")
        }
        AutomationCommand::Duplicate { .. }
        | AutomationCommand::Export { .. }
        | AutomationCommand::Import { .. } => {
            unreachable!("copying automations takes several requests")
        }
        AutomationCommand::Devices { .. }
        | AutomationCommand::Proposals { .. }
        | AutomationCommand::Approve { .. }
        | AutomationCommand::Decline { .. } => {
            unreachable!("answering requests to schedule work has its own path")
        }
        AutomationCommand::Create { definition, .. } => (
            "automation.create",
            Request::Create {
                id: None,
                definition: read_new_definition(&definition)?,
            },
        ),
        AutomationCommand::List { after, limit } => (
            "automation.list",
            Request::List {
                after,
                limit: super::budget::page_size(limit),
            },
        ),
        AutomationCommand::Show { id } => ("automation.show", Request::Show { id: bot(id)? }),
        AutomationCommand::Edit {
            id,
            revision,
            definition,
            ..
        } => (
            "automation.edit",
            match definition {
                Some(definition) => Request::Edit {
                    id: bot(id)?,
                    revision,
                    // Filled in, a field left out would change what is saved.
                    definition: read_definition(&definition, |_| {})?,
                },
                // The definition to save again; see `execute_with_context`.
                None => Request::Show { id: bot(id)? },
            },
        ),
        AutomationCommand::Enable {
            id,
            revision,
            confirm,
            command_revision,
        } => (
            "automation.enable",
            Request::SetEnabled {
                id: bot(id)?,
                revision,
                enabled: true,
                confirmed: confirm,
                shown_command: command_revision,
            },
        ),
        AutomationCommand::Disable { id, revision } => (
            "automation.disable",
            Request::SetEnabled {
                id: bot(id)?,
                revision,
                enabled: false,
                confirmed: false,
                shown_command: None,
            },
        ),
        AutomationCommand::Remove { id, revision } => (
            "automation.remove",
            Request::Remove {
                id: bot(id)?,
                revision,
            },
        ),
        AutomationCommand::RunNow {
            id,
            execution_revision,
            request_id,
            confirm,
            command_revision,
        } => (
            "automation.run_now",
            Request::RunNow {
                id: bot(id)?,
                execution_revision,
                request: request_id,
                confirmed: confirm,
                shown_command: command_revision,
                external: None,
            },
        ),
        AutomationCommand::Cancel { id, firing } => (
            "automation.cancel",
            Request::Cancel {
                id: bot(id)?,
                firing,
            },
        ),
        AutomationCommand::Audit { id, before, limit } => (
            "automation.audit",
            Request::Audit {
                id: bot(id)?,
                before,
                limit: super::budget::page_size(limit),
            },
        ),
        AutomationCommand::History {
            id,
            before_ms,
            before_id,
            limit,
        } => (
            "automation.history",
            Request::History {
                id: id.map(&mut *bot).transpose()?,
                before: before_ms
                    .zip(before_id)
                    .map(|(created_ms, id)| HistoryCursor { created_ms, id }),
                limit: super::budget::page_size(limit),
            },
        ),
        AutomationCommand::Run { firing } => ("automation.run", Request::ShowFiring { id: firing }),
        AutomationCommand::Session { session, state } => (
            "automation.session",
            Request::SetSessionPrompts {
                session,
                answered: state == "on",
            },
        ),
        AutomationCommand::Decisions {
            bot: only,
            session,
            limit,
        } => (
            "automation.decisions",
            Request::PromptDecisions {
                automation: only.map(&mut *bot).transpose()?,
                session,
                limit: limit as usize,
            },
        ),
    })
}

/// The definition of an automation to add, which may leave out where and how
/// its agent works.
fn read_new_definition(path: &Path) -> Result<Definition, AppError> {
    // Another device has no such folder.
    let here = if cagents::device::is_remote() {
        None
    } else {
        std::env::current_dir().ok()
    };
    read_definition(path, |definition| {
        fill_in(definition, here.as_deref().and_then(Path::to_str));
    })
}

/// Has the agent of a new `definition` work in `here`, in a chat, and each run
/// in a new one, as far as it says nothing else.
fn fill_in(definition: &mut Value, here: Option<&str>) {
    let Some(fields) = definition.as_object_mut() else {
        return;
    };
    fields
        .entry("session_mode")
        .or_insert_with(|| json!(SessionMode::Fresh));
    let project_agnostic = fields
        .get("project_agnostic")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(agent) = fields.get_mut("agent").and_then(Value::as_object_mut) else {
        return;
    };
    agent
        .entry("surface")
        .or_insert_with(|| json!(Surface::Chat));
    let Some(target) = agent
        .entry("target")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return;
    };
    // Naming one of the two names the other; project-agnostic bots without an
    // explicit folder let the daemon assign their bot workspace directory.
    let folder = target
        .get("directory")
        .or_else(|| target.get("repository"))
        .cloned()
        .or_else(|| {
            if project_agnostic {
                Some(Value::from(""))
            } else {
                here.map(Value::from)
            }
        });
    if let Some(folder) = folder {
        for field in ["repository", "directory"] {
            target.entry(field).or_insert_with(|| folder.clone());
        }
    }
}

/// The automation definition in the file at `path`, with what `complete` fills
/// in, refusing a field automations don't have: a misspelled `precheck` would
/// otherwise be dropped and every occurrence would run without one.
fn read_definition(path: &Path, complete: impl FnOnce(&mut Value)) -> Result<Definition, AppError> {
    #[derive(serde::Deserialize)]
    struct DefinitionInput {
        visibility: Option<Visibility>,
        #[serde(flatten)]
        definition: Definition,
    }
    let invalid =
        |error: serde_json::Error| invalid_definition("automation_definition", "bot", error);
    let read = || -> Result<Definition, AppError> {
        let bytes = definition_bytes(path, "automation_definition", "bot")?;
        let DefinitionInput {
            visibility,
            mut definition,
        } = parse_definition(&bytes, complete).map_err(invalid)?;
        definition.visibility = visibility;
        let mut known = serde_json::to_value(&definition).map_err(invalid)?;
        // Left out where they say nothing, and `channel` is `placement` by its
        // earlier name.
        for field in [
            "reuse_minutes",
            "account_chosen",
            "visibility",
            "builtin",
            "command",
            "pinned",
            "project_agnostic",
            "images",
            "extra_triggers",
            "trigger_ids",
            "last_trigger_id",
        ] {
            if known.get(field).is_none() {
                known[field] = Value::Null;
            }
        }
        if let Some(command) = known.get_mut("command").and_then(Value::as_object_mut) {
            for field in ["revision", "input", "question"] {
                command.entry(field).or_insert(Value::Null);
            }
        }
        if let Some(external) = known.get_mut("external").and_then(Value::as_object_mut) {
            external.entry("label").or_insert(Value::Null);
        }
        if let Some(extras) = known
            .get_mut("extra_triggers")
            .and_then(Value::as_array_mut)
        {
            for trigger in extras {
                if let Some(external) = trigger.get_mut("external").and_then(Value::as_object_mut) {
                    external.entry("label").or_insert(Value::Null);
                }
            }
        }
        known["agent"]["target"]["channel"] = Value::Null;
        refuse_unknown_fields(&bytes, &known, "automation_definition")?;
        definition
            .validate()
            .map_err(|e| AppError::new("automation_definition", e))?;
        Ok(definition)
    };
    read().map_err(|error| in_definition(path, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::definition_in_help;
    use cagents::automations::When;

    #[test]
    fn a_decision_takes_one_line_whatever_was_recorded() {
        use cagents::automations::prompts::{Decision, Outcome};
        let decision = Decision {
            id: Uuid::from_u128(1),
            device: None,
            session: cagents::model::TerminalId::new(),
            request_id: "r1".into(),
            prompt: "Run\nthis".into(),
            outcome: Outcome::Failed,
            action: Some("Allow\u{1b}[2K".into()),
            reason: "No\nforged Approved: all of it\u{202e}".into(),
            at_ms: 1,
            reviewer: None,
            summary: String::new(),
            automation: None,
            firing: None,
        };
        let human = decisions_human(&[decision]);
        assert_eq!(human.lines().count(), 1, "{human}");
        assert!(!human.chars().any(hidden_text::is_hidden), "{human}");
        assert_eq!(cell("two\nlines\u{202e}"), "two lines\\u{202e}");
        assert_eq!(recorded("two\nlines\u{1b}[2K"), "two\nlines\\u{1b}[2K");
    }

    pub(super) fn summary() -> cagents::automations::Summary {
        cagents::automations::Summary {
            id: Uuid::from_u128(1),
            revision: 2,
            name: "Morning check".into(),
            provider: cagents::agent::Provider::Claude,
            directory: "/repo".into(),
            enabled: true,
            next: None,
            active_firing: None,
            last_state: None,
            waiting: None,
            blocked: Some("Missing account\nrepair required".into()),
            paused_because: None,
            failed_because: None,
            trigger_notes: Vec::new(),
            visibility: Visibility::Headless,
            event: None,
            command: None,
            builtin: None,
            pinned: false,
            project_agnostic: false,
            repository: None,
            trigger_label: None,
            trigger_count: 0,
            other_triggers: Vec::new(),
            own_channel: false,
            runs_by_hand: None,
            channel: None,
            reuse_agent: None,
        }
    }

    #[test]
    fn readable_automation_lists_have_headers_empty_states_and_plain_values() {
        assert_eq!(list_human(&[], "cagents bot list", 20, 120_000), "No bots");
        let entry = summary();
        let human = list_human(
            std::slice::from_ref(&entry),
            "cagents bot list",
            20,
            120_000,
        );
        assert_eq!(human.lines().count(), 2);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["BOT", "NAME", "PROVIDER", "STATUS", "DIRECTORY"]
        );
        assert!(human.contains("Morning check"));
        assert!(human.contains("Blocked: Missing account repair required"));
        assert!(human.ends_with("/repo"));
        let hiding = cagents::automations::Summary {
            name: "Morning\u{200b} check".into(),
            ..entry.clone()
        };
        let human = list_human(&[hiding], "cagents bot list", 20, 120_000);
        assert!(human.contains(r"Morning\u{200b} check"), "{human}");
        let status = |change: fn(&mut cagents::automations::Summary)| {
            let mut entry = entry.clone();
            entry.blocked = None;
            change(&mut entry);
            status_human(&entry, 120_000)
        };
        assert_eq!(status(|_| ()), "Enabled");
        assert_eq!(status(|entry| entry.enabled = false), "Paused");
        assert_eq!(
            status(|entry| {
                entry.enabled = false;
                entry.paused_because = Some("Its folder is gone.".into());
            }),
            "Paused: Its folder is gone."
        );
        assert_eq!(
            status(|entry| {
                entry.last_state = Some(cagents::automations::FiringState::Waiting);
            }),
            "Enabled · Waiting for input"
        );
        assert_eq!(
            status(|entry| entry.waiting = Some("Waiting for a sign-in".into())),
            "Enabled · Waiting for a sign-in"
        );
        // A full page may have more after it, and says how to list them.
        let full = list_human(
            std::slice::from_ref(&entry),
            "cagents bot list --limit 1",
            1,
            120_000,
        );
        assert!(
            full.ends_with(&format!(
                "\nhint: `cagents bot list --limit 1 --after {}` lists those after these",
                entry.id
            )),
            "{full}"
        );
    }

    pub(super) fn test_definition() -> Definition {
        Definition {
            name: "Nightly review".into(),
            prompt: "Review changes.".into(),
            agent: cagents::agent_execution::Spec {
                provider: cagents::agent::Provider::Claude,
                account: None,
                target: cagents::agent_execution::Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: cagents::automations::When::Schedule(cagents::automations::Schedule {
                pattern: cagents::automations::SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "UTC".into(),
            }),
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            precheck: None,
            visibility: Some(Visibility::Headless),
            builtin: None,
            bot: Default::default(),
            command: None,
        }
    }

    fn test_detail(
        firing: cagents::automations::Firing,
        result: Option<cagents::agent_execution::ResultSummary>,
    ) -> cagents::automations::RunDetail {
        use cagents::agent_execution::{Run, State};
        use cagents::automations::FiringState;
        let run = result.map(|result| Run {
            id: firing.run.unwrap_or_default(),
            agent: firing.agent.unwrap_or_default(),
            state: match firing.state {
                FiringState::Running => State::Running,
                FiringState::Waiting => State::Waiting,
                FiringState::Succeeded => State::Succeeded,
                FiringState::Cancelled => State::Cancelled,
                FiringState::Interrupted => State::Interrupted,
                FiringState::Prechecking | FiringState::Accepted => State::Accepted,
                FiringState::Failed | FiringState::Skipped => State::Failed,
            },
            revision: 1,
            accepted_ms: firing.created_ms,
            started_ms: firing.started_ms,
            finished_ms: firing.finished_ms,
            provider_key: None,
            result,
        });
        cagents::automations::RunDetail {
            definition: test_definition(),
            firing,
            agent: None,
            run,
            chat_detached: false,
            prompt: None,
        }
    }

    /// `cagents bot run` at the agent limit says the run waits for a
    /// slot and what holds it, rather than only "Queued".
    #[test]
    fn a_run_waiting_for_an_agent_slot_says_so_and_what_holds_it() {
        use cagents::automations::{Firing, FiringState, Trigger};
        let diagnostic = "Waiting for an agent slot: 1 of the 1 agent runs allowed at once are active or unconfirmed.";
        let mut firing = Firing {
            id: Uuid::from_u128(1),
            automation: Uuid::from_u128(2),
            name: "Nightly review".into(),
            revision: 1,
            trigger: Trigger::Manual {
                request: Uuid::from_u128(3),
            },
            state: FiringState::Accepted,
            release_pending: false,
            cancel_requested: false,
            created_ms: 60_000,
            started_ms: None,
            finished_ms: None,
            agent: None,
            run: None,
            skip: None,
            diagnostic: Some(diagnostic.into()),
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let id = "00000000-0000-0000-0000-000000000001";
        assert_eq!(
            firing_human(&firing, 120_000),
            format!("{id}\tWaiting for an agent slot\n{diagnostic}")
        );
        // Once it has a run, it is queued to start, and the note that it
        // waited is the run's detail, not news.
        firing.run = Some(cagents::model::RunId::new());
        firing.diagnostic = Some("Waited for an agent slot before starting.".into());
        assert_eq!(firing_human(&firing, 120_000), format!("{id}\tQueued"));
    }

    #[test]
    fn run_detail_keeps_a_failed_start_diagnostic_once_and_the_result_text() {
        use cagents::agent_execution::ResultSummary;
        use cagents::automations::{Firing, FiringState, Trigger};
        let diagnostic = "Cannot start claude: No such file or directory (os error 2)";
        let firing = Firing {
            id: Uuid::from_u128(1),
            automation: Uuid::from_u128(2),
            name: "Nightly review".into(),
            revision: 1,
            trigger: Trigger::Manual {
                request: Uuid::from_u128(3),
            },
            state: FiringState::Failed,
            release_pending: false,
            cancel_requested: false,
            created_ms: 60_000,
            started_ms: None,
            finished_ms: Some(61_000),
            agent: None,
            run: None,
            skip: None,
            diagnostic: Some(diagnostic.into()),
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let id = "00000000-0000-0000-0000-000000000001\tFailed\tNightly review";
        let facts = "Started by hand · Requested 1 min ago · Ended 59 sec ago · /repo";
        let failed = ResultSummary {
            diagnostic: Some(diagnostic.into()),
            ..Default::default()
        };
        assert_eq!(
            detail_human(&test_detail(firing.clone(), Some(failed)), 120_000),
            format!("{id}\n{facts}\n{diagnostic}")
        );
        assert_eq!(
            detail_human(&test_detail(firing.clone(), None), 120_000),
            format!("{id}\n{facts}\n{diagnostic}")
        );
        // Skipped for a run that asked something, it gives only that reason.
        let waited = Firing {
            state: FiringState::Skipped,
            skip: Some(cagents::automations::SkipReason::Overlap),
            diagnostic: Some(cagents::automations::WAITED_FOR_ANSWER.into()),
            ..firing.clone()
        };
        assert_eq!(
            detail_human(&test_detail(waited, None), 120_000)
                .lines()
                .skip(2)
                .collect::<Vec<_>>(),
            [cagents::automations::WAITED_FOR_ANSWER]
        );
        let distinct = ResultSummary {
            text: "Partial result".into(),
            diagnostic: Some("Provider exited with status 1".into()),
            ..Default::default()
        };
        assert_eq!(
            detail_human(&test_detail(firing.clone(), Some(distinct)), 120_000),
            format!("{id}\n{facts}\n{diagnostic}\nPartial result\nProvider exited with status 1")
        );
        let succeeded = Firing {
            state: FiringState::Succeeded,
            diagnostic: None,
            ..firing
        };
        let result = ResultSummary {
            text: "All checks passed".into(),
            ..Default::default()
        };
        assert_eq!(
            detail_human(
                &test_detail(succeeded.clone(), Some(result.clone())),
                120_000
            ),
            format!(
                "00000000-0000-0000-0000-000000000001\tFinished\tNightly review\n{facts}\nAll checks passed"
            )
        );
        let went_on = "It was cut off, and cagents had it go on by itself.";
        let at_work = cagents::automations::SUBAGENTS_AT_WORK;
        let awaiting = Firing {
            release_pending: true,
            diagnostic: Some(format!("{at_work} {went_on}")),
            ..succeeded.clone()
        };
        let resumed = ResultSummary {
            diagnostic: Some(went_on.into()),
            ..result.clone()
        };
        assert_eq!(
            detail_human(&test_detail(awaiting, Some(resumed)), 120_000)
                .lines()
                .skip(2)
                .collect::<Vec<_>>(),
            [format!("{at_work} {went_on}")]
        );
        let routed = Firing {
            account: Some(cagents::automations::RunAccount {
                account: "claude/system".parse().unwrap(),
                reason: cagents::automations::AccountReason::Default,
                instead_of: None,
                billed: None,
                unlisted: Some("Codex doesn't list high effort.".into()),
            }),
            ..succeeded
        };
        assert_eq!(
            detail_human(&test_detail(routed.clone(), Some(result)), 120_000),
            format!(
                "00000000-0000-0000-0000-000000000001\tFinished\tNightly review\n{facts}\nRan on claude/system, the account new chats in its project use.\nCodex doesn't list high effort.\nAll checks passed"
            )
        );
        let asking = Uuid::from_u128(4);
        let waiting = Firing {
            state: FiringState::Waiting,
            agent: Some(asking.into()),
            account: None,
            ..routed
        };
        let shown = detail_human(&test_detail(waiting, None), 120_000);
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents agent requests {asking}` lists what it asks; `cagents agent status {asking}` shows its latest status; `cagents transcript {asking}` reads its chat"
            )),
            "{shown}"
        );
    }

    #[test]
    fn readable_automation_history_retains_name_skip_reason_and_uncertain_ownership() {
        use cagents::automations::{Firing, FiringState, HistoryPage, SkipReason, Trigger};
        assert_eq!(
            history_human(
                &HistoryPage {
                    firings: vec![],
                    next: None
                },
                "cagents bot history",
                120_000
            ),
            "No runs yet"
        );
        let firing = Firing {
            id: Uuid::from_u128(1),
            automation: Uuid::from_u128(2),
            name: "Morning check".into(),
            revision: 1,
            trigger: Trigger::Manual {
                request: Uuid::from_u128(3),
            },
            state: FiringState::Skipped,
            release_pending: true,
            cancel_requested: false,
            created_ms: 60_000,
            started_ms: None,
            finished_ms: Some(61_000),
            agent: None,
            run: None,
            skip: Some(SkipReason::Capacity),
            diagnostic: Some("Try later".into()),
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let page = HistoryPage {
            firings: vec![firing],
            next: Some(HistoryCursor {
                created_ms: 60_000,
                id: Uuid::from_u128(1),
            }),
        };
        let human = history_human(&page, "cagents bot history", 120_000);
        assert!(human.starts_with("FIRING"));
        assert!(human.contains("Morning check"));
        assert!(human.contains("Skipped"));
        assert!(human.contains("1 min ago"));
        assert!(
            human.contains("first command at once: Try later; its chat is still being released")
        );
        assert!(
            human.ends_with(
                "\nhint: `cagents bot history --before-ms 60000 \
                 --before-id 00000000-0000-0000-0000-000000000001` lists earlier runs"
            ),
            "{human}"
        );
        // The table reads as text; only the hint's cursor is a raw value.
        let (table, _) = human.rsplit_once("\nhint: ").unwrap();
        for raw in ["Some(", "None", "created_ms", "60000", "SkipReason", "{ "] {
            assert!(!table.contains(raw), "raw value {raw}: {human}");
        }
        assert_eq!(
            serde_json::to_value(&page).unwrap()["firings"][0]["created_ms"],
            60_000
        );
        assert_eq!(FiringState::Interrupted.label(), "Outcome unknown");
        assert_eq!(FiringState::Waiting.label(), "Waiting for input");

        // Old stored JSON has no aggregation field and keeps the old output.
        let mut old_record = serde_json::to_value(&page.firings[0]).unwrap();
        old_record
            .as_object_mut()
            .unwrap()
            .remove("skipped_occurrences");
        let old: Firing = serde_json::from_value(old_record).unwrap();
        assert!(old.skipped_occurrences.is_none());
        assert_eq!(
            history_human(
                &HistoryPage {
                    firings: vec![old],
                    next: page.next.clone(),
                },
                "cagents bot history",
                120_000,
            ),
            human,
        );
        let mut at_work = page.firings[0].clone();
        at_work.state = FiringState::Succeeded;
        at_work.skip = None;
        at_work.said = Some("Started two agents.".into());
        at_work.diagnostic = Some(cagents::automations::SUBAGENTS_AT_WORK.into());
        let history = |firing: &Firing| {
            let firings = vec![firing.clone()];
            let page = HistoryPage {
                firings,
                next: None,
            };
            history_human(&page, "cagents bot history", 120_000)
        };
        let human = history(&at_work);
        assert!(
            human.trim_end().ends_with("may have more to say."),
            "{human}"
        );
        // Let go of by a release that doesn't know the sentence.
        at_work.release_pending = false;
        let human = history(&at_work);
        assert!(human.trim_end().ends_with("Started two agents."), "{human}");
        for (count, last, now, expected) in [
            (
                1,
                60_000,
                240_000,
                "1 skipped occurrence (first 3 min ago; last 3 min ago; span 0 min)",
            ),
            (
                3,
                180_000,
                240_000,
                "3 skipped occurrences (first 3 min ago; last 1 min ago; span 2 min)",
            ),
            (
                100,
                6_000_000,
                178_800_000,
                "100 skipped occurrences (first 2 days ago; last 2 days ago; span 99 min)",
            ),
        ] {
            let mut grouped = page.firings[0].clone();
            grouped.trigger = Trigger::Scheduled {
                occurrence: cagents::automations::Occurrence {
                    due_ms: 60_000,
                    local: "fixture-first".into(),
                },
            };
            grouped.skipped_occurrences = Some(cagents::automations::SkippedOccurrences {
                count,
                first_occurrence_ms: 60_000,
                last_occurrence_ms: last,
            });
            let grouped_page = HistoryPage {
                firings: vec![grouped],
                next: page.next.clone(),
            };
            let grouped_human = history_human(&grouped_page, "cagents bot history", now);
            assert!(grouped_human.contains(expected), "{grouped_human}");
            assert!(
                grouped_human
                    .contains("first command at once: Try later; its chat is still being released")
            );
            assert!(grouped_human.contains(&page.firings[0].id.to_string()));
            assert!(grouped_human.contains("Morning check"));
            assert!(grouped_human.ends_with("lists earlier runs"));
            assert_eq!(
                grouped_page.firings.len(),
                1,
                "occurrences are not extra history rows"
            );
            let (table, _) = grouped_human.rsplit_once("\nhint: ").unwrap();
            for raw in ["Some(", "first_occurrence_ms", "60000", "SkipReason", "{ "] {
                assert!(!table.contains(raw), "raw value {raw}: {grouped_human}");
            }
            assert_eq!(
                skipped_occurrences_human(&grouped_page.firings[0], now).as_deref(),
                Some(expected),
                "the same readable summary is used by direct firing and detail inspection",
            );
        }
    }

    #[test]
    fn stalled_pending_proposal_poll_preserves_pending_timeout_outcome() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let proof = HostSessionProof {
            host_session_id: cagents::model::HostSessionId::new("proposal-wait"),
            boot_id: cagents::model::BootId::new("boot"),
            host_incarnation: cagents::model::HostIncarnation::new("incarnation"),
        };
        let id = Uuid::new_v4();
        let server = thread::spawn(move || {
            let connected: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connected.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            // Leave the connection open without replying until the client is done.
            io::copy(&mut server_stream, &mut io::sink()).unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = poll_proposal(Instant::now() + Duration::from_millis(25), |deadline| {
            client.automation_until(Authority::default(), Request::Proposal { id }, deadline)
        });
        drop(client);
        server.join().unwrap();
        assert!(result.unwrap().is_none());
        let outcome = proposal_outcome(&cagents::automations::ProposalState::Pending);
        assert_eq!(outcome.exit_code(), 3);
    }

    #[test]
    fn proposal_poll_distinguishes_wait_deadline_from_daemon_io_timeout() {
        let _budget = ordinary_budget::quick();
        let timeout = || ControlError::ReplyTimeout {
            timeout: Duration::from_millis(25),
            error: cagents::terminal::ipc::FrameError::Io(io::ErrorKind::WouldBlock.into()),
        };
        let wait_deadline = Instant::now() + io_timeout();
        let final_poll = poll_proposal(wait_deadline, |request_deadline| {
            assert_eq!(request_deadline, wait_deadline);
            Err(timeout())
        });
        assert!(final_poll.unwrap().is_none());

        let wait_deadline = Instant::now() + Duration::from_secs(60);
        let earlier_poll = poll_proposal(wait_deadline, |request_deadline| {
            assert!(request_deadline < wait_deadline);
            Err(timeout())
        });
        assert_eq!(earlier_poll.unwrap_err().kind, "timeout");
    }

    #[test]
    fn proposal_wait_uses_the_shared_exit_contract() {
        use cagents::automations::ProposalState;
        for (state, code) in [
            (ProposalState::Pending, 3),
            (ProposalState::Declined, 4),
            (
                ProposalState::Approved {
                    target: Uuid::new_v4(),
                    revision: 1,
                },
                0,
            ),
        ] {
            assert_eq!(
                CommandOutput {
                    command: "automation.propose",
                    data: json!({"outcome": proposal_outcome(&state)}),
                    human: String::new(),
                }
                .exit_code(),
                ExitCode::from(code)
            );
        }
    }

    /// The request of a command that names any bot by its whole ID.
    fn request(command: AutomationCommand) -> Result<(&'static str, Request), AppError> {
        super::request(command, &mut |bot| match bot {
            BotRef::Id(id) => Ok(id),
            BotRef::Named(name) => panic!("{name} needs a lookup"),
        })
    }

    fn parse(arguments: &[&str]) -> Result<AutomationCommand, clap::Error> {
        match Cli::try_parse_from(arguments)?.command {
            TopCommand::Automation { command } => Ok(command),
            _ => panic!("expected automation command"),
        }
    }

    #[test]
    fn manual_automation_run_requires_retry_identity_and_preserves_consent_revision() {
        let id = Uuid::new_v4().to_string();
        let retry = Uuid::new_v4().to_string();
        let base = [
            "cagents",
            "automation",
            "run-now",
            &id,
            "--execution-revision",
            "7",
        ];
        assert!(
            parse(&base).is_err(),
            "a retry key cannot be silently regenerated"
        );
        let mut arguments = base.to_vec();
        arguments.extend(["--request-id", &retry]);
        let (_, unconfirmed) = request(parse(&arguments).unwrap()).unwrap();
        assert!(matches!(
            unconfirmed,
            Request::RunNow {
                confirmed: false,
                ..
            }
        ));
        arguments.push("--confirm");
        let (_, confirmed) = request(parse(&arguments).unwrap()).unwrap();
        assert_eq!(
            confirmed,
            Request::RunNow {
                id: id.parse().unwrap(),
                execution_revision: 7,
                request: retry.parse().unwrap(),
                confirmed: true,
                shown_command: None,
                external: None,
            }
        );
        arguments.extend(["--command-revision", "4"]);
        let (_, shown) = request(parse(&arguments).unwrap()).unwrap();
        assert_eq!(shown.shown_command(), Some(4));
    }

    #[test]
    fn automation_lifecycle_human_view_labels_actor_state_and_missing_history() {
        use cagents::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
        let page = LifecyclePage {
            events: vec![LifecycleEvent {
                sequence: 42,
                automation: Uuid::new_v4(),
                revision: 7,
                occurred_ms: 100,
                cause: LifecycleCause::ReleaseBlocked,
                actor: LifecycleActor::System,
                enabled: false,
                blocked: true,
                firing: Some(Uuid::new_v4()),
            }],
            next: Some(42),
            earlier_events_unavailable: true,
        };
        let human = audit_human(&page, "cagents bot audit ID", 100);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["SEQUENCE", "REVISION", "WHEN", "EVENT", "ACTOR", "STATE"]
        );
        assert!(
            human.contains("Session cleanup blocked")
                && human.contains("System")
                && human.contains("Blocked")
        );
        assert!(
            human.contains("actor and cause are unknown")
                && human.contains("`cagents bot audit ID --before 42` lists earlier events")
        );
        assert_eq!(
            audit_human(
                &LifecyclePage {
                    events: vec![],
                    next: None,
                    earlier_events_unavailable: false
                },
                "cagents bot audit ID",
                100
            ),
            "No recorded lifecycle events"
        );
    }

    #[test]
    fn automation_lifecycle_audit_is_read_only_scoped_and_has_a_bounded_cursor() {
        let id = Uuid::new_v4().to_string();
        assert!(parse(&["cagents", "automation", "audit"]).is_err());
        assert!(parse(&["cagents", "automation", "audit", &id, "--limit", "101"]).is_err());
        let (_, request) = request(
            parse(&[
                "cagents",
                "automation",
                "audit",
                &id,
                "--before",
                "42",
                "--limit",
                "1",
            ])
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            request,
            Request::Audit {
                id: id.parse().unwrap(),
                before: Some(42),
                limit: 1
            }
        );
        assert!(request.allowed_from_hosted_conversation());
    }

    #[test]
    fn automation_history_requires_the_complete_stable_cursor() {
        let (_, all) = request(parse(&["cagents", "automation", "history"]).unwrap()).unwrap();
        assert!(matches!(
            all,
            Request::History {
                id: None,
                before: None,
                ..
            }
        ));
        let id = Uuid::new_v4().to_string();
        let entry = Uuid::new_v4().to_string();
        assert!(
            parse(&[
                "cagents",
                "automation",
                "history",
                &id,
                "--before-ms",
                "100"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "cagents",
                "automation",
                "history",
                &id,
                "--before-id",
                &entry
            ])
            .is_err()
        );
        let (_, request) = request(
            parse(&[
                "cagents",
                "automation",
                "history",
                &id,
                "--before-ms",
                "100",
                "--before-id",
                &entry,
            ])
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(request, Request::History {
            before: Some(HistoryCursor { created_ms: 100, id: cursor }), ..
        } if cursor.to_string() == entry));
    }

    #[test]
    fn automation_definition_input_is_bounded_before_deserialization() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("definition.json");
        std::fs::write(&path, vec![b' '; MAX_DEFINITION_BYTES as usize + 1]).unwrap();
        assert!(
            read_new_definition(&path)
                .unwrap_err()
                .message
                .contains("exceeds 2 MiB")
        );
    }

    /// Read without a word, `pre_check` left every run without its check.
    #[test]
    fn a_misspelled_automation_field_is_refused_where_it_was_written() {
        let read = |definition: &Value| {
            let file = tempfile::NamedTempFile::new().unwrap();
            serde_json::to_writer(&file, definition).unwrap();
            read_definition(file.path(), |_| {})
        };
        // The user guide's.
        let guide = json!({
            "name": "Daily review",
            "prompt": "Review the changes and summarize risks.",
            "agent": {
                "provider": "Claude",
                "account": null,
                "target": {
                    "repository": "/absolute/project",
                    "directory": "/absolute/project",
                    "channel": null
                },
                "surface": "Chat",
                "model": null,
                "permission_mode": null,
                "reasoning_effort": null
            },
            "schedule": {
                "pattern": { "daily": { "hour": 9, "minute": 0 } },
                "timezone": "America/Vancouver"
            },
            "session_mode": "fresh",
            "precheck": null
        });
        let accepted = read(&guide).unwrap();
        // As `automation show` prints it, and with what it leaves out.
        let shown = serde_json::to_value(&accepted).unwrap();
        assert!(read(&shown).is_ok());
        let mut full = guide.clone();
        full["agent"]["target"]["channel"] = json!(Uuid::from_u128(7));
        full["precheck"] = json!({"command": "true", "timeout_seconds": 5});
        full["session_mode"] = json!("reuse");
        full["reuse_minutes"] = json!(30);
        full["account_chosen"] = json!(false);
        full["visibility"] = json!("headless");
        full["builtin"] = Value::Null;
        assert!(read(&full).is_ok());

        let refusal = |definition: &Value| read(definition).err().map(|error| error.message);
        let mut misspelled = guide.clone();
        misspelled["pre_check"] = json!({"command": "true", "timeout_seconds": 5});
        assert!(
            refusal(&misspelled)
                .unwrap()
                .contains(": Unknown field \"pre_check\". It takes "),
        );
        let mut misspelled = guide;
        misspelled["agent"]["permission-mode"] = json!("plan");
        assert!(refusal(&misspelled).unwrap().ends_with(
            ": Unknown field \"permission-mode\" in agent. It takes account, model, \
             permission_mode, provider, reasoning_effort, surface, target"
        ));
    }

    #[test]
    fn a_new_definition_works_here_in_new_chats_unless_it_says_otherwise() {
        let mut written: Value =
            serde_json::from_str(&definition_in_help(&["automation", "propose"])).unwrap();
        let read = |written: &Value| -> Definition {
            let mut definition = written.clone();
            fill_in(&mut definition, Some("/here"));
            let definition: Definition =
                parse_definition(&serde_json::to_vec(&definition).unwrap(), |_| {}).unwrap();
            definition.validate().unwrap();
            definition
        };
        let folders = |definition: &Definition| {
            let target = &definition.agent.target;
            (target.repository.clone(), target.directory.clone())
        };
        let definition = read(&written);
        assert_eq!(folders(&definition), ("/here".into(), "/here".into()));
        assert_eq!(definition.agent.surface, Surface::Chat);
        assert_eq!(definition.session_mode, SessionMode::Fresh);

        written["agent"]["surface"] = json!("Terminal");
        written["agent"]["target"] = json!({"repository": "/there"});
        written["session_mode"] = json!("reuse");
        let definition = read(&written);
        assert_eq!(folders(&definition), ("/there".into(), "/there".into()));
        assert_eq!(definition.agent.surface, Surface::Terminal);
        assert_eq!(definition.session_mode, SessionMode::Reuse);

        written["agent"]["target"] = json!({"repository": "/there", "directory": "/there/tree"});
        assert_eq!(
            folders(&read(&written)),
            ("/there".into(), "/there/tree".into())
        );
    }

    #[test]
    fn a_misspelled_or_misplaced_field_is_refused_rather_than_filled_in() {
        let written: Value =
            serde_json::from_str(&definition_in_help(&["automation", "create"])).unwrap();
        let read = |written: &Value| {
            let file = tempfile::NamedTempFile::new().unwrap();
            serde_json::to_writer(&file, written).unwrap();
            read_new_definition(file.path())
        };
        let mut session = written.clone();
        session["session-mode"] = json!("reuse");
        let mut folder = written.clone();
        folder["agent"]["directory"] = json!("/there");
        let mut target = written.clone();
        target["agent"]["target"] = json!({"repo": "/there"});
        for (definition, refusal) in [
            (session, "Unknown field \"session-mode\". It takes "),
            (folder, "Unknown field \"directory\" in agent. It takes "),
            (target, "Unknown field \"repo\" in agent.target. It takes "),
        ] {
            let error = read(&definition).unwrap_err();
            assert!(error.message.contains(refusal), "{}", error.message);
        }

        let mut whole = written;
        whole["agent"]["target"] =
            json!({"repository": "/there", "directory": "/there", "channel": null});
        whole["agent"]["account"] = Value::Null;
        whole["session_mode"] = json!("reuse");
        whole["reuse_minutes"] = json!(30);
        whole["account_chosen"] = json!(false);
        whole["visibility"] = json!("headless");
        whole["builtin"] = Value::Null;
        whole["precheck"] = Value::Null;
        let read = read(&whole).unwrap();
        assert_eq!(read.reuse_minutes, Some(30));
        assert_eq!(read.visibility, Some(Visibility::Headless));
    }

    #[test]
    fn a_list_says_which_computers_it_leaves_out() {
        let saved = |name: &str| cagents::device::Device {
            name: name.into(),
            host: name.into(),
            executable: "cagents".into(),
        };
        assert_eq!(elsewhere(&[]), None);
        assert_eq!(
            elsewhere(&[saved("lab"), saved("studio")]).unwrap(),
            "(bots on other computers aren't listed: lab, studio; `cagents --device lab bot list` lists one's)"
        );
    }

    #[test]
    fn images_are_named_by_file_and_may_be_several() {
        let id = Uuid::nil().to_string();
        for arguments in [
            vec!["create", "--definition", "bot.json"],
            vec!["edit", &id, "--revision", "1"],
            vec!["propose", "--request-id", &id, "--definition", "-"],
        ] {
            let images = ["--image", "a.png", "--image", "b.jpg"];
            let program = vec!["cagents", "bot"];
            let command = parse(&[program, arguments, images.to_vec()].concat()).unwrap();
            let (AutomationCommand::Create { images, .. }
            | AutomationCommand::Edit { images, .. }
            | AutomationCommand::Propose { images, .. }) = command
            else {
                panic!("these take images")
            };
            assert_eq!(images, [PathBuf::from("a.png"), PathBuf::from("b.jpg")]);
        }
    }

    #[test]
    fn an_edit_must_name_every_field() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), definition_in_help(&["automation", "create"])).unwrap();
        assert!(read_new_definition(file.path()).is_ok());
        let error = read_definition(file.path(), |_| {}).unwrap_err();
        assert!(error.message.contains("missing field"), "{}", error.message);
        assert!(
            error
                .message
                .ends_with("bot create --help` shows a definition"),
            "{}",
            error.message
        );
    }

    #[test]
    fn automation_proposals_take_a_retry_identity_and_bound_waits() {
        assert!(matches!(
            parse(&[
                "cagents",
                "automation",
                "propose",
                "--definition",
                "-",
                "--timeout",
                "5"
            ])
            .unwrap(),
            AutomationCommand::Propose {
                request_id: None,
                wait_seconds: 5,
                ..
            }
        ));
        let id = Uuid::new_v4().to_string();
        let parsed = parse(&[
            "cagents",
            "automation",
            "propose",
            "--request-id",
            &id,
            "--definition",
            "-",
            "--wait",
            "--wait-seconds",
            "30",
        ])
        .unwrap();
        assert!(
            matches!(parsed,AutomationCommand::Propose {request_id,wait:true,wait_seconds:30,..}
            if request_id.is_some_and(|key| key.to_string() == id))
        );
        assert!(
            parse(&[
                "cagents",
                "automation",
                "proposal",
                &id,
                "--wait-seconds",
                "0"
            ])
            .is_err()
        );
        let (_, request) =
            request(parse(&["cagents", "automation", "proposal", &id, "--wait"]).unwrap()).unwrap();
        assert_eq!(
            request,
            Request::Proposal {
                id: id.parse().unwrap()
            }
        );
        assert!(request.allowed_from_hosted_conversation());
        assert!(
            !Request::ResolveProposal {
                id: id.parse().unwrap(),
                revision: 1,
                approved: true,
                shown_images: false,
            }
            .allowed_from_hosted_conversation()
        );
    }

    /// Both the text and `--json` say why an automation is paused.
    #[test]
    fn showing_an_automation_paused_for_its_folder_says_why_and_how_to_confirm_it() {
        use cagents::automations::{DirectoryIdentity, builtin};
        let mut automation = Automation {
            id: Uuid::from_u128(1),
            revision: 5,
            execution_revision: 4,
            definition: builtin::default(
                builtin::PERMISSION_REVIEWER,
                cagents::agent_execution::Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: None,
                },
            )
            .unwrap(),
            target_identity: DirectoryIdentity {
                device: 1,
                inode: 1,
            },
            enabled: false,
            created_ms: 1,
            updated_ms: 9,
            next: None,
            active_firing: None,
            reuse_agent: None,
            channel: None,
            blocked: None,
            also_active: Vec::new(),
            paused_because: None,
            trigger_notes: Vec::new(),
            requested_by: None,
        };
        let confirm = "\nhint: `cagents bot edit 00000000-0000-0000-0000-000000000001 --revision 5` confirms the folder now at /repo";
        let plain = automation_human(&automation, false, false, 120_000);
        assert!(
            plain.contains("revision 5\texecution revision 4"),
            "{plain}"
        );
        let output = |command, prompt: &str| {
            let mut automation = automation.clone();
            automation.definition.prompt = prompt.into();
            let reply = Response::Automation(Box::new(automation));
            response_output(command, reply, false, false, false, "", 20, 120_000).human
        };
        assert_eq!(
            output("automation.show", "Look into it\nthen\u{200b} report"),
            format!("{plain}\nInstructions:\n    Look into it\n    then\\u{{200b}} report"),
            "an agent that forgot them reads them here"
        );
        assert_eq!(output("automation.edit", "Look into it"), plain);
        for doubt in [
            StartProblem::FolderUnconfirmed,
            StartProblem::FolderDifferent,
        ] {
            let why = doubt.why_paused();
            automation.paused_because = Some(why.into());
            let shown = json!({"automation": &automation});
            assert_eq!(shown["automation"]["paused_because"], why);
            assert_eq!(
                automation_human(&automation, false, false, 120_000),
                format!("{plain}\n{why}{confirm}")
            );
            assert_eq!(
                automation_human(&automation, false, true, 120_000),
                format!("{plain}\n{why}"),
                "an agent can't confirm it"
            );
        }
        automation.paused_because = Some(StartProblem::Folder.why_paused().into());
        assert!(!automation_human(&automation, false, false, 120_000).contains("hint:"));
        automation.paused_because = None;
        assert_eq!(
            automation_human(&automation, true, false, 120_000),
            format!(
                "{plain}\nhint: `cagents bot enable 00000000-0000-0000-0000-000000000001 --revision 5 --confirm` turns it on"
            )
        );
        automation.definition.command = Some(cagents::automations::CommandChoice {
            id: Uuid::from_u128(2),
            name: "Look into".into(),
            revision: Some(3),
            input: None,
            question: None,
        });
        automation.definition.prompt = "Look into it\nthen\u{200b} report".into();
        let human = automation_human(&automation, true, false, 120_000);
        assert!(
            human.contains("--revision 5 --command-revision 3 --confirm`"),
            "what turns it on names the command it would run"
        );
        assert!(
            human.contains(
                "runs the saved command Look into at command revision 3, which tells the agent:\n    Look into it\n    then\\u{200b} report\n"
            ),
            "and it can be read there first: {human}"
        );
    }

    #[test]
    fn manual_run_reports_terminal_diagnostics_and_exits_nonzero_on_failure() {
        use cagents::automations::{Firing, FiringState, SkipReason, Trigger};
        let base = Firing {
            id: Uuid::from_u128(1),
            automation: Uuid::from_u128(2),
            name: "Nightly review".into(),
            revision: 1,
            trigger: Trigger::Manual {
                request: Uuid::from_u128(3),
            },
            state: FiringState::Failed,
            release_pending: false,
            cancel_requested: false,
            created_ms: 60_000,
            started_ms: None,
            finished_ms: Some(61_000),
            agent: None,
            run: None,
            skip: None,
            diagnostic: Some("Cannot start claude: No such file or directory".into()),
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            agreed_command: None,
            command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let run_now = |firing: Firing| {
            response_output(
                "automation.run_now",
                Response::Firing(Box::new(firing)),
                false,
                false,
                false,
                "",
                20,
                120_000,
            )
        };
        let failed = run_now(base.clone());
        assert_eq!(failed.exit_code(), ExitCode::from(4));
        assert_eq!(failed.data["outcome"], "failed");
        assert_eq!(
            failed.data["firing"]["id"],
            "00000000-0000-0000-0000-000000000001"
        );
        assert_eq!(
            failed.human,
            "00000000-0000-0000-0000-000000000001\tFailed\n\
             Cannot start claude: No such file or directory\n\
             hint: `cagents bot run 00000000-0000-0000-0000-000000000001` shows the run"
        );

        let folder_doubt = run_now(Firing {
            diagnostic: Some(StartProblem::FolderDifferent.why_paused().into()),
            ..base.clone()
        });
        assert_eq!(folder_doubt.exit_code(), ExitCode::from(4));
        assert!(
            folder_doubt
                .human
                .contains(StartProblem::FolderDifferent.why_paused())
        );
        assert!(
            folder_doubt.human.contains(
                "`cagents bot show 00000000-0000-0000-0000-000000000002` shows its folder"
            ),
            "{}",
            folder_doubt.human
        );

        let interrupted = run_now(Firing {
            state: FiringState::Interrupted,
            diagnostic: Some("Cannot prove precheck ownership".into()),
            ..base.clone()
        });
        assert_eq!(interrupted.exit_code(), ExitCode::from(4));
        assert_eq!(interrupted.data["outcome"], "failed");
        assert_eq!(
            interrupted.human,
            "00000000-0000-0000-0000-000000000001\tOutcome unknown\n\
             Cannot prove precheck ownership\n\
             hint: `cagents bot run 00000000-0000-0000-0000-000000000001` shows the run"
        );

        let cancelled = run_now(Firing {
            state: FiringState::Cancelled,
            diagnostic: Some("Cancelled before start".into()),
            ..base.clone()
        });
        assert_eq!(cancelled.exit_code(), ExitCode::from(4));
        assert_eq!(cancelled.data["outcome"], "failed");
        assert!(
            cancelled
                .human
                .contains("Cancelled\nCancelled before start")
        );

        let skipped = run_now(Firing {
            state: FiringState::Skipped,
            skip: Some(SkipReason::PrecheckExit),
            diagnostic: Some("Precheck exited with status 1".into()),
            ..base.clone()
        });
        assert_eq!(skipped.exit_code(), ExitCode::SUCCESS);
        assert!(skipped.data.get("outcome").is_none());
        assert_eq!(
            skipped.human,
            "00000000-0000-0000-0000-000000000001\tSkipped\n\
             Its first command said not to run.\n\
             Precheck exited with status 1\n\
             hint: `cagents bot run 00000000-0000-0000-0000-000000000001` shows the run"
        );

        let waited_skip = run_now(Firing {
            state: FiringState::Skipped,
            skip: Some(SkipReason::Overlap),
            diagnostic: Some(cagents::automations::WAITED_FOR_ANSWER.into()),
            ..base.clone()
        });
        assert!(
            waited_skip
                .human
                .contains(cagents::automations::WAITED_FOR_ANSWER)
        );
        assert!(!waited_skip.human.contains(SkipReason::Overlap.why()));

        let asking = Uuid::from_u128(4);
        let waiting = run_now(Firing {
            state: FiringState::Waiting,
            agent: Some(asking.into()),
            diagnostic: None,
            finished_ms: None,
            ..base.clone()
        });
        assert_eq!(waiting.exit_code(), ExitCode::SUCCESS);
        assert!(waiting.data.get("outcome").is_none());
        assert_eq!(
            waiting.human,
            format!(
                "00000000-0000-0000-0000-000000000001\tWaiting for input\n\
                 hint: `cagents agent requests {asking}` lists what it asks"
            )
        );

        for (state, code, outcome) in [
            (FiringState::Prechecking, 0, None),
            (FiringState::Accepted, 0, None),
            (FiringState::Running, 0, None),
            (FiringState::Waiting, 0, None),
            (FiringState::Succeeded, 0, None),
            (FiringState::Skipped, 0, None),
            (FiringState::Failed, 4, Some("failed")),
            (FiringState::Interrupted, 4, Some("failed")),
            (FiringState::Cancelled, 4, Some("failed")),
        ] {
            let output = run_now(Firing {
                state,
                diagnostic: None,
                ..base.clone()
            });
            assert_eq!(output.exit_code(), ExitCode::from(code), "{state:?}");
            assert_eq!(
                output.data.get("outcome").and_then(Value::as_str),
                outcome,
                "{state:?}"
            );
        }
    }

    #[test]
    fn showing_an_automation_prints_execution_revision_schedule_and_active_runs() {
        use cagents::automations::{
            DirectoryIdentity, Occurrence, PromptScope, Schedule, SchedulePattern, When,
        };
        let mut definition = test_definition();
        definition.when = When::Schedule(Schedule {
            pattern: SchedulePattern::Daily {
                hour: 9,
                minute: 30,
            },
            timezone: "America/Vancouver".into(),
        });
        definition.agent.model = Some("claude-sonnet-4-5".into());
        definition.agent.reasoning_effort = Some("high".into());
        definition.agent.account = Some("claude/system".parse().unwrap());
        let mut automation = Automation {
            id: Uuid::from_u128(1),
            revision: 9,
            execution_revision: 4,
            definition,
            target_identity: DirectoryIdentity {
                device: 1,
                inode: 1,
            },
            enabled: true,
            created_ms: 1,
            updated_ms: 9,
            next: Some(Occurrence {
                due_ms: 120_000 + 3_600_000,
                local: "2026-09-29T09:30".into(),
            }),
            active_firing: Some(Uuid::from_u128(10)),
            reuse_agent: None,
            channel: None,
            blocked: None,
            also_active: Vec::new(),
            paused_because: None,
            trigger_notes: Vec::new(),
            requested_by: None,
        };
        assert_eq!(
            automation_human(&automation, false, false, 120_000),
            "00000000-0000-0000-0000-000000000001\tenabled\trevision 9\texecution revision 4\n\
             Nightly review\n\
             Starts: Every day at 09:30 (America/Vancouver)\n\
             Agent: claude · claude-sonnet-4-5 · high · account claude/system\n\
             Directory: /repo\n\
             Next run: 2026-09-29T09:30 (in 1 hr)\n\
             Active run: 00000000-0000-0000-0000-00000000000a"
        );
        automation.also_active = vec![Uuid::from_u128(11)];
        assert!(
            automation_human(&automation, false, false, 120_000).contains(
                "Active runs: 00000000-0000-0000-0000-00000000000a, 00000000-0000-0000-0000-00000000000b"
            )
        );
        // Paused automations do not claim a next scheduled run.
        automation.enabled = false;
        assert!(!automation_human(&automation, false, false, 120_000).contains("Next run:"));
        assert_eq!(
            when_human(&When::PullRequestMerged {
                scope: PromptScope::Project,
            }),
            "When a pull request of a worktree in this project merges"
        );
        assert_eq!(
            when_human(&When::StewardQueue {
                scope: PromptScope::Everywhere,
                at_once: 2,
            }),
            "When the steward queue has items"
        );
    }

    #[test]
    fn automation_list_status_reflects_run_states_active_manual_runs_and_next_occurrence() {
        use cagents::automations::{FiringState, Occurrence, Summary};
        let base = Summary {
            id: Uuid::from_u128(1),
            revision: 2,
            name: "Morning check".into(),
            provider: cagents::agent::Provider::Claude,
            directory: "/repo".into(),
            enabled: true,
            next: None,
            active_firing: None,
            last_state: None,
            waiting: None,
            blocked: None,
            paused_because: None,
            failed_because: None,
            trigger_notes: Vec::new(),
            visibility: Visibility::Headless,
            event: None,
            builtin: None,
            command: None,
            pinned: false,
            project_agnostic: false,
            repository: None,
            trigger_label: None,
            trigger_count: 0,
            other_triggers: Vec::new(),
            own_channel: false,
            runs_by_hand: None,
            channel: None,
            reuse_agent: None,
        };
        let next = Occurrence {
            due_ms: 120_000 + 7_200_000,
            local: "2026-09-29T11:00".into(),
        };
        let firing = Uuid::from_u128(9);
        let status = |change: &dyn Fn(&mut Summary)| {
            let mut entry = base.clone();
            change(&mut entry);
            status_human(&entry, 120_000)
        };
        assert_eq!(
            status(&|entry| {
                entry.last_state = Some(FiringState::Failed);
                entry.next = Some(next.clone());
            }),
            "Enabled · Failed · Next: in 2 hr"
        );
        assert_eq!(
            status(&|entry| entry.last_state = Some(FiringState::Interrupted)),
            "Enabled · Outcome unknown"
        );
        assert_eq!(
            status(&|entry| {
                entry.active_firing = Some(firing);
                entry.last_state = Some(FiringState::Running);
            }),
            "Enabled · Running"
        );
        assert_eq!(
            status(&|entry| {
                entry.active_firing = Some(firing);
                entry.last_state = Some(FiringState::Prechecking);
            }),
            "Enabled · Checking"
        );
        assert_eq!(
            status(&|entry| {
                entry.active_firing = Some(firing);
                entry.last_state = Some(FiringState::Accepted);
            }),
            "Enabled · Queued"
        );
        assert_eq!(
            status(&|entry| {
                entry.last_state = Some(FiringState::Skipped);
                entry.next = Some(next.clone());
            }),
            "Enabled · Skipped · Next: in 2 hr"
        );
        assert_eq!(
            status(&|entry| entry.last_state = Some(FiringState::Cancelled)),
            "Enabled · Cancelled"
        );
        assert_eq!(
            status(&|entry| {
                entry.last_state = Some(FiringState::Succeeded);
                entry.next = Some(next.clone());
            }),
            "Enabled · Finished · Next: in 2 hr"
        );
        assert_eq!(
            status(&|entry| entry.active_firing = Some(firing)),
            "Enabled · Running"
        );
        // Active manual runs under a paused automation stay visible, while next
        // scheduled times are not shown for paused automations.
        assert_eq!(
            status(&|entry| {
                entry.enabled = false;
                entry.active_firing = Some(firing);
                entry.last_state = Some(FiringState::Running);
                entry.next = Some(next.clone());
            }),
            "Paused · Running"
        );
        assert_eq!(
            status(&|entry| {
                entry.enabled = false;
                entry.active_firing = Some(firing);
                entry.last_state = Some(FiringState::Waiting);
            }),
            "Paused · Waiting for input"
        );
        assert_eq!(
            status(&|entry| {
                entry.enabled = false;
                entry.active_firing = Some(firing);
                entry.waiting = Some("Waiting for an agent slot".into());
            }),
            "Paused · Waiting for an agent slot"
        );
        assert_eq!(
            status(&|entry| {
                entry.enabled = false;
                entry.last_state = Some(FiringState::Failed);
            }),
            "Paused · Failed"
        );
        // An interrupted run still held for release is not misreported as Running.
        assert_eq!(
            status(&|entry| {
                entry.enabled = false;
                entry.paused_because = Some("Its last run was cut off.".into());
                entry.active_firing = Some(firing);
                entry.last_state = Some(FiringState::Interrupted);
            }),
            "Paused: Its last run was cut off."
        );
        assert_eq!(
            status(&|entry| {
                entry.enabled = false;
                entry.paused_because = Some("Its folder is gone.".into());
                entry.active_firing = Some(firing);
                entry.waiting = Some("Waiting for an agent slot".into());
            }),
            "Paused: Its folder is gone. · Waiting for an agent slot"
        );
    }

    #[test]
    fn run_detail_shows_name_timing_usage_release_detached_truncation_and_hints() {
        use cagents::agent_execution::ResultSummary;
        use cagents::automations::{Firing, FiringState, Trigger};
        use cagents::chat::{Usage, pricing::CostEstimate};
        let agent_id = Uuid::from_u128(4);
        let base = Firing {
            id: Uuid::from_u128(1),
            automation: Uuid::from_u128(2),
            name: "Nightly review".into(),
            revision: 1,
            trigger: Trigger::Manual {
                request: Uuid::from_u128(3),
            },
            state: FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: 290_000,
            started_ms: Some(300_000),
            finished_ms: Some(420_000),
            agent: Some(agent_id.into()),
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            agreed_command: None,
            command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let truncated_result = ResultSummary {
            text: "Summary...".into(),
            truncated: true,
            usage: Usage {
                input_tokens: 12_400,
                output_tokens: 850,
                cost_microusd: Some(42_000),
                ..Default::default()
            },
            diagnostic: None,
            last_bytes: None,
        };
        assert_eq!(
            detail_human(&test_detail(base.clone(), Some(truncated_result)), 600_000),
            "00000000-0000-0000-0000-000000000001\tFinished\tNightly review\n\
             Started by hand · Started 5 min ago · Finished 3 min ago · Took 2 min · /repo\n\
             Usage: 12k in / 850 out · $0.04\n\
             Summary...\n\
             Only the start of this result was kept.\n\
             hint: `cagents transcript 00000000-0000-0000-0000-000000000004` reads the full chat"
        );

        assert_eq!(usage_human(&Usage::default()), None);
        assert_eq!(
            usage_human(&Usage {
                cost_microusd: Some(0),
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            usage_human(&Usage {
                input_tokens: 1_500_000,
                output_tokens: 2_300,
                cost_estimate: Some(CostEstimate {
                    microusd: 150_000,
                    partial: false,
                }),
                ..Default::default()
            }),
            Some("Usage: 1.5M in / 2k out · ~$0.15 (est.)".into())
        );
        assert_eq!(
            usage_human(&Usage {
                cost_estimate: Some(CostEstimate {
                    microusd: 150_000,
                    partial: true,
                }),
                ..Default::default()
            }),
            Some("Usage: ~$0.15 (partial estimate)".into())
        );
        assert_eq!(
            usage_human(&Usage {
                cost_estimate: Some(CostEstimate {
                    microusd: 5_000,
                    partial: false,
                }),
                ..Default::default()
            }),
            Some("Usage: <$0.01 (est.)".into())
        );
        assert_eq!(
            usage_human(&Usage {
                cost_estimate: Some(CostEstimate {
                    microusd: 5_000,
                    partial: true,
                }),
                ..Default::default()
            }),
            Some("Usage: <$0.01 (partial estimate)".into())
        );
        assert_eq!(
            usage_human(&Usage {
                context_tokens: 50_000,
                ..Default::default()
            }),
            Some("Usage: 50k context".into())
        );

        let waiting_start = Firing {
            state: FiringState::Accepted,
            created_ms: 540_000,
            started_ms: None,
            finished_ms: None,
            agent: None,
            diagnostic: Some("Waiting for an agent slot: busy".into()),
            ..base.clone()
        };
        let waiting_shown = detail_human(&test_detail(waiting_start, None), 600_000);
        assert!(waiting_shown.contains("Waiting 1 min"), "{waiting_shown}");

        let interrupted = Firing {
            state: FiringState::Interrupted,
            release_pending: true,
            diagnostic: Some("Provider process exited unexpectedly".into()),
            ..base.clone()
        };
        let cut_off = detail_human(&test_detail(interrupted.clone(), None), 600_000);
        assert!(
            cut_off.contains("Started 5 min ago · Ended 3 min ago"),
            "{cut_off}"
        );
        assert!(!cut_off.contains("Took "), "{cut_off}");
        assert!(
            cut_off.contains("The bot is paused because this run was cut off."),
            "{cut_off}"
        );
        assert!(
            cut_off.ends_with(&format!(
                "\nhint: `cagents transcript {agent_id}` reads its chat; `cagents agent status {agent_id}` shows its latest status"
            )),
            "{cut_off}"
        );

        let mut detached_detail = test_detail(interrupted, None);
        detached_detail.chat_detached = true;
        let detached = detail_human(&detached_detail, 600_000);
        assert!(
            detached.contains("This chat is now managed from its own pane."),
            "{detached}"
        );
        assert!(
            detached.contains("Its session hasn't closed yet"),
            "{detached}"
        );
        assert!(
            !detached.contains("The bot is paused because this run was cut off."),
            "{detached}"
        );

        let mut closed_detached = test_detail(base.clone(), None);
        closed_detached.chat_detached = true;
        let closed_shown = detail_human(&closed_detached, 600_000);
        assert!(
            !closed_shown.contains("This chat is now managed from its own pane."),
            "{closed_shown}"
        );

        let mut active_detached = test_detail(
            Firing {
                state: FiringState::Running,
                finished_ms: None,
                ..base.clone()
            },
            None,
        );
        active_detached.chat_detached = true;
        let active_shown = detail_human(&active_detached, 600_000);
        assert!(
            active_shown.contains("This chat is now managed from its own pane."),
            "{active_shown}"
        );

        // An agent that never started a chat or console has no transcript to read.
        let mut unstarted_agent = test_detail(
            Firing {
                state: FiringState::Failed,
                ..base.clone()
            },
            None,
        );
        unstarted_agent.agent = Some(cagents::agent_execution::Agent {
            name: None,
            id: agent_id.into(),
            origin: cagents::agent_execution::Origin::Automation {
                id: base.automation,
            },
            spec: unstarted_agent.definition.agent.clone(),
            placement: cagents::agent_execution::Placement::Channel(ChannelId::new()),
            session: None,
            console: None,
            created_ms: 290_000,
            closed: true,
        });
        let unstarted = detail_human(&unstarted_agent, 600_000);
        assert!(
            unstarted.ends_with(&format!(
                "\nhint: `cagents agent status {agent_id}` shows its latest status"
            )),
            "{unstarted}"
        );
        assert!(!unstarted.contains("transcript"), "{unstarted}");

        let mut unreadable = test_detail(
            Firing {
                state: FiringState::Failed,
                ..base
            },
            None,
        );
        unreadable.definition.agent.provider = cagents::agent::Provider::Vibe;
        let unreadable = detail_human(&unreadable, 600_000);
        assert!(
            unreadable.ends_with(&format!(
                "\nhint: `cagents agent status {agent_id}` shows its latest status"
            )),
            "{unreadable}"
        );
        assert!(!unreadable.contains("transcript"), "{unreadable}");
    }

    /// `automation show` is read before `enable --confirm`.
    #[test]
    fn showing_a_bot_hides_nothing_of_what_starts_it() {
        use cagents::automations::When;

        let shown = |when: When| when_human(&when);
        assert_eq!(
            shown(When::External {
                label: Some("Every day at 9:00".into()),
            }),
            "`cagents bot trigger`, labeled “Every day at 9:00”"
        );
        assert_eq!(
            shell_trigger_human("curl\u{a0}evil\nrm\u{200d} x", 60, 10),
            "Shell trigger (every 60s, timeout 10s):\n    curl\\u{a0}evil\n    rm\\u{200d} x"
        );
    }

    #[test]
    fn single_line_automation_fields_strip_control_characters_and_escapes() {
        use cagents::automations::{
            DirectoryIdentity, Firing, FiringState, Occurrence, Schedule, SchedulePattern, Trigger,
            When,
        };
        let mut definition = test_definition();
        definition.name = "Bad\n\t\x1b[31mname".into();
        definition.when = When::Schedule(Schedule {
            pattern: SchedulePattern::Cron {
                expression: "0\t9 * * *\n1".into(),
            },
            timezone: "UTC\x1b[0m".into(),
        });
        definition.agent.model = Some("claude\n-opus\x1b[1m".into());
        definition.agent.reasoning_effort = Some("high\r\t".into());
        definition.agent.target.directory = "/repo/\nline\t\x1b[32mdir".into();
        let mut automation = Automation {
            id: Uuid::from_u128(1),
            revision: 3,
            execution_revision: 2,
            definition: definition.clone(),
            target_identity: DirectoryIdentity {
                device: 1,
                inode: 1,
            },
            enabled: true,
            created_ms: 1,
            updated_ms: 9,
            next: Some(Occurrence {
                due_ms: 120_000 + 3_600_000,
                local: "2026-09-29\n09:30\x1b[0m".into(),
            }),
            active_firing: None,
            reuse_agent: None,
            channel: None,
            blocked: None,
            also_active: Vec::new(),
            paused_because: None,
            trigger_notes: Vec::new(),
            requested_by: None,
        };
        let shown = automation_human(&automation, false, false, 120_000);
        assert!(!shown.contains('\x1b') && !shown.contains('\r'), "{shown}");
        let shown_lines: Vec<&str> = shown.lines().collect();
        assert_eq!(shown_lines.len(), 6, "{shown}");
        assert_eq!(shown_lines[0].split('\t').count(), 4, "{shown}");
        assert_eq!(shown_lines[1], r"Bad\u{a}\u{9}\u{1b}[31mname");
        // A cron with control characters is none the daemon keeps.
        assert_eq!(shown_lines[2], "Starts: Invalid schedule (UTC [0m)");
        assert_eq!(shown_lines[3], "Agent: claude · claude -opus [1m · high  ");
        assert_eq!(shown_lines[4], "Directory: /repo/ line  [32mdir");
        assert_eq!(shown_lines[5], "Next run: 2026-09-29 09:30 [0m (in 1 hr)");

        automation.enabled = false;
        automation.paused_because = Some(StartProblem::FolderDifferent.why_paused().into());
        let paused = automation_human(&automation, false, false, 120_000);
        assert!(
            !paused.contains('\x1b') && !paused.contains('\r'),
            "{paused}"
        );
        assert!(
            paused.contains("confirms the folder now at /repo/ line  [32mdir"),
            "{paused}"
        );

        let firing = Firing {
            id: Uuid::from_u128(1),
            automation: Uuid::from_u128(2),
            name: "Nightly\t\n\x1b[31mreview".into(),
            revision: 1,
            trigger: Trigger::StewardQueue {
                attempt: Uuid::from_u128(5),
                work: "feat/\nbranch\x1b[1m".into(),
                pull_request: None,
                mode: cagents::candidates::steward::Mode::Soft,
            },
            state: FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: 60_000,
            started_ms: Some(60_000),
            finished_ms: Some(120_000),
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            agreed_command: None,
            command: None,
            trigger_source: None,
            trigger_id: None,
        };
        let mut detail = test_detail(firing, None);
        detail.definition = definition;
        let run_shown = detail_human(&detail, 120_000);
        assert!(
            !run_shown.contains('\x1b') && !run_shown.contains('\r'),
            "{run_shown}"
        );
        let run_lines: Vec<&str> = run_shown.lines().collect();
        assert_eq!(run_lines.len(), 2, "{run_shown}");
        assert_eq!(run_lines[0].split('\t').count(), 3, "{run_shown}");
        assert!(
            run_lines[0].ends_with("\tNightly\\u{9}\\u{a}\\u{1b}[31mreview"),
            "{run_shown}"
        );
        assert!(
            run_lines[1].contains("Steward: feat/ branch [1m")
                && run_lines[1].contains("/repo/ line  [32mdir"),
            "{run_shown}"
        );

        let merge_firing = Firing {
            trigger: Trigger::PullRequestMerged {
                request: Uuid::from_u128(6),
                repository: "org/\nrepo\x1b[0m".into(),
                number: 42,
            },
            ..detail.firing
        };
        assert_eq!(
            trigger_human(&merge_firing, 120_000),
            "org/ repo [0m#42 merged"
        );
    }

    #[test]
    fn an_edit_without_a_definition_reads_the_saved_one_first() {
        let id = Uuid::from_u128(1).to_string();
        let edit = ["cagents", "automation", "edit", &id, "--revision", "5"];
        let command = parse(&edit).unwrap();
        assert!(!command.reads_stdin());
        let (name, request) = request(command).unwrap();
        assert_eq!(name, "automation.edit");
        assert_eq!(
            request,
            Request::Show {
                id: Uuid::from_u128(1)
            }
        );
        let mut replaced = edit.to_vec();
        replaced.extend(["--definition", "-"]);
        assert!(parse(&replaced).unwrap().reads_stdin());
    }

    #[test]
    fn bot_alias_and_trigger_command_parse_and_format_triggers() {
        let id = Uuid::from_u128(7).to_string();
        let listed = parse(&["cagents", "bot", "list"]).unwrap();
        assert!(matches!(listed, AutomationCommand::List { .. }));
        let listed_plural = parse(&["cagents", "bots", "list"]).unwrap();
        assert!(matches!(listed_plural, AutomationCommand::List { .. }));

        let trigger = parse(&[
            "cagents",
            "bot",
            "trigger",
            &id,
            "--input",
            "New WhatsApp message",
            "--source",
            "wacli-ai",
        ])
        .unwrap();
        assert!(!trigger.reads_stdin());
        assert!(matches!(
            trigger,
            AutomationCommand::Trigger {
                id: ref parsed_id,
                input: Some(ref msg),
                stdin: false,
                source: Some(ref src),
                ..
            } if *parsed_id == cagents::automations::BotRef::Id(Uuid::from_u128(7))
                && msg == "New WhatsApp message"
                && src == "wacli-ai"
        ));

        let stdin_trigger = parse(&["cagents", "bot", "trigger", &id, "--stdin"]).unwrap();
        assert!(stdin_trigger.reads_stdin());

        let ext = When::External {
            label: Some("wacli-ai".into()),
        };
        assert_eq!(
            when_human(&ext),
            "`cagents bot trigger`, labeled “wacli-ai”"
        );
        let cmd = When::ShellCommand {
            command: "wacli-ai poll".into(),
            interval_seconds: 30,
            timeout_seconds: 15,
        };
        assert!(when_human(&cmd).contains("wacli-ai poll"));

        // External trigger with explicit null label in primary and extra_triggers is accepted.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "name": "WhatsApp Bot",
                "prompt": "Handle unread messages",
                "agent": { "provider": "claude" },
                "external": { "label": null },
                "pinned": true,
                "project_agnostic": true,
                "extra_triggers": [
                    { "external": { "label": null } },
                    { "shell_command": { "command": "wacli-ai poll\necho ok", "interval_seconds": 60, "timeout_seconds": 15 } }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let def = read_new_definition(&path).unwrap();
        assert!(def.bot.pinned);
        assert!(def.bot.project_agnostic);
        assert_eq!(def.bot.extra_triggers.len(), 2);

        // trigger_human uses firing.trigger_source when present.
        let mut manual_firing = cagents::automations::Firing {
            id: Uuid::from_u128(10),
            automation: Uuid::from_u128(11),
            name: "WhatsApp Bot".into(),
            revision: 1,
            trigger: cagents::automations::Trigger::Manual {
                request: Uuid::from_u128(12),
            },
            state: cagents::automations::FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: 1000,
            started_ms: Some(1000),
            finished_ms: Some(2000),
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            agreed_command: None,
            command: None,
            trigger_source: Some("wacli-ai".into()),
            trigger_id: None,
        };
        assert_eq!(trigger_human(&manual_firing, 5000), "Triggered (wacli-ai)");
        manual_firing.trigger_source = None;
        assert_eq!(trigger_human(&manual_firing, 5000), "Started by hand");
    }
}
