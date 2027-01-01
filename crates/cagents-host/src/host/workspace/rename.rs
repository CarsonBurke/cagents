//! Names a pane or a channel for whoever asks: a person's connection gives
//! the person's name, and an agent's gives the agent's, which shows only
//! while the person has given none and never changes theirs.
//!
//! The registry holds both names, and every window shows the one that ranks
//! first as it applies the committed edit, so this commits the edit a window
//! would and lets the edge reach them.
use super::{
    super::agent_execution::terminals::{self, Mover, PaneAct},
    commit_then_guarded, edit_then_guarded,
    pane_move::shows,
    snapshot, unavailable, writer,
};
use crate::{
    host::{
        model::EditError,
        state::{ClientId, SharedHost},
    },
    model::{CardId, ChannelId},
    terminal_ipc::{
        ProtocolError, ProtocolErrorCode,
        named::{RemoveAgentName, RenameProject, RenameProjectReply},
    },
    workspace_model::{
        ModelEdit, RenameTarget, Renamed, WorkspaceModel,
        views::{Change, Pane, Scope, View},
    },
};

/// Why an agent can't remove a name an agent gave.
const ONLY_THE_PERSON: &str =
    "Only the person can remove a name an agent gave. Remove your own with `--clear`";

/// Conflicting edits a rename reads again before it gives up.
const ATTEMPTS: usize = 3;

pub(in crate::host) fn rename(
    host: &SharedHost,
    origin: ClientId,
    target: RenameTarget,
    name: &str,
) -> Result<Renamed, ProtocolError> {
    let mover = terminals::mover(host, origin).map_err(|error| {
        if error.message == terminals::NO_LIVE_SESSION {
            denied("Only a live agent session can name panes and channels; ask the person")
        } else {
            error
        }
    })?;
    let layer = match mover {
        Mover::Person { .. } => Layer::Person,
        Mover::Agent { .. } => Layer::Agent,
    };
    let (pane, channel, sequence, _) = retrying(|| match target {
        RenameTarget::Pane(pane) => rename_pane(host, origin, &mover, layer, pane, name),
        RenameTarget::Channel(channel) => {
            rename_channel(host, origin, &mover, layer, channel, name)
        }
    })?;
    Ok(Renamed {
        pane,
        channel,
        by_agent: layer == Layer::Agent,
        sequence,
    })
}

/// The person removes the name an agent gave a pane or channel, which then
/// shows the person's name, or else its automatic title. An agent removes
/// its own name with [`rename`] and an empty name instead. Nothing stops an
/// agent from naming it again: the person's own name outranks any agent's.
pub(in crate::host) fn remove_agent_name(
    host: &SharedHost,
    origin: ClientId,
    target: RemoveAgentName,
) -> Result<crate::terminal_ipc::named::RemoveAgentNameReply, ProtocolError> {
    let mover = terminals::mover(host, origin).map_err(|error| {
        if error.message == terminals::NO_LIVE_SESSION {
            denied(ONLY_THE_PERSON)
        } else {
            error
        }
    })?;
    if matches!(mover, Mover::Agent { .. }) {
        return Err(denied(ONLY_THE_PERSON));
    }
    let (pane, channel, sequence, removed) = retrying(|| match target {
        RemoveAgentName::Pane(id) => rename_pane(host, origin, &mover, Layer::Agent, Some(id), ""),
        RemoveAgentName::Channel(id) => {
            rename_channel(host, origin, &mover, Layer::Agent, Some(id), "")
        }
    })?;
    let person = match (pane, channel) {
        (Some(pane), _) => pane.user_title,
        (None, Some(channel)) => (channel.title_source == crate::model::ChannelTitleSource::Manual
            && !channel.title.is_empty())
        .then_some(channel.title),
        (None, None) => None,
    };
    Ok(crate::terminal_ipc::named::RemoveAgentNameReply {
        removed,
        person,
        sequence,
    })
}

/// The person names an open project. Every window, whichever release it is,
/// hears that the project opened under the name it now has.
pub(in crate::host) fn rename_project(
    host: &SharedHost,
    origin: ClientId,
    request: RenameProject,
) -> Result<RenameProjectReply, ProtocolError> {
    let name = crate::names::normalize_card_name(&request.name)
        .ok_or_else(|| refused("That name has nothing that shows"))?;
    let writer = writer(host)?;
    let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let (edit, applied) = registry
        .rename_project(&request.repository, &name)
        .map_err(|error| match error {
            EditError::ChangeRefused(why) => refused(why),
            error => unavailable(error.to_string()),
        })?;
    if applied.changed {
        host.announce_model_edit(
            origin,
            applied.receipt.sequence,
            &edit,
            &applied.receipt.effects,
        );
    }
    let name =
        (applied.receipt.effects.projects.into_iter().next()).map_or(name, |project| project.name);
    Ok(RenameProjectReply {
        name,
        sequence: applied.receipt.sequence,
    })
}

