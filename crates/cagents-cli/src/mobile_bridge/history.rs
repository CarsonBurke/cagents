//! Conversations the computer's providers keep, for the phone
//! ([`api::Feature::History`]): finding one, and going on with it.
//!
//! The daemon reads and ranks the histories
//! ([`cagents::conversation_search`]); this names what it finds as the phone
//! knows it. Only conversations that ran in a project open on the computer are
//! found, since those are what the phone may start work in, and none is named
//! by a path: `id` is the account and the provider's own ID, looked up again
//! when the person goes on with it.
//!
//! A conversation is gone on with where it already is, when a pane or agent
//! has it: the phone opens that session, reopening it first if its provider
//! stopped. Any other starts an agent with the person's next message.

use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use cagents_mobile_api as api;

use cagents::{
    account::AccountId,
    agent::Provider,
    agent_execution::{
        Accepted, Authority, Destination, HostedSession, Operation, Placement, Reply, Saved, Spec,
        State, Submit, Surface, Target,
    },
    control::ControlClient,
    conversation_search::{Found, Hit, Place, Search, Unsearched},
    device_service,
    model::{CardKind, ProjectKind, TerminalId},
    workspace_model::{self, ModelProject, WorkspaceModel, views::Scope},
};

use super::{
    translate,
    work::{self, Done, bad_request, different_start, error, not_done, not_found, unsure},
};

/// Conversations one answer holds.
const PAGE: usize = 30;
/// The longest query, in bytes.
const MAX_QUERY_BYTES: usize = 1_000;
/// How long going on with a conversation looks for it, which on a computer
/// that hasn't read its histories since it started takes a few searches.
const LOOK_FOR: Duration = Duration::from_secs(60);
/// How long an agent that goes on with one has to start or fail before the
/// phone is told that it was accepted.
const STARTS_WITHIN: Duration = Duration::from_secs(15);
const STARTED_YET: Duration = Duration::from_millis(200);
/// What can't be done from the phone: a terminal's agent goes on in it.
const ENDED_TERMINAL: &str =
    "It's in a terminal on the computer whose agent has stopped. Go on with it there.";

/// A search whose parameters have been checked on their own.
#[derive(Debug)]
pub struct Query {
    text: String,
    project: Option<String>,
    from: usize,
}

impl Query {
    pub fn of(text: String, project: Option<String>, from: u32) -> Result<Self, api::Error> {
        if text.len() > MAX_QUERY_BYTES {
            return Err(bad_request("Search for fewer words."));
        }
        Ok(Self {
            text,
            project,
            from: from as usize,
        })
    }
}

/// A conversation the phone goes on with, and the message it goes on with.
#[derive(Debug)]
pub struct Resume {
    account: AccountId,
    conversation: String,
    prompt: String,
    idempotency_key: String,
}

impl Resume {
    pub fn of(id: &str, prompt: String, idempotency_key: String) -> Result<Self, api::Error> {
        let (account, conversation) = id
            .split_once(':')
            .and_then(|(account, conversation)| Some((account.parse().ok()?, conversation)))
            .filter(|(_, conversation): &(AccountId, _)| !conversation.is_empty())
            .ok_or_else(|| bad_request("Name the chat by the ID it was listed with."))?;
        if uuid::Uuid::parse_str(&idempotency_key).is_err() {
            return Err(bad_request(
                "Go on with the chat with a UUID as its idempotency key.",
            ));
        }
        if prompt.trim().is_empty() {
            return Err(bad_request("Write a message to go on with."));
        }
        Ok(Self {
            account,
            conversation: conversation.to_owned(),
            prompt,
            idempotency_key,
        })
    }
}

/// A directory of an open project that conversations run in.
struct Checkout {
    root: PathBuf,
    /// The project's repository, and what the person calls the project.
    repository: PathBuf,
    project: String,
    /// The name the phone sees it under, when it isn't the main checkout.
    worktree: Option<String>,
}

