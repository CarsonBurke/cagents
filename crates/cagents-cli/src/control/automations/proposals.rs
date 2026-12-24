//! What agents have asked to schedule, for the person to read and answer.
use super::*;
use cagents::{
    account::AccountId,
    agent_execution::{
        Lineage, Operation, Origin, Placement, Reply, Surface, directory::Scope as Sessions,
    },
    automations::{MAX_HISTORY_PAGE, Proposal, ProposalState, SessionMode, When},
    chat::permission_mode,
};
use uuid::Uuid;

/// What these commands ask of the daemon.
trait Daemon {
    fn send(&mut self, request: Request) -> Result<Response, ControlError>;

    /// The repository of every open project.
    fn projects(&mut self) -> Result<Vec<PathBuf>, ControlError>;

    /// The title of the conversation `asker`, while a session continues it.
    fn title(&mut self, asker: Lineage) -> Option<String>;

    /// What the account `id` is called.
    fn account(&mut self, id: &AccountId) -> Option<String>;
}

struct Connection {
    client: ControlClient,
    authority: Authority,
}

impl Connection {
    fn open(context: &ServiceRequestContext) -> Result<Self, AppError> {
        Ok(Self {
            client: context.connect()?,
            authority: context.authority.clone(),
        })
    }
}

impl Daemon for Connection {
    fn send(&mut self, request: Request) -> Result<Response, ControlError> {
        self.client
            .automation_with_visibility(self.authority.clone(), request)
    }

    fn projects(&mut self) -> Result<Vec<PathBuf>, ControlError> {
        let (_, projects) = self.client.read_workspace_projects()?;
        Ok(projects
            .into_iter()
            .map(|project| project.repository)
            .collect())
    }

    fn title(&mut self, asker: Lineage) -> Option<String> {
        if !human_output() {
            return None;
        }
        let Ok(Reply::Sessions(listing)) = self
            .client
            .agent(self.authority.clone(), Operation::Sessions(Sessions::All))
        else {
            return None;
        };
        listing
            .caller
            .into_iter()
            .chain(listing.sessions)
            .filter(|member| member.session.lineage == asker)
            .find_map(|member| {
                member
                    .session
                    .title
                    .filter(|title| !title.trim().is_empty())
            })
    }

    fn account(&mut self, id: &AccountId) -> Option<String> {
        if human_output() {
            super::super::accounts::reference::name_of(id)
        } else {
            None
        }
    }
}

pub(super) fn list(context: &ServiceRequestContext) -> Result<CommandOutput, AppError> {
    person_only(context)?;
    list_from(&mut Connection::open(context)?)
}

/// An agent may read a request of its own; the daemon refuses it any other.
pub(super) fn show(id: Uuid, context: &ServiceRequestContext) -> Result<CommandOutput, AppError> {
    show_from(id, &mut Connection::open(context)?)
}

pub(super) fn resolve(
    id: Uuid,
    revision: u64,
    approved: bool,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    person_only(context)?;
    resolve_with(id, revision, approved, &mut Connection::open(context)?)
}

fn list_from(daemon: &mut impl Daemon) -> Result<CommandOutput, AppError> {
    let mut proposals = Vec::new();
    for repository in daemon.projects().map_err(protocol_error)? {
        let mut after = None;
        loop {
            let request = Request::PendingProposals {
                repository: repository.clone(),
                after,
                limit: MAX_HISTORY_PAGE,
            };
            let Response::Proposals(page) = daemon.send(request).map_err(protocol_error)? else {
                return Err(unexpected());
            };
            let full = page.len() >= MAX_HISTORY_PAGE;
            after = page.last().map(|proposal| proposal.id);
            proposals.extend(page);
            if !full {
                break;
            }
        }
    }
    let mut human = super::super::format::table(
        ["PROPOSAL", "REVISION", "NAME", "PROJECT"],
        proposals
            .iter()
            .map(|proposal| {
                [
                    proposal.id.to_string(),
                    proposal.revision.to_string(),
                    super::super::format::visible(&proposal.name),
                    super::super::format::project_location(&proposal.repository),
                ]
            })
            .collect(),
        "No requests to schedule work",
    );
    if let Some(first) = proposals.first() {
        human.push('\n');
        human.push_str(&super::super::format::hint(&[(
            command("proposals", first.id),
            "shows what the first would run",
        )]));
    }
    Ok(CommandOutput {
        command: "automation.proposals",
        data: json!({ "proposals": proposals }),
        human,
    })
}

