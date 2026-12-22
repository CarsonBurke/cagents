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
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use cagents_mobile_api as api;

use cagents::{
    account::AccountId,
    agent::Provider,
    agent_execution::{
        Authority, Destination, HostedSession, Operation, Placement, Reply, Saved, Spec, Submit,
        Surface, Target,
    },
    control::ControlClient,
    conversation_search::{Found, Hit, Place, Search},
    device_service,
    model::{CardKind, ChannelId, TerminalId},
    workspace_model::{WorkspaceModel, views::Scope},
};

use super::{
    translate,
    work::{self, Done, bad_request, error, not_done, not_found, unsure},
};

/// Conversations one answer holds.
const PAGE: usize = 30;
/// The longest query, in bytes.
const MAX_QUERY_BYTES: usize = 1_000;
/// How long going on with a conversation looks for it, which on a computer
/// that hasn't read its histories since it started takes a few searches.
const LOOK_FOR: Duration = Duration::from_secs(60);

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
            .ok_or_else(|| bad_request("Name the conversation by the ID it was listed with."))?;
        if uuid::Uuid::parse_str(&idempotency_key).is_err() {
            return Err(bad_request(
                "Go on with the conversation with a UUID as its idempotency key.",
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

/// The sessions panes and agents of the open projects have conversations
/// open in, by provider and the provider's ID.
fn open_sessions(model: &WorkspaceModel) -> HashMap<(Provider, &str), TerminalId> {
    let project_open = |repository| !model.closed_projects.contains(repository);
    let channel_open = |id: ChannelId| {
        model
            .channel(id)
            .is_some_and(|channel| project_open(&channel.repository))
    };
    let panes = model
        .views
        .iter()
        .filter(|view| match &view.scope {
            Scope::Channel(channel) => channel_open(*channel),
            Scope::Worktree { repository, .. } => project_open(repository),
        })
        .flat_map(|view| &view.panes)
        .filter_map(|pane| match &pane.kind {
            CardKind::Chat(session) => Some(session),
            _ => None,
        });
    let agents = model
        .agents
        .iter()
        .filter(|agent| !agent.closed)
        .filter_map(|agent| match &agent.session {
            Some(HostedSession::Chat(session)) => Some(session),
            _ => None,
        });
    let mut open = HashMap::new();
    for session in panes.chain(agents) {
        if let Some(conversation) = session.launch.session_id.as_deref() {
            open.entry((session.launch.provider, conversation))
                .or_insert(session.id);
        }
    }
    open
}

/// Asks the daemon to search its histories.
fn ask(control: &mut ControlClient, search: &Search) -> Result<Found, api::Error> {
    let unread = |detail: &dyn std::fmt::Display| {
        error(
            api::ErrorCode::Unavailable,
            &format!("Couldn't search the computer's conversations: {detail}"),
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
        conversations: found
            .hits
            .into_iter()
            .filter_map(|hit| {
                let checkout = checkouts.get(hit.place?)?;
                let session = open
                    .get(&(hit.provider, hit.conversation.as_str()))
                    .copied();
                Some(conversation(hit, checkout, session))
            })
            .collect(),
    }))
}

fn conversation(
    hit: Hit,
    checkout: &Checkout,
    session: Option<TerminalId>,
) -> api::SavedConversation {
    api::SavedConversation {
        id: format!("{}:{}", hit.account, hit.conversation),
        provider: translate::provider_id(hit.provider).into(),
        provider_label: hit.provider.label().into(),
        unavailable: session.is_none().then(|| unavailable(&hit)).flatten(),
        title: hit.title,
        project: checkout.project.clone(),
        project_id: translate::path_text(&checkout.repository),
        worktree: checkout.worktree.clone(),
        branch: hit.branch,
        updated_at: u64::try_from(hit.updated_at_unix_ms).unwrap_or_default(),
        messages: hit.messages,
        last_prompt: hit.last_prompt,
        last_reply: hit.last_reply,
        passage: hit.passage,
        session: session.map(|session| session.to_string()),
    }
}

/// Why a conversation nothing has open can't go on.
fn unavailable(hit: &Hit) -> Option<String> {
    if hit.directory_gone {
        Some("The folder it worked in is no longer on the computer.".into())
    } else if !hit.provider.has_native_chat() {
        Some(format!(
            "{} conversations go on only in its own app.",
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
    if !open_sessions(&model).values().any(|open| *open == session) {
        return Err(not_found(
            "That conversation is no longer open on the computer; search for it again.",
        ));
    }
    match control.agent(Authority::default(), Operation::Resume(session.to_string())) {
        Ok(Reply::Resumed(resumed)) => Ok(Done::Reopened(resumed.session)),
        Ok(_) => Err(error(
            api::ErrorCode::OutcomeUnknown,
            "The computer may or may not have reopened the conversation. Try again to find out.",
        )),
        Err(error) => Err(unsure(
            error,
            "The computer may or may not have reopened the conversation",
        )),
    }
}

/// Starts an agent that goes on with a conversation nothing has open.
pub fn resume(control: &mut ControlClient, resume: Resume) -> Result<Done, api::Error> {
    let model = work::read_model(control)?;
    let checkouts = checkouts(&model, None)?;
    let search = Search {
        places: places(&checkouts),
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
                    "That conversation is no longer in an open project's history.",
                ));
            }
            None if Instant::now() >= until => {
                return Err(error(
                    api::ErrorCode::Unavailable,
                    "The computer is still reading its conversations; try again shortly.",
                ));
            }
            None => {}
        }
    };
    let checkout = hit
        .place
        .and_then(|place| checkouts.get(place))
        .ok_or_else(|| not_found("That conversation's project isn't open on this computer."))?;
    if let Some(reason) = unavailable(&hit) {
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
    work::start(control, submit)
}
