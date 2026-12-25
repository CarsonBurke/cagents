//! Starting terminals, and one terminal's input and presentation.

use super::*;
use crate::host::agent_execution::console_operator::{Ends, typing};

pub(super) fn agent_activity(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    // Retained on the wire for existing clients; observation is owned
    // by the daemon and this request only reads its current snapshot.
    let activity = host
        .presentation()
        .surface_handle(client_id, terminal_id)?
        .agent_activity();
    Ok((
        ServerResponse::AgentActivity {
            terminal_id,
            activity,
        },
        Vec::new(),
        false,
    ))
}

pub(super) fn spawn(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
) -> Result<RequestOutcome, ProtocolError> {
    let (session, options, retry) = match request {
        ClientRequest::Spawn { session, options } => (session, options, None),
        ClientRequest::SpawnTerminalRetry {
            capture,
            session,
            options,
        } => (session, options, Some(capture)),
        _ => unreachable!(),
    };
    tracing::debug!(target: "cagents::pane_open", stage = "spawn_received", terminal = %session.id);
    let terminal = if let Some(capture) = retry {
        crate::host::state::spawn_terminal_retry(host, client_id, session, options, &capture)?
    } else {
        spawn_terminal(host, client_id, session, options)?
    };
    HostState::announce_created(host, client_id, terminal.session.id);
    let snapshot = crate::host::state::client_snapshot(host, client_id, terminal.session.id, 0)?;
    let mut extras = snapshot
        .map(|snapshot| ServerMessage::Snapshot {
            terminal_id: terminal.session.id,
            snapshot,
        })
        .into_iter()
        .collect::<Vec<_>>();
    extras.push(ServerMessage::Synchronized {
        terminal_id: terminal.session.id,
        generation: terminal.generation,
        event_sequence: terminal.event_sequence,
    });
    tracing::debug!(target: "cagents::pane_open", stage = "spawn_reply_ready", terminal = %terminal.session.id);
    Ok((ServerResponse::Spawned { terminal }, extras, false))
}

