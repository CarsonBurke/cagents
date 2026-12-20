//! Arranges the shared workspace for whoever asks, as `cagents pane order`,
//! `pane width`, `channel order` and `project order` do: each commits the
//! edit a window's own drag sends, so every window applies it at once and a
//! person's later drag replaces it.
//!
//! A pane's move or width is a view change checked against the revision it
//! was worked out from, and read again when another edit came first, so it
//! never undoes a change the person made after it read the view. A channel's
//! or project's move names the item it goes before, which the registry
//! places against the order it holds then.
//!
//! An agent arranges what it could rename: a pane it controls, a channel
//! showing one, or with Full approvals any of them. The projects are the
//! person's whole sidebar, so only an agent with Full approvals moves one.
use super::{
    super::agent_execution::terminals::{self, Mover, PaneAct, Reach},
    edit_then_guarded,
    pane_move::ATTEMPTS,
    rename::{Unlocated, authorize_channel, denied, find_pane, listed, refused},
    snapshot,
};
use crate::{
    host::state::{ClientId, SharedHost},
    model::{CardId, ChannelId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    workspace_model::{
        ModelEdit, NavigationItem, WorkspaceModel,
        arrange::{Arranged, ArrangedItem, Arrangement, Place, check_width},
        views::{Change, Pane, Scope, View},
    },
};
use std::path::{Path, PathBuf};

#[cfg(test)]
thread_local! {
    static BEFORE_COMMIT: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `hook` on this thread right before each view edit `arrange` commits,
/// as a concurrent edit landing between snapshot and commit would; `None`
/// removes it.
#[cfg(test)]
pub(in crate::host) fn before_arrange_commit(hook: Option<Box<dyn FnMut()>>) {
    BEFORE_COMMIT.with(|slot| *slot.borrow_mut() = hook);
}

pub(in crate::host) fn arrange(
    host: &SharedHost,
    origin: ClientId,
    arrangement: Arrangement,
) -> Result<Arranged, ProtocolError> {
    let mover = terminals::mover(host, origin).map_err(|error| {
        if error.message == terminals::NO_LIVE_SESSION {
            denied("Only a live agent session can arrange panes, channels and projects; ask the person")
        } else {
            error
        }
    })?;
    if let Arrangement::PaneWidth { fraction, .. } = &arrangement {
        check_width(*fraction).map_err(refused)?;
    }
    let mut conflicts = 0;
    loop {
        let arranged = match &arrangement {
            Arrangement::PaneOrder { pane, place } => {
                order_pane(host, origin, &mover, *pane, place)
            }
            Arrangement::PaneWidth { pane, fraction } => {
                size_pane(host, origin, &mover, *pane, *fraction)
            }
            Arrangement::ChannelOrder { channel, place } => {
                order_channel(host, origin, &mover, *channel, place)
            }
            Arrangement::ProjectOrder { repository, place } => {
                order_project(host, origin, &mover, repository, place)
            }
        };
        match arranged {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
            }
            arranged => return arranged,
        }
    }
}

fn order_pane(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    pane: Option<CardId>,
    place: &Place<CardId>,
) -> Result<Arranged, ProtocolError> {
    let model = snapshot(host, None)?;
    let (view, found) = locate_pane(&model, mover, pane)?;
    terminals::authorize_pane(host, mover, found, PaneAct::Arrange)?;
    let ids = view.panes.iter().map(|pane| pane.id).collect::<Vec<_>>();
    let before = place.successor(&ids, &found.id).ok_or_else(|| {
        match place.anchor() {
            Some(anchor) if *anchor == found.id => {
                refused("Place the pane before or after another pane, not itself")
            }
            Some(anchor) => {
                let named = |id: CardId| {
                    model
                        .views
                        .iter()
                        .flat_map(|view| &view.panes)
                        .find(|pane| pane.id == id)
                        .map_or_else(|| format!("Pane {id}"), |pane| format!("{:?}", pane.shown_title()))
                };
                refused(format!(
                    "{} isn't in the same strip as {}. Panes are ordered within one channel; `cagents channel move` moves a pane to another",
                    named(*anchor),
                    named(found.id)
                ))
            }
            // First and Last always place it.
            None => refused("The pane has nowhere to go"),
        }
    })?;
    let mut moved = ids.clone();
    moved.retain(|id| *id != found.id);
    let index = before
        .and_then(|before| moved.iter().position(|id| *id == before))
        .unwrap_or(moved.len());
    moved.insert(index, found.id);
    if moved == ids {
        return Ok(panes_arranged(view, found.id, None, false, model.sequence));
    }
    let id = found.id;
    commit_view(host, origin, view, Change::Move { id, before }, id, None)
}

fn size_pane(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    pane: Option<CardId>,
    fraction: f32,
) -> Result<Arranged, ProtocolError> {
    let model = snapshot(host, None)?;
    let (view, found) = locate_pane(&model, mover, pane)?;
    terminals::authorize_pane(host, mover, found, PaneAct::Arrange)?;
    if found.width_fraction == fraction {
        return Ok(panes_arranged(
            view,
            found.id,
            Some(fraction),
            false,
            model.sequence,
        ));
    }
    let mut sized = found.clone();
    sized.width_fraction = fraction;
    commit_view(
        host,
        origin,
        view,
        Change::Update {
            before: found.clone(),
            pane: sized,
        },
        found.id,
        Some(fraction),
    )
}

/// Commits `change` to `view` at the revision it was worked out from, and
/// reports the strip as it then is.
fn commit_view(
    host: &SharedHost,
    origin: ClientId,
    view: &View,
    change: Change,
    id: CardId,
    width: Option<f32>,
) -> Result<Arranged, ProtocolError> {
    let scope = view.scope.clone();
    let edit = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: view.revision,
        operation: uuid::Uuid::new_v4(),
        change,
    };
    #[cfg(test)]
    {
        let hook = BEFORE_COMMIT.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook();
            BEFORE_COMMIT.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }
    let (applied, view) = edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| {
            Ok(registry
                .model()
                .ok()
                .and_then(|model| model.views.into_iter().find(|view| view.scope == scope)))
        },
    )?;
    let view = view
        .filter(|view| view.panes.iter().any(|pane| pane.id == id))
        .ok_or_else(|| refused("The pane closed while it was arranged"))?;
    let width = width.and_then(|_| {
        view.panes
            .iter()
            .find(|pane| pane.id == id)
            .map(|pane| pane.width_fraction)
    });
    Ok(panes_arranged(
        &view,
        id,
        width,
        true,
        applied.receipt.sequence,
    ))
}

