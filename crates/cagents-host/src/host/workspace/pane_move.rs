//! Moves one pane into a channel of any open project for a person or an
//! agent. The pane keeps working in its own checkout: only where it is shown
//! changes, so the conversation, its provider and its working directory stay.
//!
//! The shared model owns placement, and every window applies a committed
//! transfer as it applies another window's: the card keeps its conversation,
//! terminal and unsent draft. So this commits the same `Transfer` a window's
//! own move sends, after the authority checks an agent's connection needs,
//! and makes the destination channel first when the caller names a new one.
//!
//! A live conversation can outlive every pane that showed it, as when its
//! channel is deleted or a window's stop is refused. Naming its session
//! gives it a new pane in the destination instead: the same conversation,
//! with no provider started or replayed. So does naming a live terminal, such
//! as one `cagents terminal spawn` started, which each window otherwise shows
//! in a pane of its own.
use super::{
    super::agent_execution::terminals, Registry, edit_then_guarded, snapshot, unavailable, writer,
};
use crate::{
    host::state::{ClientId, SharedHost},
    model::{CardId, CardKind, ChannelId, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    workspace_model::{
        ChannelIncarnation, ModelChannel, ModelEdit, PaneDestination, PaneMove, WorkspaceModel,
        views::{Change, Pane, Scope, View},
    },
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

/// Conflicting edits a move re-reads and re-authorizes before it gives up.
pub(super) const ATTEMPTS: usize = 3;

#[cfg(test)]
thread_local! {
    static BEFORE_TRANSFER: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `hook` on this thread before each transfer a move commits, as a
/// window's edit arriving between the read and the transfer would; `None`
/// removes it.
#[cfg(test)]
pub(in crate::host) fn before_transfer(hook: Option<Box<dyn FnMut()>>) {
    BEFORE_TRANSFER.with(|slot| *slot.borrow_mut() = hook);
}

/// The metadata this request created and the view revision it may retire.
struct Made {
    registry: uuid::Uuid,
    channel: ModelChannel,
    view_revision: u64,
    edited: Arc<AtomicBool>,
}

pub(in crate::host) fn move_pane(
    host: &SharedHost,
    origin: ClientId,
    pane: Option<CardId>,
    destination: PaneDestination,
    operation: uuid::Uuid,
) -> Result<PaneMove, ProtocolError> {
    let mover = terminals::mover(host, origin)?;
    writer(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .reject_detached_view_operation(operation)
        .map_err(|error| match error {
            super::EditError::ChangeRefused(reason) => refused(reason),
            error => unavailable(error.to_string()),
        })?;
    let mut made = None;
    let moved = attempt(
        host,
        origin,
        &mover,
        pane,
        &destination,
        operation,
        &mut made,
    );
    if moved.is_err()
        && let Some(made) = made
    {
        // A rename and a pane edit can each make the provisional channel
        // worth keeping. Check both in the retirement transaction.
        let _ = edit_then_guarded(
            host,
            origin,
            ModelEdit::RetireEmptyChannel {
                home: ChannelIncarnation {
                    registry: made.registry,
                    channel: made.channel.id,
                    creation_ordinal: made.channel.ordinal,
                },
                expected_view_revision: made.view_revision,
            },
            None,
            |_, db| Registry::guard_unchanged_channel(db, &made.channel, &made.edited),
            |_, _| Ok(()),
        );
    }
    moved
}

fn attempt(
    host: &SharedHost,
    origin: ClientId,
    mover: &terminals::Mover,
    pane: Option<CardId>,
    destination: &PaneDestination,
    operation: uuid::Uuid,
    made: &mut Option<Made>,
) -> Result<PaneMove, ProtocolError> {
    let requested_pane = pane;
    let mut conflicts = 0;
    let mut tried_creation = false;
    loop {
        let model = snapshot(host, None)?;
        let found = match locate(host, &model, mover, pane) {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
                continue;
            }
            result => result?,
        };
        // Authorized against this revision: a pane whose session changes
        // before the transfer commits changes the revision and is read again.
        terminals::authorize_move(host, mover, found.pane())?;
        let resumed = match &found {
            Found::Saved(_, pane, Some(session)) => {
                let mut successor = (**pane).clone();
                successor.kind = CardKind::Chat((**session).clone());
                terminals::authorize_move(host, mover, &successor)?;
                Some((*pane, session.clone()))
            }
            _ => None,
        };
        let repository = match &found {
            Found::Saved(view, ..) => project(&model, &view.scope)
                .ok_or_else(|| refused("The pane's project is no longer open, so it can't move"))?,
            Found::Unshown { repository, .. } => repository.as_path(),
        };
        let target = match destination {
            PaneDestination::Channel(id)
            | PaneDestination::NewChannel { id, .. }
            | PaneDestination::NewChannelInProject { id, .. } => *id,
        };
        let channel = match (model.channel(target), destination) {
            (Some(channel), _) => channel,
            (
                None,
                PaneDestination::NewChannel { id, title }
                | PaneDestination::NewChannelInProject { id, title, .. },
            ) if !tried_creation => {
                let project = match destination {
                    PaneDestination::NewChannelInProject { repository, .. } => {
                        open_project(&model, repository)?
                    }
                    _ => repository,
                };
                if project != repository && !found.pane().kind.moves_across_projects() {
                    return Err(refused(
                        "This pane shows its project's files, so it stays in that project's channels",
                    ));
                }
                *made = make_channel(host, origin, *id, title, project, operation)?;
                tried_creation = true;
                // Read again, so the new channel is checked as any other is.
                continue;
            }
            (
                None,
                PaneDestination::NewChannel { .. } | PaneDestination::NewChannelInProject { .. },
            ) => {
                return Err(refused(
                    "The channel made for this pane closed before the pane moved; run the move again",
                ));
            }
            (None, PaneDestination::Channel(id)) => {
                return Err(refused(format!(
                    "No open channel {id}. List the channels with `cagents channel list`, or make one with `--new TITLE` (in another project with `--project PATH`)"
                )));
            }
        };
        let to = Scope::Channel(target);
        let opened = matches!(found, Found::Unshown { .. });
        let opening = match &found.pane().kind {
            CardKind::Chat(session) if opened => Some(session.id),
            CardKind::Terminal(session) if opened => Some(session.id),
            _ => None,
        };
        // An agent moves a browser pane only while it still controls it: a
        // hand-over changes no revision, so the transaction reads it again.
        let agents_browser = match (&found.pane().kind, mover) {
            (CardKind::Browser(browser), terminals::Mover::Agent { .. }) => Some(browser.id),
            _ => None,
        };
        let (id, from, edit) = match found {
            Found::Saved(view, found, None) if view.scope == to => {
                return Ok(PaneMove {
                    pane: found.clone(),
                    from: to,
                    channel: channel.clone(),
                    created: false,
                    sequence: model.sequence,
                    opened: false,
                });
            }
            Found::Saved(view, found, _) => (
                found.id,
                view.scope.clone(),
                ModelEdit::ChangeView {
                    scope: view.scope.clone(),
                    expected_revision: view.revision,
                    operation,
                    change: Change::Transfer {
                        id: found.id,
                        destination: to.clone(),
                        before: None,
                    },
                },
            ),
            Found::Unshown { pane, home, .. } => (
                pane.id,
                home,
                ModelEdit::ChangeView {
                    scope: to.clone(),
                    expected_revision: model
                        .views
                        .iter()
                        .find(|view| view.scope == to)
                        .map_or(0, |view| view.revision),
                    operation,
                    change: Change::Insert {
                        pane: *pane,
                        before: None,
                    },
                },
            ),
        };
        #[cfg(test)]
        {
            let hook = BEFORE_TRANSFER.with(|slot| slot.borrow_mut().take());
            if let Some(mut hook) = hook {
                hook();
                BEFORE_TRANSFER.with(|slot| *slot.borrow_mut() = Some(hook));
            }
        }
        // Read with the writer still held, so the reply describes this edit
        // and no later one. Once the transfer commits the move has happened:
        // nothing after it may fail the request or remove the channel.
        let (applied, after) = match edit_then_guarded(
            host,
            origin,
            edit,
            resumed
                .as_ref()
                .map(|(pane, source)| (*pane, source.as_ref())),
            |seen, db| {
                if seen {
                    Registry::guard_detached_view_operation(db, operation)?;
                    return Ok(None);
                }
                if let Some(session) = opening {
                    Registry::guard_paneless_insert(db, session)?;
                }
                if let Some(browser) = agents_browser {
                    Registry::guard_browser_control(
                        db,
                        browser,
                        crate::browser_agent::BrowserControl::Agent,
                    )?;
                }
                let Some((pane, session)) = resumed.as_ref() else {
                    return Ok(None);
                };
                Registry::guard_resumed_chat_move(
                    db,
                    session.id,
                    id,
                    Some(pane.id) == requested_pane,
                )?;
                let CardKind::Chat(previous) = &pane.kind else {
                    unreachable!("a resumed pane was a chat");
                };
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                if !state.chats.get(&session.id).is_some_and(|record| {
                    live_chat(record) && record.current_session() == **session
                }) || state.is_live(&previous.id)
                {
                    return Err(super::EditError::RevisionConflict);
                }
                Ok(Some(state))
            },
            |registry, _| Ok(registry.model().ok()),
        ) {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
                continue;
            }
            result => result?,
        };
        let receipt = applied.receipt;
        let after = after.as_ref();
        let placed = after
            .and_then(|model| model.views.iter().find(|view| view.scope == to))
            .and_then(|view| view.panes.iter().find(|pane| pane.id == id));
        let pane = match placed {
            Some(pane) => pane.clone(),
            // The registry adds no second pane for a conversation a saved
            // pane already shows, so a window saved its own pane for this one
            // meanwhile. The edit's operation is spent, so moving that pane
            // takes a new request.
            None if opened => {
                // A skipped insert can still create the destination view.
                // Accept only the revision this edit produced directly from
                // the one the move created, so window edits fence retirement.
                if let Some(made) = made.as_mut()
                    && made.channel.id == target
                    && made.registry == receipt.identity
                    && let Some(edge) = receipt.effects.views.iter().find(|view| {
                        view.scope == to && view.before.unwrap_or(0) == made.view_revision
                    })
                    && let Some(revision) = edge.after
                {
                    made.view_revision = revision;
                }
                return Err(refused(
                    "A window showed this session in a pane meanwhile; run the move again to move that pane",
                ));
            }
            None => {
                return Err(refused(
                    "The pane changed while it moved; run the move again",
                ));
            }
        };
        let channel = after
            .and_then(|model| model.channel(target))
            .unwrap_or(channel)
            .clone();
        return Ok(PaneMove {
            pane,
            from,
            channel,
            created: made.is_some(),
            sequence: receipt.sequence,
            opened,
        });
    }
}

/// Makes the channel a `--new` move names. If another request created it
/// first, this move can use it but has no claim to retire it.
fn make_channel(
    host: &SharedHost,
    origin: ClientId,
    id: ChannelId,
    title: &str,
    repository: &Path,
    operation: uuid::Uuid,
) -> Result<Option<Made>, ProtocolError> {
    let title = crate::workspace_model::channel_title(title)
        .ok_or_else(|| refused("Name the new channel: `--new TITLE` with a visible title"))?;
    let edit = ModelEdit::CreateChannel {
        id,
        repository: repository.to_path_buf(),
        title,
        title_source: crate::model::ChannelTitleSource::Manual,
        checkout: None,
    };
    let (applied, edited) = edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, db| Registry::guard_detached_view_operation(db, operation),
        |registry, applied| {
            Ok(applied
                .changed
                .then(|| registry.watch_provisional_channel(id)))
        },
    )?;
    // The registry does not make a deleted channel's id again.
    let channel = applied
        .receipt
        .effects
        .channels
        .into_iter()
        .find(|channel| channel.id == id)
        .ok_or_else(|| refused("That channel was closed; run the move again"))?;
    let scope = Scope::Channel(id);
    let view_revision = applied
        .receipt
        .effects
        .views
        .iter()
        .find(|view| view.scope == scope)
        .and_then(|view| view.after)
        .unwrap_or(0);
    Ok(edited.map(|edited| Made {
        registry: applied.receipt.identity,
        channel,
        view_revision,
        edited,
    }))
}

/// What a move places.
enum Found<'a> {
    /// A saved pane, in the view holding it.
    Saved(&'a View, &'a Pane, Option<Box<crate::chat::Session>>),
    /// A live conversation or terminal no saved pane shows, with the pane it
    /// would get, the checkout it works in and that checkout's open project.
    Unshown {
        pane: Box<Pane>,
        home: Scope,
        repository: PathBuf,
    },
}