/// Which of the names a pane or channel holds an edit changes: the
/// person's, which shows first, or the one an agent gave it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    Person,
    Agent,
}

/// `rename` again while it conflicts with another edit, up to [`ATTEMPTS`]
/// times.
fn retrying(
    mut rename: impl FnMut() -> Result<Outcome, ProtocolError>,
) -> Result<Outcome, ProtocolError> {
    let mut conflicts = 0;
    loop {
        match rename() {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
            }
            outcome => return outcome,
        }
    }
}

/// `normalized`, the name `name` shows as, refusing one that would show
/// nothing: only a blank `name` clears a name.
fn shown_name(name: &str, normalized: Option<String>) -> Result<Option<String>, ProtocolError> {
    if normalized.is_none() && !name.trim().is_empty() {
        return Err(refused(
            "That name has nothing that shows. Give a name with visible characters, or remove yours with `--clear`",
        ));
    }
    Ok(normalized)
}

/// The pane or channel as it now is, the model sequence that includes it,
/// and whether the rename changed it.
type Outcome = (
    Option<Pane>,
    Option<crate::workspace_model::ModelChannel>,
    u64,
    bool,
);

fn rename_pane(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    layer: Layer,
    pane: Option<CardId>,
    name: &str,
) -> Result<Outcome, ProtocolError> {
    let name = shown_name(name, crate::names::normalize_card_name(name))?;
    let model = snapshot(host, None)?;
    let (view, found) = locate_pane(&model, mover, pane)?;
    terminals::authorize_pane(host, mover, found, PaneAct::Rename)?;
    let mut renamed = found.clone();
    match layer {
        Layer::Person => renamed.user_title = name,
        Layer::Agent => renamed.agent_title = name,
    }
    if renamed == *found {
        return Ok((Some(renamed), None, model.sequence, false));
    }
    let id = found.id;
    let edit = ModelEdit::ChangeView {
        scope: view.scope.clone(),
        expected_revision: view.revision,
        operation: uuid::Uuid::new_v4(),
        change: Change::Update {
            before: found.clone(),
            pane: renamed,
        },
    }
    .canonicalized()
    .map_err(refused)?;
    let scope = view.scope.clone();
    // Built from the registry's own pane, changing only `layer`'s name, so
    // it commits as given: a person's update otherwise keeps the agent's.
    let (applied, pane) = commit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| {
            Ok(registry.model().ok().and_then(|model| {
                model
                    .views
                    .into_iter()
                    .find(|view| view.scope == scope)
                    .and_then(|view| view.panes.into_iter().find(|pane| pane.id == id))
            }))
        },
    )?;
    let pane = pane.ok_or_else(|| refused("The pane closed while it was renamed"))?;
    Ok((Some(pane), None, applied.receipt.sequence, true))
}

fn rename_channel(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    layer: Layer,
    channel: Option<ChannelId>,
    name: &str,
) -> Result<Outcome, ProtocolError> {
    let title = shown_name(name, crate::workspace_model::channel_title(name))?.unwrap_or_default();
    let model = snapshot(host, None)?;
    let id = match (channel, mover) {
        (Some(id), _) => id,
        (None, Mover::Person { shell: None }) => {
            return Err(refused(
                "Name the channel: `cagents channel rename NAME --channel CHANNEL`. List the channels with `cagents channel list`",
            ));
        }
        (None, _) => match locate_pane(&model, mover, None)?.0.scope {
            Scope::Channel(id) => id,
            Scope::Worktree { .. } => {
                return Err(refused(
                    "Your pane shows in a worktree's own view, not a channel. Name a channel with `--channel ID`",
                ));
            }
        },
    };
    let current = model.channel(id).ok_or_else(|| {
        refused(format!(
            "No open channel {id}. List the channels with `cagents channel list`"
        ))
    })?;
    authorize_channel(host, mover, &model, id, "Rename", |id| {
        format!(
            "Channel {id} wasn't created by and shows no pane of this session or the terminals and agents it started, so this agent can't rename it. Message a session there with `cagents send`, or ask the person to rename it"
        )
    })?;
    let edit = match layer {
        Layer::Person => {
            let named = current.title_source == crate::model::ChannelTitleSource::Manual
                && !current.title.is_empty();
            if (named && current.title == title) || (!named && title.is_empty()) {
                return Ok((None, Some(current.clone()), model.sequence, false));
            }
            ModelEdit::RetitleChannel { id, title }
        }
        Layer::Agent => {
            if current.agent_title.as_deref().unwrap_or_default() == title {
                return Ok((None, Some(current.clone()), model.sequence, false));
            }
            ModelEdit::AgentRetitleChannel { id, title }
        }
    };
    let (applied, channel) = edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| Ok(registry.channel(id).ok().flatten()),
    )?;
    let channel = channel.ok_or_else(|| refused("The channel closed while it was renamed"))?;
    Ok((None, Some(channel), applied.receipt.sequence, true))
}

