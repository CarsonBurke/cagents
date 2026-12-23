//! The workspace model, its panes and their browsers.

use super::*;

pub(super) fn watch_model(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<RequestOutcome, ProtocolError> {
    let (model, closed) = crate::host::workspace::subscriber_snapshot(host, Some(client_id))?;
    Ok((
        ServerResponse::WorkspaceSnapshot { model, closed },
        Vec::new(),
        false,
    ))
}

pub(super) fn read_model(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    let model = crate::host::workspace::snapshot(host, None)?;
    Ok((ServerResponse::WorkspaceModel { model }, Vec::new(), false))
}

pub(super) fn read_metadata(
    host: &SharedHost,
    client_id: ClientId,
    query: crate::workspace_model::metadata::Query,
) -> Result<RequestOutcome, ProtocolError> {
    let metadata = crate::host::workspace::metadata(host, Some(client_id), query)?;
    Ok((
        ServerResponse::WorkspaceMetadata(metadata),
        Vec::new(),
        false,
    ))
}

pub(super) fn read_snapshot(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    let (model, closed) = crate::host::workspace::subscriber_snapshot(host, None)?;
    Ok((
        ServerResponse::WorkspaceSnapshot { model, closed },
        Vec::new(),
        false,
    ))
}

pub(super) fn read_view(
    host: &SharedHost,
    scope: crate::workspace_model::views::Scope,
) -> Result<RequestOutcome, ProtocolError> {
    let (view, sequence) = crate::host::workspace::view(host, &scope)?;
    Ok((
        ServerResponse::WorkspaceView { view, sequence },
        Vec::new(),
        false,
    ))
}

pub(super) fn apply_edit(
    host: &SharedHost,
    client_id: ClientId,
    edit: crate::workspace_model::ModelEdit,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome, ProtocolError> {
    #[cfg(debug_assertions)]
    if matches!(
        edit,
        crate::workspace_model::ModelEdit::OpenProject { .. }
            | crate::workspace_model::ModelEdit::ReopenProject { .. }
    ) {
        crate::host::fixture_hold::hold_project_open();
    }
    let receipt = match edit {
        edit @ (crate::workspace_model::ModelEdit::OpenProject { .. }
        | crate::workspace_model::ModelEdit::ReopenProject { .. }) => {
            crate::host::workspace::open_project(host, client_id, edit, || {
                stream.is_some_and(|stream| request_abandoned(stream, false))
            })?
        }
        edit => crate::host::workspace::edit_delta(host, client_id, edit)?,
    };
    crate::daemon::wake();
    Ok((ServerResponse::WorkspaceEdit(receipt), Vec::new(), false))
}

pub(super) fn move_pane(
    host: &SharedHost,
    client_id: ClientId,
    pane: Option<crate::model::CardId>,
    destination: crate::workspace_model::PaneDestination,
    operation: uuid::Uuid,
) -> Result<RequestOutcome, ProtocolError> {
    let moved = crate::host::workspace::move_pane(host, client_id, pane, destination, operation)?;
    crate::daemon::wake();
    Ok((ServerResponse::PaneMoved(moved), Vec::new(), false))
}

pub(super) fn rename(
    host: &SharedHost,
    client_id: ClientId,
    target: crate::workspace_model::RenameTarget,
    name: String,
) -> Result<RequestOutcome, ProtocolError> {
    let renamed = crate::host::workspace::rename(host, client_id, target, &name)?;
    crate::daemon::wake();
    Ok((ServerResponse::Renamed(renamed), Vec::new(), false))
}

pub(super) fn open_file(
    host: &SharedHost,
    client_id: ClientId,
    request: crate::workspace_model::FileOpen,
) -> Result<RequestOutcome, ProtocolError> {
    let opened = crate::host::workspace::open_file(host, client_id, request)?;
    crate::daemon::wake();
    Ok((
        ServerResponse::FileOpened(Box::new(opened)),
        Vec::new(),
        false,
    ))
}

pub(super) fn relay_browser(
    host: &SharedHost,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome, ProtocolError> {
    let socket = take_relay_socket(stream)?;
    crate::host::browser_cdp::relay(host, socket)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
    Ok((
        ServerResponse::Browser(crate::browser_agent::Reply::Relaying),
        Vec::new(),
        false,
    ))
}

pub(super) fn browser(
    host: &SharedHost,
    client_id: ClientId,
    request: crate::browser_agent::Request,
) -> Result<RequestOutcome, ProtocolError> {
    let reply = crate::host::workspace::browser(host, client_id, request)?;
    crate::daemon::wake();
    Ok((ServerResponse::Browser(reply), Vec::new(), false))
}

pub(super) fn edit_model(
    host: &SharedHost,
    client_id: ClientId,
    edit: crate::workspace_model::ModelEdit,
) -> Result<RequestOutcome, ProtocolError> {
    let model = crate::host::workspace::edit(host, client_id, edit)?;
    crate::daemon::wake();
    Ok((ServerResponse::WorkspaceModel { model }, Vec::new(), false))
}
