//! Explicit user management of daemon-owned schedules. Revision and request
//! identities make confirmations and retries independent of CLI process life.
use super::*;
use cagents::agent_execution::Surface;
use cagents::automations::{
    Automation, Definition, HistoryCursor, Request, Response, SessionMode, StartProblem, Visibility,
};
use uuid::Uuid;

pub(super) fn execute(command: AutomationCommand) -> Result<CommandOutput, AppError> {
    execute_with_context(command, &ServiceRequestContext::capture())
}

pub(super) fn execute_with_context(
    command: AutomationCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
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
    let (again, page) = again(&command, &super::format::program());
    // Saved as it is, an automation is read first for the definition to send.
    let unchanged = match &command {
        AutomationCommand::Edit {
            revision,
            definition: None,
            ..
        } => Some(*revision),
        _ => None,
    };
    let starts = match &command {
        AutomationCommand::Enable { id, .. } | AutomationCommand::RunNow { id, .. } => Some(*id),
        _ => None,
    };
    let (name, request) = request(command)?;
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
    if (unchanged.is_some() || !request.allowed_from_hosted_conversation())
        && context.hosted_agent()
    {
        return Err(AppError::new(
            "automation_authority",
            "An inherited agent capability cannot alter unattended schedules; use automation propose for user approval",
        ));
    }
    let mut client = context.connect()?;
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
        let Response::Automation(saved) = reply else {
            return Err(AppError::new(
                "protocol",
                "The daemon did not return the saved automation",
            ));
        };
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
    let outcome = match (&reply, wait) {
        (Response::Proposal(proposal), Some(_)) => Some(proposal_outcome(&proposal.state)),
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
                    "{}\tApproved automation {automation}, execution revision {execution_revision}",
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
            "Automation approval requests".into(),
        ),
        Response::Listed(entries) => {
            let human = list_human(&entries, &again, page);
            (json!({"automations": entries}), human)
        }
        Response::Automation(automation) => {
            let mut human =
                automation_human(&automation, unchanged.is_some(), context.hosted_agent());
            if name == "automation.show" {
                human.push_str("\n\n");
                human.push_str(&details_human(&automation, now_ms()));
            }
            (json!({"automation": automation}), human)
        }
        Response::Firing(firing) => {
            let human = firing_human(&firing, now_ms());
            (json!({"firing": firing}), human)
        }
        Response::History(history) => {
            let human = history_human(&history, &again, now_ms());
            (json!({"history": history}), human)
        }
        Response::Audit(page) => {
            let human = audit_human(&page, &again, now_ms());
            (json!({"audit": page}), human)
        }
        Response::Detail(detail) => {
            let human = detail_human(
                &detail.firing,
                detail.run.as_ref().map(|run| &run.result),
                now_ms(),
            );
            (json!({"run": detail}), human)
        }
        Response::Removed => (
            json!({"removed": true}),
            "Automation removed. Past runs remain in history.".into(),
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
    Ok(CommandOutput {
        command: name,
        data,
        human,
    })
}

/// `automation`, why it is paused and what turns it on again. One just saved
/// `unchanged` has its folder. Only the person can confirm one, so an agent
/// `hosted` here isn't told how.
fn automation_human(automation: &Automation, unchanged: bool, hosted: bool) -> String {
    let mut human = format!(
        "{}\t{}\trevision {}\n{}",
        automation.id,
        if automation.enabled {
            "enabled"
        } else {
            "paused"
        },
        automation.revision,
        automation.definition.name
    );
    let why = automation.paused_because.as_deref();
    if let Some(why) = why.or(automation.blocked.as_deref()) {
        human.push('\n');
        human.push_str(why);
    }
    if hosted {
        return human;
    }
    if why.and_then(StartProblem::folder_doubt).is_some() {
        human.push('\n');
        human.push_str(&confirm_folder_hint(automation));
    } else if unchanged && !automation.enabled {
        human.push('\n');
        human.push_str(&super::format::hint(&[(
            format!(
                "{} automation enable {} --revision {} --confirm",
                super::format::program(),
                automation.id,
                automation.revision
            ),
            "turns it on",
        )]));
    }
    human
}

/// What `automation` does: when it runs, what as and where, the revision that
/// `run-now` asks for, and its prompt.
fn details_human(automation: &Automation, now_ms: u64) -> String {
    let definition = &automation.definition;
    let agent = &definition.agent;
    let mut runs = when_human(&definition.when);
    if let Some(next) = &automation.next {
        runs.push_str(&format!(
            "; next {}",
            super::format::relative_time(next.due_ms, now_ms)
        ));
    }
    let mut with = vec![agent.provider.executable().to_owned()];
    for (label, value) in [
        ("model", &agent.model),
        ("effort", &agent.reasoning_effort),
        ("permissions", &agent.permission_mode),
    ] {
        if let Some(value) = value {
            with.push(format!("{label} {}", super::format::visible(value)));
        }
    }
    let prompt: String = definition
        .prompt
        .trim_end()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    format!(
        "Runs: {runs}\nAgent: {}\nFolder: {}\nExecution revision: {}\nPrompt:\n{prompt}",
        with.join(", "),
        super::format::visible(&agent.target.directory.to_string_lossy()),
        automation.execution_revision,
    )
}

/// What starts an automation's runs.
fn when_human(when: &cagents::automations::When) -> String {
    use cagents::automations::{PromptScope, SchedulePattern, When};
    let place = |scope: &PromptScope| match scope {
        PromptScope::Project => "in its project",
        PromptScope::Everywhere => "in any project",
    };
    match when {
        When::Schedule(schedule) => {
            const DAYS: [&str; 7] = [
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday",
            ];
            let at = match &schedule.pattern {
                SchedulePattern::Hourly { minute } => {
                    format!("every hour at minute {minute}")
                }
                SchedulePattern::Daily { hour, minute } => {
                    format!("every day at {hour:02}:{minute:02}")
                }
                SchedulePattern::Weekdays { hour, minute } => {
                    format!("Monday to Friday at {hour:02}:{minute:02}")
                }
                SchedulePattern::Weekly {
                    weekday,
                    hour,
                    minute,
                } => {
                    let day = usize::from(*weekday)
                        .checked_sub(1)
                        .and_then(|day| DAYS.get(day))
                        .unwrap_or(&"an unknown day");
                    format!("every week on {day} at {hour:02}:{minute:02}")
                }
                SchedulePattern::Cron { expression } => {
                    format!("cron {}", super::format::visible(expression))
                }
            };
            format!("{at}, {}", super::format::visible(&schedule.timezone))
        }
        When::PermissionPrompt { scope } => {
            format!("when an agent {} asks for permission", place(scope))
        }
        When::PullRequestMerged { scope } => {
            format!("when a worktree's pull request {} merges", place(scope))
        }
        When::StewardQueue { scope, at_once } => format!(
            "when the steward queue has items {}, up to {at_once} at once",
            place(scope)
        ),
    }
}

/// How to confirm the folder now at `automation`'s path from here.
fn confirm_folder_hint(automation: &Automation) -> String {
    super::format::hint(&[(
        format!(
            "{} automation edit {} --revision {}",
            super::format::program(),
            automation.id,
            automation.revision
        ),
        format!(
            "confirms the folder now at {}",
            automation.definition.agent.target.directory.display()
        )
        .as_str(),
    )])
}

/// Which automation answers each live session's prompts.
fn answering_human(status: &cagents::automations::prompts::Status) -> String {
    if status.sessions.is_empty() {
        return "No automation answers permission prompts in a live chat or terminal".into();
    }
    let mut lines = vec!["SESSION\tANSWERED BY\tSTATE".to_owned()];
    lines.extend(status.sessions.iter().map(|coverage| {
        format!(
            "{}\t{}\t{}",
            coverage.session,
            coverage.name,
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
            let mut line = format!(
                "{} {} {}: {}",
                decision.session,
                decision.outcome.label(),
                decision.asked(),
                decision.reason
            );
            if let Some(action) = &decision.action {
                line.push_str(&format!(" [{action}]"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The command that lists a page like the one `command` asks for, with the
/// `--limit` it was given, for a hint to add its cursor to, such as
/// "cagents automation history 0f3c… --limit 50"; and that page's size.
/// Empty for a command that lists nothing.
fn again(command: &AutomationCommand, program: &str) -> (String, usize) {
    let (listing, limit) = match command {
        AutomationCommand::List { limit, .. } => ("list".to_owned(), *limit),
        AutomationCommand::History { id, limit, .. } => (
            id.map_or_else(|| "history".to_owned(), |id| format!("history {id}")),
            *limit,
        ),
        AutomationCommand::Audit { id, limit, .. } => (format!("audit {id}"), *limit),
        _ => return (String::new(), 0),
    };
    let mut again = format!("{program} automation {listing}");
    if let Some(limit) = limit {
        again.push_str(&format!(" --limit {limit}"));
    }
    (again, super::budget::page_size(limit))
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

/// Whether an automation runs, and what keeps it or its run from going on.
fn status_human(entry: &cagents::automations::Summary) -> String {
    if let Some(why) = &entry.paused_because {
        format!("Paused: {why}")
    } else if let Some(why) = &entry.blocked {
        format!("Blocked: {why}")
    } else if !entry.enabled {
        "Paused".into()
    } else if let Some(why) = &entry.waiting {
        format!("Enabled · {why}")
    } else if entry.last_state == Some(cagents::automations::FiringState::Waiting) {
        "Enabled · Waiting for input".into()
    } else {
        "Enabled".into()
    }
}

/// `entries`, then, where they fill the `page` that `again` asked for, how
/// to list those after them.
fn list_human(entries: &[cagents::automations::Summary], again: &str, page: usize) -> String {
    let mut human = super::format::table(
        ["AUTOMATION", "NAME", "PROVIDER", "STATUS", "DIRECTORY"],
        entries
            .iter()
            .map(|entry| {
                [
                    entry.id.to_string(),
                    entry.name.clone(),
                    entry.provider.executable().into(),
                    status_human(entry),
                    entry.directory.display().to_string(),
                ]
            })
            .collect(),
        "No automations",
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
        ["FIRING", "AUTOMATION", "NAME", "STATE", "CREATED", "DETAIL"],
        history
            .firings
            .iter()
            .map(|run| {
                // The diagnostic says it better than the reason it narrows.
                let mut detail = run
                    .skip
                    .as_ref()
                    .filter(|_| !run.awaited_answer())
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
                    run.name.clone(),
                    run.state_label().into(),
                    super::format::relative_time(run.created_ms, now_ms),
                    detail,
                ]
            })
            .collect(),
        "No automation history",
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

/// One run's outcome, in the order the native run view shows it. A run that
/// failed to start has no result text, and its agent diagnostic usually repeats
/// the firing's; neither may hide the failure or print it twice.
fn detail_human(
    firing: &cagents::automations::Firing,
    result: Option<&cagents::agent_execution::ResultSummary>,
    now_ms: u64,
) -> String {
    let mut lines = vec![format!("{}\t{}", firing.id, firing.state_label())];
    lines.extend(firing.describe_account(ToString::to_string));
    // One skipped for a run that asked something says so in its diagnostic.
    let skip = firing.skip.as_ref().filter(|_| !firing.awaited_answer());
    lines.extend(skip.map(|skip| skip.why().to_owned()));
    lines.extend(firing.note().map(str::to_owned));
    if let Some(result) = result {
        // Until its subagents are done, its diagnostic says so instead.
        if !result.text.is_empty() && !firing.awaits_subagents() {
            lines.push(result.text.clone());
        }
        if let Some(diagnostic) = &result.diagnostic
            && firing.note() != Some(diagnostic.as_str())
        {
            lines.push(diagnostic.clone());
        }
    }
    lines.extend(skipped_occurrences_human(firing, now_ms));
    if let (cagents::automations::FiringState::Waiting, Some(agent)) = (firing.state, firing.agent)
    {
        lines.push(super::format::hint(&[(
            format!("{} agent requests {agent}", super::format::program()),
            "lists what it asks",
        )]));
    }
    if firing.folder_doubt().is_some() {
        lines.push(super::format::hint(&[(
            format!(
                "{} automation show {}",
                super::format::program(),
                firing.automation
            ),
            "shows its folder, and the revision that `automation edit` confirms it at",
        )]));
    }
    lines.join("\n")
}

/// A firing just requested or changed: its state, and for one that waits, what
/// holds it.
fn firing_human(firing: &cagents::automations::Firing, now_ms: u64) -> String {
    let mut lines = vec![format!("{}\t{}", firing.id, firing.state_label())];
    if firing.waits_for().is_some() {
        lines.extend(firing.diagnostic.clone());
    }
    lines.extend(skipped_occurrences_human(firing, now_ms));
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

fn request(command: AutomationCommand) -> Result<(&'static str, Request), AppError> {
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
        AutomationCommand::Create { definition } => (
            "automation.create",
            Request::Create {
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
        AutomationCommand::Show { id } => ("automation.show", Request::Show { id }),
        AutomationCommand::Edit {
            id,
            revision,
            definition,
        } => (
            "automation.edit",
            match definition {
                Some(definition) => Request::Edit {
                    id,
                    revision,
                    // Filled in, a field left out would change what is saved.
                    definition: read_definition(&definition, |_| {})?,
                },
                // The definition to save again; see `execute_with_context`.
                None => Request::Show { id },
            },
        ),
        AutomationCommand::Enable {
            id,
            revision,
            confirm,
        } => (
            "automation.enable",
            Request::SetEnabled {
                id,
                revision,
                enabled: true,
                confirmed: confirm,
            },
        ),
        AutomationCommand::Disable { id, revision } => (
            "automation.disable",
            Request::SetEnabled {
                id,
                revision,
                enabled: false,
                confirmed: false,
            },
        ),
        AutomationCommand::Remove { id, revision } => {
            ("automation.remove", Request::Remove { id, revision })
        }
        AutomationCommand::RunNow {
            id,
            execution_revision,
            request_id,
            confirm,
        } => (
            "automation.run_now",
            Request::RunNow {
                id,
                execution_revision,
                request: request_id,
                confirmed: confirm,
            },
        ),
        AutomationCommand::Cancel { id, firing } => {
            ("automation.cancel", Request::Cancel { id, firing })
        }
        AutomationCommand::Audit { id, before, limit } => (
            "automation.audit",
            Request::Audit {
                id,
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
                id,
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
            automation,
            session,
            limit,
        } => (
            "automation.decisions",
            Request::PromptDecisions {
                automation,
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
    // Naming one of the two names the other.
    let folder = target
        .get("directory")
        .or_else(|| target.get("repository"))
        .cloned()
        .or_else(|| here.map(Value::from));
    if let Some(folder) = folder {
        for field in ["repository", "directory"] {
            target.entry(field).or_insert_with(|| folder.clone());
        }
    }
}

/// The automation definition in the file at `path`, with what `complete` fills
/// in, refusing a field automations don't have.
fn read_definition(path: &Path, complete: impl FnOnce(&mut Value)) -> Result<Definition, AppError> {
    #[derive(serde::Deserialize)]
    struct DefinitionInput {
        visibility: Option<Visibility>,
        #[serde(flatten)]
        definition: Definition,
    }
    let invalid =
        |error: serde_json::Error| invalid_definition("automation_definition", "automation", error);
    let bytes = definition_bytes(path, "automation_definition", "automation")?;
    let DefinitionInput {
        visibility,
        mut definition,
    } = parse_definition(&bytes, complete).map_err(invalid)?;
    definition.visibility = visibility;
    let mut known = serde_json::to_value(&definition).map_err(invalid)?;
    // Left out where they say nothing, and `channel` is `placement` by its
    // earlier name.
    for field in ["reuse_minutes", "account_chosen", "visibility", "builtin"] {
        if known.get(field).is_none() {
            known[field] = Value::Null;
        }
    }
    known["agent"]["target"]["channel"] = Value::Null;
    refuse_unknown_field(
        "automation_definition",
        &serde_json::from_slice(&bytes).map_err(invalid)?,
        &known,
    )?;
    definition
        .validate()
        .map_err(|e| AppError::new("automation_definition", e))?;
    Ok(definition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::definition_in_help;

    #[test]
    fn readable_automation_lists_have_headers_empty_states_and_plain_values() {
        assert_eq!(
            list_human(&[], "cagents automation list", 20),
            "No automations"
        );
        let entry = cagents::automations::Summary {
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
            visibility: Visibility::Headless,
            event: None,
            builtin: None,
        };
        let human = list_human(std::slice::from_ref(&entry), "cagents automation list", 20);
        assert_eq!(human.lines().count(), 2);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["AUTOMATION", "NAME", "PROVIDER", "STATUS", "DIRECTORY"]
        );
        assert!(human.contains("Morning check"));
        assert!(human.contains("Blocked: Missing account repair required"));
        assert!(human.ends_with("/repo"));
        let status = |change: fn(&mut cagents::automations::Summary)| {
            let mut entry = entry.clone();
            entry.blocked = None;
            change(&mut entry);
            status_human(&entry)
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
            "cagents automation list --limit 1",
            1,
        );
        assert!(
            full.ends_with(&format!(
                "\nhint: `cagents automation list --limit 1 --after {}` lists those after these",
                entry.id
            )),
            "{full}"
        );
    }

    /// `cagents automation run` at the agent limit says the run waits for a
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
        };
        let id = "00000000-0000-0000-0000-000000000001\tFailed";
        let failed = ResultSummary {
            diagnostic: Some(diagnostic.into()),
            ..Default::default()
        };
        assert_eq!(
            detail_human(&firing, Some(&failed), 120_000),
            format!("{id}\n{diagnostic}")
        );
        assert_eq!(
            detail_human(&firing, None, 120_000),
            format!("{id}\n{diagnostic}")
        );
        // Skipped for a run that asked something, it gives only that reason.
        let waited = Firing {
            state: FiringState::Skipped,
            skip: Some(cagents::automations::SkipReason::Overlap),
            diagnostic: Some(cagents::automations::WAITED_FOR_ANSWER.into()),
            ..firing.clone()
        };
        assert_eq!(
            detail_human(&waited, None, 120_000)
                .lines()
                .skip(1)
                .collect::<Vec<_>>(),
            [cagents::automations::WAITED_FOR_ANSWER]
        );
        let distinct = ResultSummary {
            text: "Partial result".into(),
            diagnostic: Some("Provider exited with status 1".into()),
            ..Default::default()
        };
        assert_eq!(
            detail_human(&firing, Some(&distinct), 120_000),
            format!("{id}\n{diagnostic}\nPartial result\nProvider exited with status 1")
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
            detail_human(&succeeded, Some(&result), 120_000),
            "00000000-0000-0000-0000-000000000001\tFinished\nAll checks passed"
        );
        let routed = Firing {
            account: Some(cagents::automations::RunAccount {
                account: "claude/system".parse().unwrap(),
                reason: cagents::automations::AccountReason::Default,
                instead_of: None,
            }),
            ..succeeded
        };
        assert_eq!(
            detail_human(&routed, Some(&result), 120_000),
            "00000000-0000-0000-0000-000000000001\tFinished\nRan on claude/system, the default account for its project.\nAll checks passed"
        );
        let asking = Uuid::from_u128(4);
        let waiting = Firing {
            state: FiringState::Waiting,
            agent: Some(asking.into()),
            account: None,
            ..routed
        };
        let shown = detail_human(&waiting, None, 120_000);
        assert!(
            shown.ends_with(&format!(
                "\nhint: `cagents agent requests {asking}` lists what it asks"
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
                "cagents automation history",
                120_000
            ),
            "No automation history"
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
        };
        let page = HistoryPage {
            firings: vec![firing],
            next: Some(HistoryCursor {
                created_ms: 60_000,
                id: Uuid::from_u128(1),
            }),
        };
        let human = history_human(&page, "cagents automation history", 120_000);
        assert!(human.starts_with("FIRING"));
        assert!(human.contains("Morning check"));
        assert!(human.contains("Skipped"));
        assert!(human.contains("1 min ago"));
        assert!(
            human.contains("first command at once: Try later; its chat is still being released")
        );
        assert!(
            human.ends_with(
                "\nhint: `cagents automation history --before-ms 60000 \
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
                "cagents automation history",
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
            history_human(&page, "cagents automation history", 120_000)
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
            let grouped_human = history_human(&grouped_page, "cagents automation history", now);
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
        assert_eq!(earlier_poll.unwrap_err().kind, "protocol");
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
            }
        );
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
        let human = audit_human(&page, "cagents automation audit ID", 100);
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
                && human.contains("`cagents automation audit ID --before 42` lists earlier events")
        );
        assert_eq!(
            audit_human(
                &LifecyclePage {
                    events: vec![],
                    next: None,
                    earlier_events_unavailable: false
                },
                "cagents automation audit ID",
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
            assert!(error.message.starts_with(refusal), "{}", error.message);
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
    fn an_edit_must_name_every_field() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), definition_in_help(&["automation", "create"])).unwrap();
        assert!(read_new_definition(file.path()).is_ok());
        let error = read_definition(file.path(), |_| {}).unwrap_err();
        assert!(error.message.contains("missing field"), "{}", error.message);
        assert!(
            error
                .message
                .ends_with("automation create --help` shows a definition"),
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
                approved: true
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
            requested_by: None,
        };
        let details = details_human(&automation, 0);
        assert!(
            details.starts_with("Runs: when an agent in any project asks for permission\nAgent: "),
            "{details}"
        );
        assert!(
            details.contains("\nFolder: /repo\nExecution revision: 4\nPrompt:\n"),
            "{details}"
        );
        assert!(details.ends_with(automation.definition.prompt.trim_end()));
        let confirm = "\nhint: `cagents automation edit 00000000-0000-0000-0000-000000000001 --revision 5` confirms the folder now at /repo";
        let plain = automation_human(&automation, false, false);
        for doubt in [
            StartProblem::FolderUnconfirmed,
            StartProblem::FolderDifferent,
        ] {
            let why = doubt.why_paused();
            automation.paused_because = Some(why.into());
            let shown = json!({"automation": &automation});
            assert_eq!(shown["automation"]["paused_because"], why);
            assert_eq!(
                automation_human(&automation, false, false),
                format!("{plain}\n{why}{confirm}")
            );
            assert_eq!(
                automation_human(&automation, false, true),
                format!("{plain}\n{why}"),
                "an agent can't confirm it"
            );
        }
        automation.paused_because = Some(StartProblem::Folder.why_paused().into());
        assert!(!automation_human(&automation, false, false).contains("hint:"));
        automation.paused_because = None;
        assert_eq!(
            automation_human(&automation, true, false),
            format!(
                "{plain}\nhint: `cagents automation enable 00000000-0000-0000-0000-000000000001 --revision 5 --confirm` turns it on"
            )
        );
    }

    #[test]
    fn a_schedule_reads_as_a_person_would_say_it() {
        use cagents::automations::{PromptScope, Schedule, SchedulePattern, When};
        let (hour, minute) = (9, 5);
        for (pattern, expected) in [
            (
                SchedulePattern::Hourly { minute },
                "every hour at minute 5, UTC",
            ),
            (
                SchedulePattern::Daily { hour, minute },
                "every day at 09:05, UTC",
            ),
            (
                SchedulePattern::Weekdays { hour, minute },
                "Monday to Friday at 09:05, UTC",
            ),
            (
                SchedulePattern::Weekly {
                    weekday: 7,
                    hour,
                    minute,
                },
                "every week on Sunday at 09:05, UTC",
            ),
            (
                SchedulePattern::Cron {
                    expression: "*/5 * * * *".into(),
                },
                "cron */5 * * * *, UTC",
            ),
        ] {
            let when = When::Schedule(Schedule {
                pattern,
                timezone: "UTC".into(),
            });
            assert_eq!(when_human(&when), expected);
        }
        assert_eq!(
            when_human(&When::PullRequestMerged {
                scope: PromptScope::Project
            }),
            "when a worktree's pull request in its project merges"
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
}