impl Found<'_> {
    fn pane(&self) -> &Pane {
        match self {
            Self::Saved(_, pane, _) => pane,
            Self::Unshown { pane, .. } => pane.as_ref(),
        }
    }
}

/// The pane to move: the named pane, the one pane showing the named
/// session, a new pane for a live conversation or terminal no saved pane
/// shows, or the pane showing the agent's own live session.
fn locate<'a>(
    host: &SharedHost,
    model: &'a WorkspaceModel,
    mover: &terminals::Mover,
    pane: Option<CardId>,
) -> Result<Found<'a>, ProtocolError> {
    let panes = || {
        model
            .views
            .iter()
            .flat_map(|view| view.panes.iter().map(move |pane| (view, pane)))
    };
    if let Some(id) = pane
        && let Some((view, pane)) = panes().find(|(_, pane)| pane.id == id)
    {
        return Ok(Found::Saved(view, pane, successor_for_pane(host, pane)?));
    }
    let session = match (pane, mover) {
        (Some(id), _) => TerminalId::from_uuid(id.as_uuid()),
        (None, mover) => mover.own_session().ok_or_else(|| {
            refused("Name the pane to move: `cagents channel move PANE --to CHANNEL`")
        })?,
    };
    let mut showing = panes().filter(|(_, pane)| shows(pane, session));
    if let Some((view, pane)) = showing.next() {
        let others = showing.map(|(_, pane)| pane.id).collect::<Vec<_>>();
        if !others.is_empty() {
            return Err(ambiguous(std::iter::once(pane.id).chain(others)));
        }
        return Ok(Found::Saved(view, pane, None));
    }
    let source = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&session)
            .filter(|record| live_chat(record))
            .map(|record| record.current_session())
    };
    if let Some(source) = source {
        let registry = super::writer(host)?;
        let placement = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_placement(session)
            .map_err(unavailable)?;
        match placement.panes.len() {
            0 => {}
            1 => {
                let (view, pane) = panes()
                    .find(|(_, pane)| placement.panes.contains(&pane.id))
                    .ok_or_else(view_changed)?;
                if !placement.predecessor || shows(pane, session) {
                    return Err(view_changed());
                }
                if !matches!(pane.kind, CardKind::Chat(_)) {
                    return Err(refused(format!(
                        "The conversation still has a saved terminal pane. Move pane {} by its ID or return it to chat from a window",
                        pane.id
                    )));
                }
                return Ok(Found::Saved(view, pane, Some(Box::new(source))));
            }
            _ => return Err(ambiguous(placement.panes)),
        }
    }
    let Some(id) = pane else {
        return unshown_terminal(host, model, session)?.ok_or_else(|| {
            refused(
                "Your session has no saved pane in a channel yet, so it can't move. Ask the person to move it from the window",
            )
        });
    };
    let found = match unshown(host, model, session)? {
        None => unshown_terminal(host, model, session)?,
        found => found,
    };
    found.ok_or_else(|| {
        refused(format!(
            "No saved pane or live session {id}. A pane that only one window shows yet can be moved from that window"
        ))
    })
}