fn panes_arranged(
    view: &View,
    id: CardId,
    width: Option<f32>,
    changed: bool,
    sequence: u64,
) -> Arranged {
    Arranged {
        target: id.to_string(),
        order: view
            .panes
            .iter()
            .map(|pane| ArrangedItem {
                id: pane.id.to_string(),
                name: pane.shown_title().to_owned(),
            })
            .collect(),
        width,
        changed,
        sequence,
    }
}

fn order_channel(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    channel: Option<ChannelId>,
    place: &Place<ChannelId>,
) -> Result<Arranged, ProtocolError> {
    let model = snapshot(host, None)?;
    let id = match channel {
        Some(id) => id,
        None => own_channel(&model, mover)?,
    };
    let current = model
        .channel(id)
        .filter(|channel| !channel.internal)
        .ok_or_else(|| no_channel(id))?;
    authorize_channel(host, mover, &model, id, "Arrange", |id| {
        format!(
            "Channel {id} wasn't created by and shows no pane of this session or the terminals and agents it started, so this agent can't move it in the sidebar. Ask the person to move it"
        )
    })?;
    if let Some(anchor) = place.anchor() {
        let other = model
            .channel(*anchor)
            .filter(|channel| !channel.internal)
            .ok_or_else(|| no_channel(*anchor))?;
        if other.repository != current.repository {
            return Err(refused(format!(
                "Channel {anchor} is in another project than channel {id}. Channels are ordered within their project; `cagents project order` moves projects"
            )));
        }
    }
    let repository = current.repository.clone();
    let items = model.sidebar_navigation(&repository);
    let source = NavigationItem::Channel(id);
    let before = place
        .clone()
        .map(NavigationItem::Channel)
        .successor(&items, &source)
        .ok_or_else(|| refused("Place the channel before or after another channel, not itself"))?;
    let fallback = items.clone();
    let mut moved = items.clone();
    if !crate::workspace_model::reorder_navigation(&mut moved, &source, before.as_ref()) {
        return Ok(channels_arranged(
            &model,
            &repository,
            id,
            false,
            model.sequence,
        ));
    }
    let edit = ModelEdit::ReorderNavigation {
        repository: repository.clone(),
        source,
        before,
        fallback,
    };
    let (applied, model) = edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| registry.model().map_err(super::unavailable),
    )?;
    Ok(channels_arranged(
        &model,
        &repository,
        id,
        true,
        applied.receipt.sequence,
    ))
}

fn channels_arranged(
    model: &WorkspaceModel,
    repository: &Path,
    id: ChannelId,
    changed: bool,
    sequence: u64,
) -> Arranged {
    Arranged {
        target: id.to_string(),
        order: model
            .sidebar_channels(repository)
            .into_iter()
            .map(|channel| ArrangedItem {
                id: channel.id.to_string(),
                name: if channel.title.is_empty() {
                    "New channel".to_owned()
                } else {
                    channel.title.clone()
                },
            })
            .collect(),
        width: None,
        changed,
        sequence,
    }
}