/// The checkouts of the open projects, or of the one the phone names.
fn checkouts(model: &WorkspaceModel, project: Option<&str>) -> Result<Vec<Checkout>, api::Error> {
    let projects = match project {
        Some(id) => vec![work::open_project(model, id)?],
        None => model
            .projects
            .iter()
            .filter(|project| !model.closed_projects.contains(&project.repository))
            .collect(),
    };
    Ok(projects
        .into_iter()
        .flat_map(|project| {
            let checkout = |root, worktree| Checkout {
                root,
                repository: project.repository.clone(),
                project: project.name.clone(),
                worktree,
            };
            work::main_checkout(project)
                .map(|root| checkout(root, None))
                .into_iter()
                .chain(
                    work::worktrees(project)
                        .into_iter()
                        .map(|(name, root)| checkout(root, Some(name))),
                )
                .collect::<Vec<_>>()
        })
        .collect())
}

/// The checkouts of every other project the computer knows: the closed ones,
/// and the open ones the phone didn't ask for. One can sit inside a checkout
/// that is searched, and what ran in it isn't the surrounding project's.
fn elsewhere(model: &WorkspaceModel, searched: &[Checkout]) -> Vec<PathBuf> {
    let closed = model.closed_projects.iter().map(|repository| {
        // Closing a project forgets its kind.
        let git = repository.ends_with(".git")
            || repository.join("HEAD").is_file()
            || cagents::project_location::own_git_directory(repository).is_some();
        ModelProject {
            repository: repository.clone(),
            name: String::new(),
            kind: if git {
                ProjectKind::Git
            } else {
                ProjectKind::Folder
            },
            ordinal: 0,
        }
    });
    let open = model.projects.iter().filter(|project| {
        !model.closed_projects.contains(&project.repository)
            && !searched
                .iter()
                .any(|checkout| checkout.repository == project.repository)
    });
    closed
        .chain(open.cloned())
        .flat_map(|project| {
            let linked = work::worktrees(&project).into_iter().map(|(_, root)| root);
            work::main_checkout(&project)
                .into_iter()
                .chain(linked)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The session a conversation is open in, running or not.
struct Open {
    session: TerminalId,
    /// It is a provider's own CLI in a terminal, which the phone can show
    /// while it runs but not start again.
    terminal: bool,
    /// The name of the project it is open in, when the person closed that
    /// one: the phone doesn't list it, and the daemon starts no second agent
    /// on a conversation that is open.
    closed_project: Option<String>,
}

impl Open {
    /// Why the phone can't go on with it, once its session has stopped.
    fn unavailable(&self) -> Option<String> {
        match &self.closed_project {
            Some(project) => Some(format!(
                "It's open in {project}, a project that is closed on the computer. Open {project} \
                 there to go on with it."
            )),
            None => self.terminal.then(|| ENDED_TERMINAL.into()),
        }
    }
}

/// The project `scope` belongs to, unless its channel is gone.
fn project_of<'a>(model: &'a WorkspaceModel, scope: &'a Scope) -> Option<&'a Path> {
    match scope {
        Scope::Channel(channel) => model.channel(*channel).map(|channel| &*channel.repository),
        Scope::Worktree { repository, .. } => Some(repository),
    }
}

/// The name of the project at `repository`, when the person closed it.
fn closed_project(model: &WorkspaceModel, repository: &Path) -> Option<String> {
    if !model
        .closed_projects
        .iter()
        .any(|closed| closed == repository)
    {
        return None;
    }
    // Closing a project can forget its name, which its folder gave it.
    let named = model
        .projects
        .iter()
        .find(|project| project.repository == repository)
        .map(|project| project.name.clone());
    Some(named.unwrap_or_else(|| {
        let folder = workspace_model::primary_checkout(repository);
        folder
            .file_name()
            .unwrap_or(folder.as_os_str())
            .to_string_lossy()
            .into_owned()
    }))
}

/// The sessions panes and agents have conversations open in, by provider and
/// the provider's ID. One the phone can open comes before one in a closed
/// project.
fn open_sessions(model: &WorkspaceModel) -> HashMap<(Provider, String), Open> {
    let panes = model.views.iter().flat_map(|view| {
        let closed =
            project_of(model, &view.scope).and_then(|project| closed_project(model, project));
        view.panes
            .iter()
            .map(move |pane| (pane.kind.clone(), closed.clone()))
    });
    let agents = model
        .agents
        .iter()
        .filter(|agent| !agent.closed)
        .filter_map(|agent| {
            let kind = match agent.session.clone()? {
                HostedSession::Chat(session) => CardKind::Chat(session),
                HostedSession::Terminal(session) => CardKind::Terminal(session),
            };
            // Closing a project takes its channels and panes with it, and
            // leaves an agent only the project it was started for.
            let project =
                project_of(model, &agent.placement).unwrap_or(&agent.spec.target.repository);
            Some((kind, closed_project(model, project)))
        });
    let mut open = HashMap::new();
    for (kind, closed_project) in panes.chain(agents) {
        let (session, terminal) = match &kind {
            CardKind::Chat(session) => (session.id, false),
            CardKind::Terminal(session) => (session.id, true),
            _ => continue,
        };
        let Some(conversation) = kind.conversation() else {
            continue;
        };
        let found = Open {
            session,
            terminal,
            closed_project,
        };
        match open.entry(conversation) {
            Entry::Vacant(entry) => {
                entry.insert(found);
            }
            Entry::Occupied(mut entry)
                if entry.get().closed_project.is_some() && found.closed_project.is_none() =>
            {
                entry.insert(found);
            }
            Entry::Occupied(_) => {}
        }
    }
    open
}

/// Asks the daemon to search its histories.
fn ask(control: &mut ControlClient, search: &Search) -> Result<Found, api::Error> {
    let unread = |detail: &dyn std::fmt::Display| {
        error(
            api::ErrorCode::Unavailable,
            &format!("Couldn't search the computer's chats: {detail}"),
        )
    };
    let request = search.request().map_err(|error| unread(&error))?;
    match control
        .device_operation(device_service::Operation::ConversationHistory(request))
        .map_err(not_done)?
    {
        device_service::Reply::ConversationHistory(reply) => {
            Found::of_reply(&reply).map_err(|error| unread(&error))
        }
        _ => Err(unread(&"it answered something else")),
    }
}

fn places(checkouts: &[Checkout]) -> Vec<Place> {
    checkouts
        .iter()
        .map(|checkout| Place {
            root: checkout.root.clone(),
            name: match &checkout.worktree {
                Some(worktree) => format!("{} {worktree}", checkout.project),
                None => checkout.project.clone(),
            },
        })
        .collect()
}

/// The conversations `query` finds, best match first, and otherwise the
/// newest.
pub fn search(control: &mut ControlClient, query: Query) -> Result<Done, api::Error> {
    let model = work::read_model(control)?;
    let checkouts = checkouts(&model, query.project.as_deref())?;
    let found = ask(
        control,
        &Search {
            query: query.text,
            places: places(&checkouts),
            elsewhere: elsewhere(&model, &checkouts),
            placed_only: true,
            exact: None,
            from: query.from,
            limit: PAGE,
        },
    )?;
    let open = open_sessions(&model);
    Ok(Done::Saved(api::SavedConversations {
        more: query.from.saturating_add(found.hits.len()) < found.matched,
        reading: found.reading,
        unsearched: found.unsearched.map(unsearched),
        conversations: found
            .hits
            .into_iter()
            .filter_map(|hit| {
                let checkout = checkouts.get(hit.place?)?;
                let open = open.get(&(hit.provider, hit.conversation.clone()));
                Some(conversation(hit, checkout, open))
            })
            .collect(),
    }))
}

fn unsearched(why: Unsearched) -> api::Unsearched {
    match why {
        Unsearched::Reading => api::Unsearched::Reading,
        Unsearched::Latest => api::Unsearched::Latest,
        Unsearched::Partly => api::Unsearched::Partly,
        Unsearched::Failed => api::Unsearched::Failed,
        Unsearched::Unknown => api::Unsearched::Unknown,
    }
}

/// Where agents and cagents keep a project's worktrees within a checkout.
const WORKTREES: [&str; 2] = [".worktrees", ".claude/worktrees"];

/// The worktree of the checkout at `root` that `directory` was in, by its
/// folder. Once removed it is no place of its own, and what ran in it is
/// found in the checkout that held it.
fn removed_worktree(root: &Path, directory: &Path) -> Option<String> {
    WORKTREES.iter().find_map(|kept| {
        let within = directory.strip_prefix(root.join(kept)).ok()?;
        let name = within.components().next()?;
        Some(name.as_os_str().to_string_lossy().into_owned())
    })
}

fn conversation(hit: Hit, checkout: &Checkout, open: Option<&Open>) -> api::SavedConversation {
    let removed = hit
        .directory_gone
        .then(|| removed_worktree(&checkout.root, &hit.directory))
        .flatten();
    api::SavedConversation {
        id: format!("{}:{}", hit.account, hit.conversation),
        provider: translate::provider_id(hit.provider).into(),
        provider_label: hit.provider.label().into(),
        unavailable: match open {
            Some(open) => open.unavailable(),
            None => unavailable(&hit),
        },
        title: hit.title,
        project: checkout.project.clone(),
        project_id: translate::path_text(&checkout.repository),
        worktree: removed.or_else(|| checkout.worktree.clone()),
        branch: hit.branch,
        updated_at: u64::try_from(hit.updated_at_unix_ms).unwrap_or_default(),
        messages: hit.messages,
        model: hit.model.as_deref().map(cagents::usage::model_name),
        last_prompt: hit.last_prompt,
        last_reply: hit.last_reply,
        passage: hit.passage,
        // One in a closed project isn't the phone's to open.
        session: open
            .filter(|open| open.closed_project.is_none())
            .map(|open| open.session.to_string()),
    }
}

/// Why a conversation nothing has open can't go on.
fn unavailable(hit: &Hit) -> Option<String> {
    if hit.directory_gone {
        Some("Its folder no longer exists. Restore the folder to resume it.".into())
    } else if !hit.provider.has_native_chat() {
        Some(format!(
            "{} chats go on only in its own app.",
            hit.provider.label()
        ))
    } else {
        None
    }
}

/// Reopens the conversation `session` has, if its provider stopped, and says
/// which session runs it now.
pub fn reopen(control: &mut ControlClient, session: TerminalId) -> Result<Done, api::Error> {
    let model = work::read_model(control)?;
    let open = open_sessions(&model)
        .into_values()
        .find(|open| open.session == session && open.closed_project.is_none())
        .ok_or_else(|| {
            not_found("That chat is no longer open on the computer; search for it again.")
        })?;
    if open.terminal {
        return Err(bad_request(ENDED_TERMINAL));
    }
    match control.agent(Authority::default(), Operation::Resume(session.to_string())) {
        Ok(Reply::Resumed(resumed)) => Ok(Done::Reopened(resumed.session)),
        Ok(_) => Err(error(
            api::ErrorCode::OutcomeUnknown,
            "The computer may or may not have reopened the chat. Try again to find out.",
        )),
        Err(error) => Err(unsure(
            error,
            "The computer may or may not have reopened the chat",
        )),
    }
}

/// What the phone's key started already, when its answer was lost. Asked
/// before the conversation is looked for: by now its catalog may call it
/// something else, or not list it at all, and neither says whether it started.
fn earlier(control: &mut ControlClient, resume: &Resume) -> Result<Option<Accepted>, api::Error> {
    let Some(earlier) = work::earlier(control, &resume.idempotency_key)? else {
        return Ok(None);
    };
    let same = earlier.request.prompt == resume.prompt
        && matches!(
            &earlier.request.destination,
            Destination::Saved(spec, saved)
                if spec.account.as_ref() == Some(&resume.account)
                    && saved.conversation == resume.conversation
        );
    if same {
        Ok(Some(earlier.accepted))
    } else {
        Err(different_start())
    }
}

/// Waits for an accepted agent to have a session to show, or says why it got
/// none: the daemon starts it only after it accepts it, and one that failed
/// is listed nowhere on the phone.
fn follow(control: &mut ControlClient, accepted: Accepted) -> Result<Done, api::Error> {
    let until = Instant::now() + STARTS_WITHIN;
    let Accepted {
        mut agent, mut run, ..
    } = accepted;
    while agent.session.is_none() {
        match run.state {
            State::Failed | State::Cancelled | State::Interrupted => {
                let reason = run
                    .result
                    .diagnostic
                    .unwrap_or_else(|| "the computer didn't say why".into());
                return Err(error(
                    api::ErrorCode::StartFailed,
                    &format!("The agent couldn't start: {reason}"),
                ));
            }
            _ if Instant::now() >= until => break,
            _ => thread::sleep(STARTED_YET),
        }
        match control.agent(Authority::default(), Operation::Run(run.id)) {
            Ok(Reply::Status {
                agent: now,
                run: is,
            }) => (agent, run) = (now, is),
            // It was accepted, whatever became of it.
            _ => break,
        }
    }
    Ok(Done::started(&agent))
}

/// Starts an agent that goes on with a conversation nothing has open.
pub fn resume(control: &mut ControlClient, resume: Resume) -> Result<Done, api::Error> {
    if let Some(accepted) = earlier(control, &resume)? {
        return follow(control, accepted);
    }
    let model = work::read_model(control)?;
    let checkouts = checkouts(&model, None)?;
    let search = Search {
        places: places(&checkouts),
        elsewhere: elsewhere(&model, &checkouts),
        placed_only: true,
        exact: Some((resume.account.clone(), resume.conversation.clone())),
        limit: 1,
        ..Default::default()
    };
    let until = Instant::now() + LOOK_FOR;
    let hit = loop {
        let found = ask(control, &search)?;
        match found.hits.into_iter().next() {
            Some(hit) => break hit,
            None if !found.reading => {
                return Err(not_found(
                    "That chat is no longer in an open project's history.",
                ));
            }
            None if Instant::now() >= until => {
                return Err(error(
                    api::ErrorCode::Unavailable,
                    "The computer is still reading its chats; try again shortly.",
                ));
            }
            None => {}
        }
    };
    let checkout = hit
        .place
        .and_then(|place| checkouts.get(place))
        .ok_or_else(|| not_found("That chat's project isn't open on this computer."))?;
    let open_elsewhere = open_sessions(&model)
        .remove(&(hit.provider, hit.conversation.clone()))
        .filter(|open| open.closed_project.is_some())
        .and_then(|open| open.unavailable());
    if let Some(reason) = open_elsewhere.or_else(|| unavailable(&hit)) {
        return Err(bad_request(&reason));
    }
    let submit = Submit {
        name: None,
        destination: Destination::Saved(
            Spec {
                provider: hit.provider,
                account: Some(hit.account),
                target: Target {
                    repository: checkout.repository.clone(),
                    directory: hit.directory,
                    // In the main checkout it gets a channel of its own, as
                    // any new agent there does.
                    placement: checkout.worktree.is_some().then(|| Placement::Worktree {
                        repository: checkout.repository.clone(),
                        path: checkout.root.clone(),
                    }),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            Saved {
                conversation: hit.conversation,
                transcript: hit.transcript,
                title: Some(hit.title).filter(|title| !title.trim().is_empty()),
            },
        ),
        prompt: resume.prompt,
        idempotency_key: resume.idempotency_key,
    };
    submit
        .validate_client()
        .map_err(|message| bad_request(&message))?;
    let accepted = work::accept(control, submit)?;
    follow(control, accepted)
}
