//! Work board requests and subscriptions over an authenticated control connection.
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use cagents::{
    control::{ControlClient, ControlError, unexpected_response},
    model::TerminalId,
    terminal_ipc::{ClientRequest, ServerMessage, ServerResponse},
    work::{Board, Column, ConversationPullRequests, ItemKey, Request, Response, Scope},
};

/// How long a board may wait on its first scan or a fresh rescan, on top of
/// the daemon's own bound for each.
pub const BOARD_TIMEOUT: Duration = Duration::from_secs(15);
pub const FRESH_BOARD_TIMEOUT: Duration = Duration::from_secs(30);

pub fn request(
    client: &mut ControlClient,
    request: Request,
    timeout: Duration,
) -> Result<Response, ControlError> {
    match client.request_with_deadline(ClientRequest::Work(request), Instant::now() + timeout)? {
        ServerResponse::Work(response) => Ok(response),
        response => Err(unexpected_response("Work board", &response)),
    }
}

/// Rescans every open project and polls for pull requests. Watching
/// connections receive the resulting board as well.
pub fn refresh_work_board(client: &mut ControlClient) -> Result<(), ControlError> {
    request(
        client,
        Request::Board {
            scope: Scope::All,
            fresh: true,
        },
        FRESH_BOARD_TIMEOUT,
    )
    .map(drop)
}

/// Pins the exact card selected on the board and returns the saved revision.
pub fn pin_work_card(
    client: &mut ControlClient,
    repository: PathBuf,
    key: ItemKey,
    column: Option<Column>,
) -> Result<u64, ControlError> {
    match request(
        client,
        Request::PinCard {
            repository,
            key,
            column,
        },
        BOARD_TIMEOUT,
    )? {
        Response::PinSaved { through_revision } => Ok(through_revision),
        response => Err(unexpected_response(
            "Pin Work card",
            &ServerResponse::Work(response),
        )),
    }
}

/// Subscribes this connection to the Work board and returns its current revision.
pub fn watch_work(client: &mut ControlClient) -> Result<(u64, Board), ControlError> {
    match client.request_with_deadline(ClientRequest::WatchWork, Instant::now() + BOARD_TIMEOUT)? {
        ServerResponse::Work(Response::Watching { revision, board }) => Ok((revision, *board)),
        response => Err(unexpected_response("a Work board subscription", &response)),
    }
}

/// Blocks until the daemon sends a board newer than `revision`.
pub fn next_work_board(
    client: &mut ControlClient,
    revision: u64,
) -> Result<(u64, Board), ControlError> {
    if let Some((observed, board)) = client.take_work_board_update()
        && observed > revision
    {
        return Ok((observed, *board));
    }
    client.next_subscription_event(|message| match message {
        ServerMessage::WorkBoard {
            revision: observed,
            board,
        } if observed > revision => Some((observed, *board)),
        _ => None,
    })
}

/// Subscribes this connection to the pull requests `conversation` worked on
/// or mentioned and returns the current revision of its list.
pub fn watch_conversation_pull_requests(
    client: &mut ControlClient,
    conversation: TerminalId,
) -> Result<(u64, ConversationPullRequests), ControlError> {
    match client.request_with_deadline(
        ClientRequest::WatchConversationPullRequests { conversation },
        Instant::now() + BOARD_TIMEOUT,
    )? {
        ServerResponse::Work(Response::WatchingConversation {
            revision,
            pull_requests,
        }) => Ok((revision, *pull_requests)),
        response => Err(unexpected_response(
            "a conversation's pull requests",
            &response,
        )),
    }
}

/// Blocks until the daemon sends a list newer than `revision`.
pub fn next_conversation_pull_requests(
    client: &mut ControlClient,
    revision: u64,
) -> Result<(u64, ConversationPullRequests), ControlError> {
    if let Some((observed, pull_requests)) = client.take_conversation_pull_request_update()
        && observed > revision
    {
        return Ok((observed, *pull_requests));
    }
    client.next_subscription_event(|message| match message {
        ServerMessage::ConversationPullRequests {
            revision: observed,
            pull_requests,
            ..
        } if observed > revision => Some((observed, *pull_requests)),
        _ => None,
    })
}