fn order_project(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    repository: &Path,
    place: &Place<PathBuf>,
) -> Result<Arranged, ProtocolError> {
    match mover {
        Mover::Person { .. } => {}
        Mover::Agent {
            lineage,
            reach: Reach::Full,
            ..
        } => terminals::attribute(*lineage, "Arrange", None),
        Mover::Agent { .. } => {
            return Err(denied(
                "The projects are the person's whole sidebar, so only an agent with Full approvals moves one. Order the channels you work in with `cagents channel order`, or ask the person",
            ));
        }
    }
    let model = snapshot(host, None)?;
    let open = |repository: &Path| {
        model.project(repository).is_some()
            && !model
                .closed_projects
                .iter()
                .any(|closed| closed == repository)
    };
    for named in std::iter::once(repository).chain(place.anchor().map(PathBuf::as_path)) {
        if !open(named) {
            return Err(refused(format!(
                "No open project {}. List them with `cagents project list`",
                named.display()
            )));
        }
    }
    let order = shown_projects(&model);
    let source = repository.to_path_buf();
    let before = place
        .successor(&order, &source)
        .ok_or_else(|| refused("Place the project before or after another project, not itself"))?;
    let mut moved = order.clone();
    if !crate::workspace_model::reorder_navigation(&mut moved, &source, before.as_ref()) {
        return Ok(projects_arranged(&model, repository, false, model.sequence));
    }
    let edit = ModelEdit::ReorderProjects {
        source,
        before,
        fallback: order,
    };
    let (applied, model) = edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| registry.model().map_err(super::unavailable),
    )?;
    Ok(projects_arranged(
        &model,
        repository,
        true,
        applied.receipt.sequence,
    ))
}

/// The open projects in the order every window lists them.
fn shown_projects(model: &WorkspaceModel) -> Vec<PathBuf> {
    model
        .projects_in_order()
        .into_iter()
        .filter(|project| !model.closed_projects.contains(&project.repository))
        .map(|project| project.repository.clone())
        .collect()
}

fn projects_arranged(
    model: &WorkspaceModel,
    repository: &Path,
    changed: bool,
    sequence: u64,
) -> Arranged {
    Arranged {
        target: repository.display().to_string(),
        order: shown_projects(model)
            .into_iter()
            .filter_map(|repository| model.project(&repository))
            .map(|project| ArrangedItem {
                id: project.repository.display().to_string(),
                name: project.name.clone(),
            })
            .collect(),
        width: None,
        changed,
        sequence,
    }
}

/// The named saved pane, or the one pane showing the caller's own session.
fn locate_pane<'a>(
    model: &'a WorkspaceModel,
    mover: &Mover,
    pane: Option<CardId>,
) -> Result<(&'a View, &'a Pane), ProtocolError> {
    find_pane(model, mover, pane).map_err(|unlocated| match unlocated {
        Unlocated::NotShared(id) => refused(format!(
            "Pane {id} isn't shared yet; arrange it in the window that shows it. `cagents ls` lists the sessions whose panes you can arrange"
        )),
        Unlocated::Unnamed => {
            refused("Name the pane to arrange with `--pane PANE`: its ID, its session's ID or its agent's name")
        }
        Unlocated::NoSavedPane => {
            refused("Your session has no saved pane in a channel yet. Name the pane to arrange with `--pane PANE`")
        }
        Unlocated::Several(ids) => refused(format!(
            "Your session shows in more than one saved pane. Name the pane to arrange with `--pane`: {}",
            listed(&ids)
        )),
    })
}

/// The channel showing the caller's own pane.
fn own_channel(model: &WorkspaceModel, mover: &Mover) -> Result<ChannelId, ProtocolError> {
    const NAME_IT: &str = "Name the channel to move: `cagents channel order --channel CHANNEL --first`. List the channels with `cagents channel list`";
    let (view, _) = find_pane(model, mover, None).map_err(|unlocated| match unlocated {
        Unlocated::Several(_) => refused(format!(
            "Your session shows in more than one saved pane, so it isn't clear which channel is yours. {NAME_IT}"
        )),
        Unlocated::NoSavedPane => refused(format!(
            "Your session has no saved pane in a channel yet. {NAME_IT}"
        )),
        Unlocated::NotShared(_) | Unlocated::Unnamed => refused(NAME_IT),
    })?;
    match view.scope {
        Scope::Channel(id) => Ok(id),
        Scope::Worktree { .. } => Err(refused(format!(
            "Your pane shows in a worktree's own view, not a channel. {NAME_IT}"
        ))),
    }
}

fn no_channel(id: ChannelId) -> ProtocolError {
    refused(format!(
        "No open channel {id}. List the channels with `cagents channel list`"
    ))
}