fn ambiguous(panes: impl IntoIterator<Item = CardId>) -> ProtocolError {
    let ids = panes
        .into_iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    refused(format!(
        "That session shows in more than one saved pane. Name the pane to move by its ID: {ids}"
    ))
}

fn view_changed() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::ViewConflict,
        "The saved pane changed while locating the conversation; retry the move",
        true,
    )
}

fn live_chat(record: &crate::host::chat::Record) -> bool {
    !record.returning_terminal()
        && !record.handle().is_completed()
        && !record.handle().is_read_only_history()
}

/// An explicit card ID resolves ambiguity between saved predecessors. Use
/// the registry's forward proof even when looking it up from the old card.
fn successor_for_pane(
    host: &SharedHost,
    pane: &Pane,
) -> Result<Option<Box<crate::chat::Session>>, ProtocolError> {
    let CardKind::Chat(old) = &pane.kind else {
        return Ok(None);
    };
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_live(&old.id)
    {
        return Ok(None);
    }
    let writer = super::writer(host)?;
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let lineage = registry
        .session_lineage(old.id)
        .map_err(unavailable)?
        .unwrap_or(crate::agent_execution::Lineage(old.id));
    let mut candidates: std::collections::BTreeSet<_> = registry
        .lineage_succession(lineage)
        .map_err(unavailable)?
        .into_iter()
        .collect();
    if let Some(binding) = registry.pane_chat_start(pane.id).map_err(unavailable)? {
        candidates.insert(binding.current);
    }
    let live = host
        .chat_presentation()
        .live_chat_sessions(candidates, old.id);
    let mut found = None;
    for source in live {
        let placement = registry.chat_placement(source.id).map_err(unavailable)?;
        if placement.predecessor && placement.panes.contains(&pane.id) {
            if found.is_some() {
                return Err(refused(
                    "More than one live conversation matches this saved pane; move it from the window",
                ));
            }
            found = Some(Box::new(source));
        }
    }
    Ok(found)
}