fn show_from(id: Uuid, daemon: &mut impl Daemon) -> Result<CommandOutput, AppError> {
    let Response::Proposal(proposal) = daemon
        .send(Request::Proposal { id })
        .map_err(protocol_error)?
    else {
        return Err(unexpected());
    };
    let asker = match &proposal.owner {
        Origin::Child { parent } => match daemon.title(*parent) {
            Some(title) => format!("“{title}” ({parent})"),
            None => format!("Chat {parent}"),
        },
        Origin::Automation { id } => format!("Automation {id}"),
        Origin::User => "You".into(),
        Origin::Browser => "The browser".into(),
    };
    let account = match &proposal.definition.agent.account {
        Some(id) => daemon.account(id).unwrap_or_else(|| id.to_string()),
        None => "Chosen as each run starts".into(),
    };
    let human = proposal_human(&proposal, &asker, &account, now_ms());
    Ok(CommandOutput {
        command: "automation.proposals",
        data: json!({ "proposal": proposal }),
        human,
    })
}

fn resolve_with(
    id: Uuid,
    revision: u64,
    approved: bool,
    daemon: &mut impl Daemon,
) -> Result<CommandOutput, AppError> {
    let proposal = match daemon.send(Request::ResolveProposal {
        id,
        revision,
        approved,
    }) {
        Ok(Response::Proposal(proposal)) => proposal,
        Ok(_) => return Err(unexpected()),
        Err(error @ ControlError::Remote { .. }) => {
            // The refusal has no code of its own for a stale revision.
            return Err(match daemon.send(Request::Proposal { id }) {
                Ok(Response::Proposal(current)) if current.revision != revision => {
                    changed(&current, revision)
                }
                _ => protocol_error(error),
            });
        }
        Err(error) => return Err(protocol_error(error)),
    };
    let name = super::super::format::visible(&proposal.definition.name);
    // An answered request keeps its first answer, which the daemon returns
    // whatever is asked for now.
    let human = match (approved, proposal.state) {
        (true, ProposalState::Approved { target, .. }) => format!(
            "Approved. “{name}” is on as automation {target}.\n{}",
            super::super::format::hint(&[(command("show", target), "shows it")])
        ),
        (false, ProposalState::Declined) => {
            format!("Declined “{name}”. Nothing was scheduled.")
        }
        (true, ProposalState::Declined) => {
            return Err(decided(
                &proposal,
                "This request was already declined, so nothing was scheduled. Its agent can ask again.".into(),
            ));
        }
        (false, ProposalState::Approved { target, .. }) => {
            return Err(decided(
                &proposal,
                format!(
                    "This request was already approved as automation {target}. See it with `{}`.",
                    command("show", target)
                ),
            ));
        }
        (_, ProposalState::Pending) => return Err(unexpected()),
    };
    Ok(CommandOutput {
        command: if approved {
            "automation.approve"
        } else {
            "automation.decline"
        },
        data: json!({ "proposal": proposal }),
        human,
    })
}

/// `cagents automation VERB ID`, as a hint names it.
fn command(verb: &str, id: Uuid) -> String {
    format!("{} automation {verb} {id}", super::super::format::program())
}

fn unexpected() -> AppError {
    AppError::new(
        "protocol",
        "The background service did not return the request to schedule work",
    )
}

fn changed(current: &Proposal, given: u64) -> AppError {
    AppError {
        kind: "automation_proposal_changed",
        message: format!(
            "This request is at revision {}, not {given}. Look at it again with `{}` before you answer.",
            current.revision,
            command("proposals", current.id)
        ),
        details: Some(json!({ "id": current.id, "current_revision": current.revision })),
    }
}

fn decided(proposal: &Proposal, message: String) -> AppError {
    AppError {
        kind: "automation_proposal_decided",
        message,
        details: Some(json!({ "proposal": proposal })),
    }
}

