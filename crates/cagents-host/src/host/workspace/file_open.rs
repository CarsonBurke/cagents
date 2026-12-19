//! Opens a file in an editor pane for whoever asks, as `cagents pane open`
//! does: right of the caller's own pane, after the editor panes already
//! beside it, so successive opens read left to right, and without focusing
//! it. A file an editor pane of the channel already shows is shown at the
//! line there instead of opening twice.
//!
//! An agent opens files where it could rename the channel: its own, one
//! showing a pane it controls, or any with Full approvals. The file must
//! lie inside the channel's worktree, as its real path, past every symbolic
//! link, lies. The edit is the `Insert` or `Update` a window would send, and
//! every window applies it as it applies one of its own.
use super::{
    super::agent_execution::terminals::{self, Mover, Reach},
    edit_then_guarded,
    pane_move::{ATTEMPTS, default_pane_width, shows},
    rename::{authorize_channel, denied, refused},
    snapshot,
};
use crate::{
    host::state::{ClientId, SharedHost},
    model::{CardKind, ChannelId, LineReveal, ProjectId, RepositoryView},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    workspace_model::{
        FileOpen, FileOpened, ModelChannel, ModelEdit, WorkspaceModel,
        views::{Change, Pane, Scope, View},
    },
};
use std::path::{Path, PathBuf};

pub(in crate::host) fn open_file(
    host: &SharedHost,
    origin: ClientId,
    request: FileOpen,
) -> Result<FileOpened, ProtocolError> {
    let mover = terminals::mover(host, origin).map_err(|error| {
        if error.message == terminals::NO_LIVE_SESSION {
            denied("Only a live agent session can open files in panes; ask the person")
        } else {
            error
        }
    })?;
    if matches!(
        mover,
        Mover::Agent {
            reach: Reach::Peer,
            ..
        }
    ) {
        return Err(denied(
            "This session runs on a linked computer, and its files aren't on this one, so it can't open them in a pane here",
        ));
    }
    if !request.path.is_absolute() {
        return Err(refused("Name the file by its absolute path"));
    }
    if request.line == Some(0) {
        return Err(refused("Line 0 doesn't exist; lines count from 1"));
    }
    let mut conflicts = 0;
    loop {
        match open_once(host, origin, &mover, &request) {
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
            }
            result => return result,
        }
    }
}

fn open_once(
    host: &SharedHost,
    origin: ClientId,
    mover: &Mover,
    request: &FileOpen,
) -> Result<FileOpened, ProtocolError> {
    let model = snapshot(host, None)?;
    let (channel, beside) = destination(&model, mover, request.channel)?;
    authorize_channel(host, mover, &model, channel.id, "OpenFile", |id| {
        format!(
            "Channel {id} shows no pane of this session or the terminals and agents it started, so this agent can't open files in it. Open the file in your own channel, or message a session there with `cagents send`"
        )
    })?;
    let worktree = channel
        .checkout
        .clone()
        .unwrap_or_else(|| crate::workspace_model::primary_checkout(&channel.repository).into());
    let (file, relative) = confine(&request.path, &worktree)?;
    let scope = Scope::Channel(channel.id);
    let view = model.views.iter().find(|view| view.scope == scope);
    let reveal = request.line.map(|line| LineReveal {
        line,
        request: uuid::Uuid::new_v4(),
    });
    let shown = view.and_then(|view| view.panes.iter().find(|pane| shows_file(pane, &file)));
    let (edit, id, opened) = match shown {
        Some(found) => {
            let mut revealed = found.clone();
            if let (CardKind::Repository(editor), Some(reveal)) = (&mut revealed.kind, reveal) {
                editor.reveal = Some(reveal);
            }
            if revealed == *found {
                return Ok(FileOpened {
                    pane: found.clone(),
                    channel: channel.clone(),
                    path: relative,
                    opened: false,
                    sequence: model.sequence,
                });
            }
            let view = view.expect("the pane was found in the view");
            (
                ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: view.revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        before: found.clone(),
                        pane: revealed,
                    },
                },
                found.id,
                false,
            )
        }
        None => {
            let id = crate::model::CardId::new();
            let title = relative
                .file_name()
                .and_then(|name| crate::names::normalize_card_name(&name.to_string_lossy()))
                .unwrap_or_else(|| "File".into());
            let pane = Pane {
                id,
                title,
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: default_pane_width(),
                // Each window gives the pane its own project for the
                // repository, as it does every shared repository pane.
                kind: CardKind::Repository(RepositoryView {
                    project: ProjectId::from_uuid(uuid::Uuid::nil()),
                    repository: channel.repository.clone(),
                    worktree: worktree.clone(),
                    selected_file: Some(relative.clone()),
                    reveal,
                }),
                scope: None,
            };
            let before = view.and_then(|view| {
                let index = after_editors(view, beside?)?;
                view.panes.get(index + 1).map(|pane| pane.id)
            });
            (
                ModelEdit::ChangeView {
                    scope: scope.clone(),
                    expected_revision: view.map_or(0, |view| view.revision),
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Insert { pane, before },
                },
                id,
                true,
            )
        }
    };
    let (applied, (pane, channel)) = edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| {
            let model = registry.model().map_err(super::unavailable)?;
            let pane = model
                .views
                .iter()
                .find(|view| view.scope == scope)
                .and_then(|view| view.panes.iter().find(|pane| pane.id == id))
                .cloned();
            let channel = model.channel(channel.id).cloned();
            Ok((pane, channel))
        },
    )?;
    let (Some(pane), Some(channel)) = (pane, channel) else {
        return Err(refused("The pane closed as the file opened"));
    };
    Ok(FileOpened {
        pane,
        channel,
        path: relative,
        opened,
        sequence: applied.receipt.sequence,
    })
}