/// A new pane for `session`, a live conversation no saved pane shows, or
/// `None` when the daemon hosts no such conversation. Refused while a
/// window still shows it in a pane that window has not saved, which that
/// window moves itself, and for an agent's conversation, whose pane a
/// window opens in the agent's channel.
fn unshown(
    host: &SharedHost,
    model: &WorkspaceModel,
    session: TerminalId,
) -> Result<Option<Found<'static>>, ProtocolError> {
    if let Some(agent) = model.agents.iter().find(|agent| {
        !agent.closed
            && agent
                .session
                .as_ref()
                .is_some_and(|hosted| hosted.id() == session)
    }) {
        let name = agent.name.clone().unwrap_or_else(|| agent.id.to_string());
        return Err(refused(format!(
            "Session {session} is agent {name}'s, and a window opens its pane in the agent's channel; move that pane once it shows"
        )));
    }
    let (source, title) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&session) else {
            return Ok(None);
        };
        if !live_chat(record) {
            return Err(refused(format!(
                "Session {session} has ended; resume its conversation from a window instead"
            )));
        }
        if record.has_subscribers() {
            return Err(refused(format!(
                "Another client is showing session {session} right now, such as a window in a pane it has not saved or the phone app. Move it from that window, or close it there and run the move again"
            )));
        }
        (record.current_session(), record.handle().title())
    };
    // The conversation's own title where it has one, as its old tab had.
    let title = title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| source.launch.provider.chat_title().into());
    let directory = source.launch.recipe.working_directory.clone();
    new_pane(model, session, &directory, title, CardKind::Chat(source)).map(Some)
}