/// All that approving `proposal` would allow. An agent wrote most of it, so
/// what could redraw the terminal is escaped rather than printed or dropped.
fn proposal_human(proposal: &Proposal, asker: &str, account: &str, now_ms: u64) -> String {
    let definition = &proposal.definition;
    let agent = &definition.agent;
    let fact = |label: &str, value: &str| format!("{label}: {}", printable(value));
    let state = match proposal.state {
        ProposalState::Pending => "Waiting for your answer".to_owned(),
        ProposalState::Approved { target, .. } => format!("Approved as automation {target}"),
        ProposalState::Declined => "Declined".into(),
    };
    let surface = match agent.surface {
        Surface::Chat => "a chat",
        Surface::Terminal => "a terminal",
    };
    let each_run = match (definition.session_mode, definition.reuse_minutes) {
        (SessionMode::Fresh, _) => format!("Starts {surface} of its own"),
        (SessionMode::Reuse, None) => "Continues the last run".into(),
        (SessionMode::Reuse, Some(minutes)) => {
            format!("Continues the last run, unless that ended over {minutes} min ago")
        }
    };
    let place = match &agent.target.placement {
        Some(Placement::Worktree { path, .. }) => {
            format!("Worktree {}", super::super::format::location(path, None))
        }
        Some(Placement::Channel(id)) => match &proposal.channel_title {
            Some(title) => format!("Channel {title}"),
            None => format!("Channel {id}"),
        },
        None => "A new channel named after it".into(),
    };
    let place = if definition.visibility == Some(Visibility::Headless) {
        format!("{place}, once it waits for you")
    } else {
        place
    };
    let default = "The agent's default";
    let permissions = agent.permission_mode.as_deref().map_or_else(
        || default.to_owned(),
        |mode| {
            format!(
                "{} ({})",
                permission_mode::spec_label(agent.provider, mode),
                permission_mode::spec_description(agent.provider, mode)
            )
        },
    );
    let mut lines = vec![
        format!("{} · revision {} · {state}", proposal.id, proposal.revision),
        fact("Name", &definition.name),
        fact(
            "Asked by",
            &format!(
                "{asker}, {}",
                super::super::format::relative_time(proposal.created_ms, now_ms)
            ),
        ),
        fact("Runs", &when_human(&definition.when)),
        fact("Each run", &each_run),
        fact(
            "Agent",
            &format!("{}, in {surface}", agent.provider.label()),
        ),
        fact("Account", account),
        fact("Model", agent.model.as_deref().unwrap_or(default)),
        fact(
            "Reasoning effort",
            agent.reasoning_effort.as_deref().unwrap_or(default),
        ),
        fact("Permissions", &permissions),
        fact(
            "Project",
            &super::super::format::project_location(&agent.target.repository),
        ),
        fact(
            "Directory",
            &super::super::format::location(&agent.target.directory, None),
        ),
        fact("Shown in", &place),
    ];
    let mut quote = |heading: String, text: &str| {
        lines.push(heading);
        lines.extend(text.lines().map(|line| format!("  {}", printable(line))));
    };
    if let Some(precheck) = &definition.precheck {
        quote(
            format!(
                "Command to run first (up to {} seconds):",
                precheck.timeout_seconds
            ),
            &precheck.command,
        );
    }
    quote("Instructions:".into(), &definition.prompt);
    if proposal.state.is_pending() {
        let answer = |verb: &str| {
            format!(
                "{} --revision {}",
                command(verb, proposal.id),
                proposal.revision
            )
        };
        lines.push(super::super::budget::hint(
            &[
                (answer("approve"), "schedules it"),
                (answer("decline"), "refuses it"),
            ],
            super::super::budget::line_width(),
        ));
    }
    lines.join("\n")
}

/// What starts the runs, a schedule with the timezone it is read in.
fn when_human(when: &When) -> String {
    match when {
        When::Schedule(schedule) => {
            let pattern = &schedule.pattern;
            let phrase = pattern.phrase().unwrap_or_else(|| {
                pattern.expression().map_or_else(
                    |_| "Invalid schedule".into(),
                    |expression| format!("Cron {expression}"),
                )
            });
            format!("{phrase} ({})", schedule.timezone)
        }
        event => {
            let summary = event.event_summary().unwrap_or_default();
            match event.at_once() {
                1 => summary.into(),
                runs => format!("{summary}, up to {runs} at once"),
            }
        }
    }
}

#[cfg(test)]
mod tests;