pub(super) fn retry_pending_save(
    host: &SharedHost,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    crate::host::state::retry_pending_terminal_save(host, pane, terminal_id)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn complete_pending(
    host: &SharedHost,
    client_id: ClientId,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
    options: crate::terminal_ipc::TerminalSpawnOptions,
    transcript: Option<&std::path::Path>,
) -> Result<RequestOutcome, ProtocolError> {
    tracing::debug!(target: "cagents::pane_open", stage = "spawn_received", terminal = %terminal_id);
    let terminal = crate::host::state::spawn_pending_terminal(
        host,
        client_id,
        pane,
        terminal_id,
        options,
        transcript,
    )?;
    HostState::announce_created(host, client_id, terminal.session.id);
    let snapshot = crate::host::state::client_snapshot(host, client_id, terminal.session.id, 0)?;
    let mut extras = snapshot
        .map(|snapshot| ServerMessage::Snapshot {
            terminal_id: terminal.session.id,
            snapshot,
        })
        .into_iter()
        .collect::<Vec<_>>();
    extras.push(ServerMessage::Synchronized {
        terminal_id: terminal.session.id,
        generation: terminal.generation,
        event_sequence: terminal.event_sequence,
    });
    Ok((ServerResponse::Spawned { terminal }, extras, false))
}

pub(super) fn detach(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    host.presentation().detach(client_id, terminal_id)?;
    Ok((ServerResponse::Detached, Vec::new(), false))
}

pub(super) fn input(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    bytes: Vec<u8>,
) -> Result<RequestOutcome, ProtocolError> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!("terminal input exceeds the {MAX_INPUT_BYTES}-byte limit"),
            false,
        ));
    }
    let handle = host.presentation().surface_handle(client_id, terminal_id)?;
    let ends = Ends::bytes(&bytes);
    typing(host, client_id, terminal_id, ends, || handle.input(bytes)).map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn paste(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    text: String,
    origin: crate::terminal::PasteOrigin,
) -> Result<RequestOutcome, ProtocolError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!("terminal paste exceeds the {MAX_INPUT_BYTES}-byte limit"),
            false,
        ));
    }
    let handle = host.presentation().surface_handle(client_id, terminal_id)?;
    let ends = Ends::paste(&text);
    let pasted = !text.is_empty();
    typing(host, client_id, terminal_id, ends, || {
        handle.paste(text, origin)
    })
    .map_err(send_error)?;
    if pasted {
        // The worker moves only its own view, which a scrolled client left.
        host.presentation().return_to_bottom(client_id, terminal_id);
    }
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn key(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    input: crate::terminal::KeyInput,
) -> Result<RequestOutcome, ProtocolError> {
    if input
        .text
        .as_ref()
        .is_some_and(|text| text.len() > MAX_INPUT_BYTES)
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!("terminal key text exceeds the {MAX_INPUT_BYTES}-byte limit"),
            false,
        ));
    }
    let handle = host.presentation().surface_handle(client_id, terminal_id)?;
    let ends = Ends::key(&input);
    typing(host, client_id, terminal_id, ends, || handle.key(input)).map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn mouse(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    input: crate::terminal::MouseInput,
) -> Result<RequestOutcome, ProtocolError> {
    if !input.x.is_finite()
        || !input.y.is_finite()
        || input.x < 0.0
        || input.y < 0.0
        || input.screen_width == 0
        || input.screen_height == 0
        || input.cell_width == 0
        || input.cell_height == 0
        || input.screen_width > 65_536
        || input.screen_height > 65_536
        || input.cell_width > 4096
        || input.cell_height > 4096
        || input.x > input.screen_width as f32
        || input.y > input.screen_height as f32
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "terminal mouse coordinates or dimensions are outside supported bounds",
            false,
        ));
    }
    let handle = host.presentation().surface_handle(client_id, terminal_id)?;
    handle.mouse(input).map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn focus(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    focused: bool,
) -> Result<RequestOutcome, ProtocolError> {
    host.presentation()
        .focus_client(client_id, terminal_id, focused)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn set_theme(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    theme: crate::terminal::TerminalTheme,
    minimum_contrast: crate::terminal::TerminalMinimumContrast,
) -> Result<RequestOutcome, ProtocolError> {
    let handle = host.presentation().history_handle(client_id, terminal_id)?;
    handle
        .set_theme(theme, minimum_contrast)
        .map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn search(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    request: u64,
    query: String,
    case_sensitive: bool,
) -> Result<RequestOutcome, ProtocolError> {
    if query.len() > 4096 {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Terminal search query is too long",
            false,
        ));
    }
    let handle = host.presentation().history_handle(client_id, terminal_id)?;
    handle
        .search_for(Some(client_id), request, query, case_sensitive)
        .map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn clear_scrollback(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    let handle = host.presentation().history_handle(client_id, terminal_id)?;
    #[cfg(feature = "development")]
    if reply_fixture::refuse_clear_scrollback() {
        return Err(send_error(crate::terminal::TerminalSendError::Full));
    }
    handle.clear_scrollback().map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn copy_selection(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    request: uuid::Uuid,
    selection: crate::terminal::SearchMatch,
) -> Result<RequestOutcome, ProtocolError> {
    let handle = host.presentation().history_handle(client_id, terminal_id)?;
    handle
        .copy_selection(request, selection)
        .map_err(send_error)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn scroll(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    scroll: TerminalScroll,
) -> Result<RequestOutcome, ProtocolError> {
    if matches!(
        scroll,
        TerminalScroll::Lines(delta) | TerminalScroll::Prompts(delta) if !(-1_000_000..=1_000_000).contains(&delta)
    ) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "terminal scroll delta is outside supported bounds",
            false,
        ));
    }
    host.presentation()
        .scroll_client(client_id, terminal_id, scroll)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn resize(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    size: crate::terminal_ipc::WireTerminalSize,
) -> Result<RequestOutcome, ProtocolError> {
    if size.columns == 0
        || size.rows == 0
        || size.columns > 1000
        || size.rows > 500
        || size.cell_width_px == 0
        || size.cell_height_px == 0
        || size.cell_width_px > 4096
        || size.cell_height_px > 4096
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "terminal dimensions are outside supported bounds",
            false,
        ));
    }
    host.presentation()
        .resize_client(client_id, terminal_id, size.into())?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn set_visibility(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    visibility: TerminalVisibility,
) -> Result<RequestOutcome, ProtocolError> {
    host.presentation()
        .set_visibility(client_id, terminal_id, visibility)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn hibernate(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    host.presentation()
        .set_visibility(client_id, terminal_id, TerminalVisibility::Hibernated)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn resume(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    visible: bool,
) -> Result<RequestOutcome, ProtocolError> {
    let visibility = if visible {
        TerminalVisibility::Visible
    } else {
        TerminalVisibility::Hidden
    };
    host.presentation()
        .set_visibility(client_id, terminal_id, visibility)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn snapshot(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    after_generation: u64,
) -> Result<RequestOutcome, ProtocolError> {
    let snapshot =
        crate::host::state::client_snapshot(host, client_id, terminal_id, after_generation)?;
    Ok((
        ServerResponse::Snapshot {
            terminal_id,
            snapshot,
        },
        Vec::new(),
        false,
    ))
}

pub(super) fn acknowledge_output(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    epoch: u64,
) -> Result<RequestOutcome, ProtocolError> {
    host.presentation()
        .acknowledge_output(client_id, terminal_id, epoch)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn acknowledge_redraw(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    generation: u64,
) -> Result<RequestOutcome, ProtocolError> {
    crate::host::state::acknowledge_redraw(host, client_id, terminal_id, generation)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}