/// The channel the file opens in, and the caller's own pane there, which the
/// new pane opens beside.
fn destination<'a>(
    model: &'a WorkspaceModel,
    mover: &Mover,
    channel: Option<ChannelId>,
) -> Result<(&'a ModelChannel, Option<crate::model::CardId>), ProtocolError> {
    let showing = mover.own_session().map_or_else(Vec::new, |session| {
        model
            .views
            .iter()
            .flat_map(|view| {
                view.panes
                    .iter()
                    .filter(move |pane| shows(pane, session))
                    .map(move |pane| (&view.scope, pane.id))
            })
            .collect::<Vec<_>>()
    });
    let id = match (channel, showing.as_slice()) {
        (Some(id), _) => id,
        (None, [(Scope::Channel(id), _)]) => *id,
        (None, [(Scope::Worktree { .. }, _)]) => {
            return Err(refused(
                "Your pane shows in a worktree's own view, not a channel. Name a channel with `--channel CHANNEL`",
            ));
        }
        (None, []) if mover.own_session().is_none() => {
            return Err(refused(
                "Name the channel: `cagents pane open PATH --channel CHANNEL`. List the channels with `cagents channel list`",
            ));
        }
        (None, []) => {
            return Err(refused(
                "Your session has no saved pane in a channel yet, so the file has nowhere to open beside it. Name a channel with `--channel CHANNEL`",
            ));
        }
        (None, _) => {
            return Err(refused(
                "Your session shows in more than one saved pane. Name the channel to open the file in with `--channel CHANNEL`",
            ));
        }
    };
    let channel = model
        .channel(id)
        .filter(|channel| !channel.internal)
        .ok_or_else(|| {
            refused(format!(
                "No open channel {id}. List the channels with `cagents channel list`"
            ))
        })?;
    let beside = showing
        .into_iter()
        .find(|(scope, _)| **scope == Scope::Channel(id))
        .map(|(_, pane)| pane);
    Ok((channel, beside))
}

/// The index after which a new editor pane opens in `view`: past the pane
/// `beside` and the editor panes directly right of it. `None` opens it at
/// the end.
fn after_editors(view: &View, beside: crate::model::CardId) -> Option<usize> {
    let index = view.panes.iter().position(|pane| pane.id == beside)?;
    Some(
        index
            + view.panes[index + 1..]
                .iter()
                .take_while(|pane| editor_file(pane).is_some())
                .count(),
    )
}

/// The file an editor pane shows, as its worktree and selected file name it.
fn editor_file(pane: &Pane) -> Option<PathBuf> {
    match &pane.kind {
        CardKind::Repository(RepositoryView {
            worktree,
            selected_file: Some(file),
            ..
        }) => Some(worktree.join(file)),
        _ => None,
    }
}

/// Whether `pane` is an editor pane showing `file`, a real path.
fn shows_file(pane: &Pane, file: &Path) -> bool {
    editor_file(pane)
        .and_then(|shown| std::fs::canonicalize(shown).ok())
        .is_some_and(|shown| shown == file)
}

/// `path` as the real file it names inside `worktree`, and relative to it.
fn confine(path: &Path, worktree: &Path) -> Result<(PathBuf, PathBuf), ProtocolError> {
    let shown = path.display();
    let root = std::fs::canonicalize(worktree).map_err(|_| {
        refused(format!(
            "The channel's worktree {} is missing, so no file opens there",
            worktree.display()
        ))
    })?;
    let file = std::fs::canonicalize(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            refused(format!(
                "There is no file at {shown}. Check the path; a relative path is read from the current directory"
            ))
        } else {
            refused(format!("Can't read {shown}: {error}"))
        }
    })?;
    let relative = file
        .strip_prefix(&root)
        .map_err(|_| {
            refused(format!(
                "{shown} leads to {}, outside this channel's worktree {}, so it can't open in a pane there. Open a file inside the worktree",
                file.display(),
                worktree.display()
            ))
        })?
        .to_path_buf();
    let metadata = std::fs::metadata(&file)
        .map_err(|error| refused(format!("Can't read {shown}: {error}")))?;
    if metadata.is_dir() {
        return Err(refused(format!(
            "{shown} is a folder. Name a file inside it"
        )));
    }
    if !metadata.is_file() || relative.as_os_str().is_empty() {
        return Err(refused(format!("{shown} isn't a file an editor can open")));
    }
    Ok((file, relative))
}
