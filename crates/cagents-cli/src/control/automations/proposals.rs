//! What agents have asked to schedule, for the person to read and answer.
use super::facts::Facts;
use super::*;
use cagents::{
    account::AccountId,
    agent_execution::{Lineage, Operation, Origin, Placement, Reply, directory::Scope as Sessions},
    automations::{
        MAX_HISTORY_PAGE, Proposal, ProposalState, ProposedChange,
        difference::{Names, differences},
    },
    hidden_text::{NOTE, reveal_line},
};
use std::cell::Cell;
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
    list_from(&mut Connection::open(context)?)
}

/// An agent may read a request of its own; the daemon refuses it any other.
pub(super) fn show(id: Uuid, context: &ServiceRequestContext) -> Result<CommandOutput, AppError> {
    let by_agent = human_output() && context.hosted_agent();
    let width = super::super::budget::line_width();
    show_from(id, by_agent, width, &mut Connection::open(context)?)
}

pub(super) fn resolve(
    id: Uuid,
    revision: u64,
    approved: bool,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    resolve_with(id, revision, approved, &mut Connection::open(context)?)
}

/// The folders that bots of no project have to themselves, whose requests
/// belong to no project either.
fn own_folders(daemon: &mut impl Daemon) -> Result<Vec<PathBuf>, AppError> {
    let mut folders = Vec::new();
    let mut after = None;
    loop {
        let request = Request::List {
            after,
            limit: MAX_HISTORY_PAGE,
        };
        let Response::Listed(page) = daemon.send(request).map_err(protocol_error)? else {
            return Err(unexpected());
        };
        let full = page.len() >= MAX_HISTORY_PAGE;
        after = page.last().map(|bot| bot.id);
        folders.extend(
            page.into_iter()
                .filter(|bot| bot.project_agnostic)
                .map(|bot| bot.directory),
        );
        if !full {
            return Ok(folders);
        }
    }
}

