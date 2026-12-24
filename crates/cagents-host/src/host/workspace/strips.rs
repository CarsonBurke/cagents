//! Moves the panes of a checkout's worktree strips into its channel when a
//! window asks for that channel.
//!
//! The daemon retires the strips it finds when it starts (`worktree_repair`).
//! A window reopened after that can still seed one with panes it alone had
//! saved. Each pane moves as a person's drag moves it, so every window sees it
//! go, and it is in the strip or the channel at every point in between.
use super::{edit_delta, pane_move::ATTEMPTS, view, writer};
use crate::{
    host::{
        model::strip_checkout,
        state::{ClientId, SharedHost},
    },
    model::ChannelId,
    terminal_ipc::ProtocolErrorCode,
    workspace_model::{
        ModelEdit,
        views::{Change, Scope},
    },
};
use std::{collections::HashSet, path::Path};

/// The channel is the answer whether or not every pane could move: one that
/// can't stays in its strip, which still opens.
pub(super) fn move_into(
    host: &SharedHost,
    origin: ClientId,
    repository: &Path,
    checkout: Option<&Path>,
    channel: ChannelId,
) {
    let listed = writer(host)
        .map_err(|error| error.message)
        .and_then(|writer| {
            let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
            registry.strip_paths(repository)
        });
    let paths = match listed {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!(%error, "could not read a project's worktree strips");
            return;
        }
    };
    for path in paths {
        // Reads Git's files, so not while the writer is held.
        if strip_checkout(repository, &path).as_deref() != checkout {
            continue;
        }
        let strip = Scope::Worktree {
            repository: repository.to_path_buf(),
            path,
        };
        move_strip(host, origin, &strip, channel);
    }
}

fn move_strip(host: &SharedHost, origin: ClientId, strip: &Scope, channel: ChannelId) {
    let mut kept = HashSet::new();
    let mut conflicts = 0;
    loop {
        let current = match view(host, strip) {
            Ok((Some(current), _)) => current,
            Ok((None, _)) => return,
            Err(error) => {
                tracing::warn!(?strip, error = %error.message, "could not read a worktree strip");
                return;
            }
        };
        let Some(pane) = current.panes.iter().find(|pane| !kept.contains(&pane.id)) else {
            return;
        };
        let moved = edit_delta(
            host,
            origin,
            ModelEdit::ChangeView {
                scope: strip.clone(),
                expected_revision: current.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: Scope::Channel(channel),
                    before: None,
                },
            },
        );
        match moved {
            Ok(_) => conflicts = 0,
            // Another edit came between the read and the move.
            Err(error)
                if error.code == ProtocolErrorCode::ViewConflict && conflicts + 1 < ATTEMPTS =>
            {
                conflicts += 1;
            }
            Err(error) => {
                tracing::warn!(pane = %pane.id, error = %error.message, "a worktree strip's pane was left in place");
                kept.insert(pane.id);
                conflicts = 0;
            }
        }
    }
}