/// An agent acts on a channel it created (or whose creator it controls) or
/// that shows a pane it controls, as it would rename that pane; one with Full
/// approvals acts on any channel. `request` names the act in the log, and
/// `refusal` says why an agent can't.
pub(super) fn authorize_channel(
    host: &SharedHost,
    mover: &Mover,
    model: &WorkspaceModel,
    id: ChannelId,
    request: &'static str,
    refusal: impl FnOnce(ChannelId) -> String,
) -> Result<(), ProtocolError> {
    let Mover::Agent { lineage, reach, .. } = mover else {
        return Ok(());
    };
    let scope = Scope::Channel(id);
    if let Some(view) = model.views.iter().find(|view| view.scope == scope) {
        for pane in &view.panes {
            // A browser pane the person took over refuses its own control,
            // which says nothing about the channel's other panes.
            if matches!(terminals::controls_pane(host, *lineage, pane), Ok(true)) {
                return Ok(());
            }
        }
    }
    if terminals::controls_channel_creator(host, *lineage, id)? {
        return Ok(());
    }
    match reach {
        terminals::Reach::Full => {
            terminals::attribute(*lineage, request, None);
            Ok(())
        }
        _ => Err(denied(refusal(id))),
    }
}

/// Why [`find_pane`] found no single pane.
pub(super) enum Unlocated {
    /// No saved pane has this ID.
    NotShared(CardId),
    /// The caller named no pane and has no session of its own.
    Unnamed,
    /// The caller's session shows in no saved pane.
    NoSavedPane,
    /// The caller's session shows in these saved panes.
    Several(Vec<CardId>),
}

/// The named saved pane, or the one pane showing the caller's own session,
/// for each command to explain in its own words when there is none.
pub(super) fn find_pane<'a>(
    model: &'a WorkspaceModel,
    mover: &Mover,
    pane: Option<CardId>,
) -> Result<(&'a View, &'a Pane), Unlocated> {
    let panes = || {
        model
            .views
            .iter()
            .flat_map(|view| view.panes.iter().map(move |pane| (view, pane)))
    };
    if let Some(id) = pane {
        return panes()
            .find(|(_, pane)| pane.id == id)
            .ok_or(Unlocated::NotShared(id));
    }
    let session = mover.own_session().ok_or(Unlocated::Unnamed)?;
    let mut showing = panes().filter(|(_, pane)| shows(pane, session));
    let found = showing.next().ok_or(Unlocated::NoSavedPane)?;
    let others: Vec<_> = showing.map(|(_, pane)| pane.id).collect();
    if !others.is_empty() {
        return Err(Unlocated::Several(
            std::iter::once(found.1.id).chain(others).collect(),
        ));
    }
    Ok(found)
}

/// Lists pane IDs for a refusal.
pub(super) fn listed(ids: &[CardId]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn locate_pane<'a>(
    model: &'a WorkspaceModel,
    mover: &Mover,
    pane: Option<CardId>,
) -> Result<(&'a View, &'a Pane), ProtocolError> {
    find_pane(model, mover, pane).map_err(|unlocated| match unlocated {
        Unlocated::NotShared(id) => refused(format!(
            "Pane {id} isn't shared yet; rename it from the window that shows it. `cagents ls` lists the sessions whose panes you can name"
        )),
        Unlocated::Unnamed => refused("Name the pane: `cagents pane rename NAME --pane PANE`"),
        Unlocated::NoSavedPane => refused(
            "Your session has no saved pane in a channel yet. Name a pane with `--pane PANE`",
        ),
        Unlocated::Several(ids) => refused(format!(
            "Your session shows in more than one saved pane. Name the pane with `--pane`: {}",
            listed(&ids)
        )),
    })
}

pub(super) fn refused(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

pub(super) fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}