fn list_from(daemon: &mut impl Daemon) -> Result<CommandOutput, AppError> {
    let mut proposals = Vec::new();
    let mut places = daemon.projects().map_err(protocol_error)?;
    places.extend(own_folders(daemon)?);
    let mut seen = std::collections::HashSet::new();
    places.retain(|place| seen.insert(place.clone()));
    for repository in places {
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
    let written_out = Cell::new(false);
    let mut human = super::super::format::table(
        ["PROPOSAL", "REVISION", "NAME", "PROJECT"],
        proposals
            .iter()
            .map(|proposal| {
                [
                    proposal.id.to_string(),
                    proposal.revision.to_string(),
                    one_line(&proposal.name, &written_out),
                    one_line(
                        &super::super::format::project_location(&proposal.repository),
                        &written_out,
                    ),
                ]
            })
            .collect(),
        "No agent waits for your answer about a bot",
    );
    if written_out.get() {
        human.push('\n');
        human.push_str(NOTE);
    }
    if let Some(first) = proposals.first() {
        human.push('\n');
        human.push_str(&super::super::format::hint(&[(
            command("proposals", first.id),
            "shows what the first asks for",
        )]));
    }
    Ok(CommandOutput {
        command: "automation.proposals",
        data: json!({ "proposals": proposals }),
        human,
    })
}

fn show_from(
    id: Uuid,
    by_agent: bool,
    width: usize,
    daemon: &mut impl Daemon,
) -> Result<CommandOutput, AppError> {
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
        None => "Auto".into(),
    };
    let mut called = |id: &Option<AccountId>| {
        id.as_ref()
            .and_then(|id| Some((id.clone(), daemon.account(id)?)))
    };
    let accounts: Vec<_> = [
        proposal
            .changes
            .as_ref()
            .and_then(|change| called(&change.saved.agent.account)),
        called(&proposal.definition.agent.account),
    ]
    .into_iter()
    .flatten()
    .collect();
    let human = proposal_human(
        &proposal,
        &asker,
        &account,
        &accounts,
        &View {
            by_agent,
            now_ms: now_ms(),
            width,
        },
    );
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
    let written_out = Cell::new(false);
    let name = one_line(&proposal.definition.name, &written_out);
    let note = if written_out.get() {
        format!("\n{NOTE}")
    } else {
        String::new()
    };
    let changes = proposal.changes.is_some();
    // An answered request keeps its first answer, which the daemon returns
    // whatever is asked for now.
    let human = match (approved, proposal.state) {
        (true, ProposalState::Approved { target, .. }) => format!(
            "{}{note}\n{}",
            if changes {
                format!("Approved. Bot {target}, “{name}”, was changed.")
            } else {
                format!("Approved “{name}” as automation {target}.")
            },
            super::super::format::hint(&[(command("show", target), "shows it")])
        ),
        (false, ProposalState::Declined) if changes => {
            format!("Declined. “{name}” stays as it is.{note}")
        }
        (false, ProposalState::Declined) => {
            format!("Declined “{name}”. Nothing was scheduled.{note}")
        }
        (true, ProposalState::Declined) => {
            return Err(decided(
                &proposal,
                format!(
                    "This request was already declined, so {}. Its agent can ask again.",
                    if changes {
                        "the bot stays as it was"
                    } else {
                        "nothing was scheduled"
                    }
                ),
            ));
        }
        (false, ProposalState::Approved { target, .. }) => {
            return Err(decided(
                &proposal,
                format!(
                    "This request was already approved{} {target}. See it with `{}`.",
                    if changes {
                        ", which changed bot"
                    } else {
                        " as automation"
                    },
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
        "The background service did not return the request",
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

/// `text` an agent wrote, as one line that can't redraw the terminal or pass
/// for the next. Sets `written_out` where something in it had to be.
fn one_line(text: &str, written_out: &Cell<bool>) -> String {
    let shown = reveal_line(text);
    written_out.set(written_out.get() || shown.is_some());
    shown.unwrap_or_else(|| text.to_owned())
}

/// Who reads a request, when, and how many columns they have.
struct View {
    by_agent: bool,
    now_ms: u64,
    width: usize,
}

/// All that approving `proposal` would allow.
fn proposal_human(
    proposal: &Proposal,
    asker: &str,
    account: &str,
    accounts: &[(AccountId, String)],
    view: &View,
) -> String {
    let definition = &proposal.definition;
    let agent = &definition.agent;
    let state = match proposal.state {
        ProposalState::Pending if view.by_agent => "Waiting for the user's answer".to_owned(),
        ProposalState::Pending => "Waiting for your answer".into(),
        ProposalState::Approved { .. } if proposal.changes.is_some() => "Approved".into(),
        ProposalState::Approved { target, .. } => format!("Approved as automation {target}"),
        ProposalState::Declined => "Declined".into(),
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
    let mut facts = Facts::new(
        format!("{} · revision {} · {state}", proposal.id, proposal.revision),
        view.width,
    );
    let shown_name = proposal
        .changes
        .as_ref()
        .map_or(definition.name.as_str(), |change| {
            change.saved.name.as_str()
        });
    facts.fact("Name", shown_name);
    facts.fact(
        "Asked by",
        &format!(
            "{asker}, {}",
            super::super::format::relative_time(proposal.created_ms, view.now_ms)
        ),
    );
    if let Some(change) = &proposal.changes {
        changes(&mut facts, proposal, change, accounts, account, &place);
    } else {
        facts.starts(definition);
        facts.agent(agent);
        facts.fact("Account", account);
        facts.settings(agent);
        facts.fact(
            "Project",
            &super::super::format::project_location(&agent.target.repository),
        );
        facts.fact(
            "Directory",
            &super::super::format::location(&agent.target.directory, None),
        );
        facts.fact("Shown in", &place);
        facts.runs(definition);
    }
    if proposal.state.is_pending() && !view.by_agent {
        let answer = |verb: &str| {
            format!(
                "{} --revision {}",
                command(verb, proposal.id),
                proposal.revision
            )
        };
        facts.say(super::super::budget::hint(
            &[
                (
                    answer("approve"),
                    match &proposal.changes {
                        Some(change) if change.turns_on => "makes the change and turns it on",
                        Some(change) if change.turns_off => "turns it off",
                        Some(_) => "makes the change",
                        None => "schedules it",
                    },
                ),
                (answer("decline"), "declines it"),
            ],
            view.width,
        ));
    }
    facts.finish()
}

/// What approving `proposal` would change about a saved bot, what it may do
/// always among it.
fn changes(
    facts: &mut Facts,
    proposal: &Proposal,
    change: &ProposedChange,
    accounts: &[(AccountId, String)],
    account: &str,
    place: &str,
) {
    let definition = &proposal.definition;
    facts.fact(
        "Changes",
        &format!("bot {} at revision {}", change.automation, change.revision),
    );
    if !change.because.is_empty() {
        facts.fact("Needs you", &change.because);
    }
    if change.turns_on {
        facts.fact("Turns it on", "yes");
    }
    if change.turns_off {
        facts.fact("Turns it off", "yes");
    }
    let differences = differences(
        &change.saved,
        definition,
        &Names {
            account: &|id| {
                let named = accounts.iter().find(|(named, _)| named == id);
                named.map(|(_, name)| name.clone())
            },
            channel: &|id| {
                proposal
                    .channel_title
                    .clone()
                    .filter(|_| definition.agent.target.channel() == Some(id))
            },
            path: &|path| super::super::format::location(path, None),
            when: &super::facts::when_human,
        },
    );
    let (agent, was) = (&definition.agent, &change.saved.agent);
    if !change.turns_on
        && (agent.provider, &agent.permission_mode) == (was.provider, &was.permission_mode)
    {
        facts.permissions(agent);
    }
    for difference in &differences {
        facts.change(difference);
    }
    if change.turns_on {
        // Approving a turn-on enables the whole bot, so show every trigger,
        // command, precheck, folder, and prompt that will run (matching the GUI).
        facts.starts(definition);
        facts.agent(agent);
        facts.fact("Account", account);
        facts.settings(agent);
        facts.fact(
            "Project",
            &super::super::format::project_location(&agent.target.repository),
        );
        facts.fact(
            "Directory",
            &super::super::format::location(&agent.target.directory, None),
        );
        facts.fact("Shown in", place);
        facts.runs(definition);
    }
}

#[cfg(test)]
mod tests;