/// A new pane for `session`, a live terminal no saved pane shows, or `None`
/// when the daemon hosts no such terminal. A window that shows it in a pane of
/// its own takes this one in its place.
fn unshown_terminal(
    host: &SharedHost,
    model: &WorkspaceModel,
    session: TerminalId,
) -> Result<Option<Found<'static>>, ProtocolError> {
    let source = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.terminals.get(&session) else {
            return Ok(None);
        };
        if record.handle.is_completed() {
            return Err(refused(format!("Terminal {session} has ended")));
        }
        if state.removal_in_transition(session) {
            return Err(refused(format!(
                "Terminal {session} is starting or closing; run the move again in a moment"
            )));
        }
        // The pane its conversation had is on its way to showing it.
        let returning = record.chat_handoff.is_some_and(|(card, _)| {
            model
                .views
                .iter()
                .any(|view| view.panes.iter().any(|pane| pane.id == card))
        });
        if returning || crate::agent_execution::console_agent(&record.session.launch).is_some() {
            return Err(refused(format!(
                "Terminal {session} runs a conversation that has a pane of its own; move that pane"
            )));
        }
        state.descriptor_as(false, session)?.session
    };
    let directory = source.launch.working_directory.clone();
    // As a window names a terminal it finds running.
    let title = directory
        .file_name()
        .map(|name| name.to_string_lossy().trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Terminal".into());
    new_pane(
        model,
        session,
        &directory,
        title,
        CardKind::Terminal(source),
    )
    .map(Some)
}

/// The pane `session`, which works in `directory`, would get.
fn new_pane(
    model: &WorkspaceModel,
    session: TerminalId,
    directory: &Path,
    title: String,
    kind: CardKind,
) -> Result<Found<'static>, ProtocolError> {
    let placement = crate::project_location::place(directory, model);
    let Some(repository) = placement.project else {
        return Err(refused(format!(
            "Session {session} works in {}, which no open project contains. Open its project with `cagents project open PATH` first",
            directory.display()
        )));
    };
    let checkout = placement.worktree.unwrap_or_else(|| repository.clone());
    let pane = Box::new(Pane {
        id: CardId::new(),
        title,
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: default_pane_width(),
        // The checkout it works in, as an agent's pane names the directory it
        // was started in.
        scope: Some(checkout.clone()),
        kind,
    });
    Ok(Found::Unshown {
        pane,
        home: Scope::Worktree {
            repository: repository.clone(),
            path: checkout,
        },
        repository,
    })
}

pub(super) fn default_pane_width() -> f32 {
    use crate::settings::{self, DEFAULT_PANE_FRACTION};

    let Some(path) = crate::instance::settings_path() else {
        return DEFAULT_PANE_FRACTION;
    };
    match settings::load(path) {
        Ok(settings) => settings.default_column_fraction,
        Err(error) => {
            tracing::warn!(%error, "Could not read the default pane width");
            DEFAULT_PANE_FRACTION
        }
    }
}

pub(super) fn shows(pane: &Pane, session: crate::model::TerminalId) -> bool {
    match &pane.kind {
        CardKind::Chat(chat) => chat.id == session,
        CardKind::Terminal(terminal) => terminal.id == session,
        _ => false,
    }
}

fn project<'a>(model: &'a WorkspaceModel, scope: &'a Scope) -> Option<&'a Path> {
    match scope {
        Scope::Channel(id) => model
            .channel(*id)
            .map(|channel| channel.repository.as_path()),
        Scope::Worktree { repository, .. } => Some(repository),
    }
}

fn refused(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// The open project `repository` names, by its key or any folder in it, as
/// `channel spawn --repository` takes it.
fn open_project<'a>(
    model: &'a WorkspaceModel,
    repository: &Path,
) -> Result<&'a Path, ProtocolError> {
    if let Some(project) = model
        .projects
        .iter()
        .find(|project| project.repository == repository)
    {
        return Ok(&project.repository);
    }
    crate::project_location::place(repository, model)
        .project
        .and_then(|found| {
            model
                .projects
                .iter()
                .find(|project| project.repository == found)
        })
        .map(|project| project.repository.as_path())
        .ok_or_else(|| {
            refused(format!(
                "No open project contains {}. Open it with `cagents project open PATH` first",
                repository.display()
            ))
        })
}
