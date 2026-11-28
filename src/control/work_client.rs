use super::*;
use crate::work::{Board, Column, ConversationPullRequests, ItemKey, Request, Response, Scope};

/// How long a board may wait on its first scan or a fresh rescan, on top of
/// the daemon's own bound for each.
pub const BOARD_TIMEOUT: Duration = Duration::from_secs(15);
pub const FRESH_BOARD_TIMEOUT: Duration = Duration::from_secs(30);

impl ControlClient {
    pub fn work(&mut self, request: Request, timeout: Duration) -> Result<Response, ControlError> {
        match self.request_with_deadline(ClientRequest::Work(request), Instant::now() + timeout)? {
            ServerResponse::Work(response) => Ok(response),
            response => Err(unexpected_response("Work board", &response)),
        }
    }

    /// Rescans every open project and polls GitHub, waiting within the
    /// daemon's bound for the board those produce. A watching connection is
    /// sent that board as well.
    pub fn refresh_work_board(&mut self) -> Result<(), ControlError> {
        self.work(
            Request::Board {
                scope: Scope::All,
                fresh: true,
            },
            FRESH_BOARD_TIMEOUT,
        )
        .map(drop)
    }

    /// Pins the card `item` (its storage key, a branch name or a worktree
    /// path) of the project `repository` to `column`, or unpins it.
    pub fn pin_work_card(
        &mut self,
        repository: PathBuf,
        item: String,
        column: Option<Column>,
    ) -> Result<(), ControlError> {
        self.work(
            Request::Pin {
                scope: Scope::Project(repository),
                item,
                column,
            },
            BOARD_TIMEOUT,
        )
        .map(drop)
    }

    /// Pins the exact card selected on the board.
    pub fn pin_work_card_exact(
        &mut self,
        repository: PathBuf,
        key: ItemKey,
        column: Option<Column>,
    ) -> Result<u64, ControlError> {
        self.work(
            Request::PinCard {
                repository,
                key,
                column,
            },
            BOARD_TIMEOUT,
        )
        .and_then(|response| match response {
            Response::PinSaved { through_revision } => Ok(through_revision),
            _ => Err(unexpected_response(
                "Pin Work card",
                &ServerResponse::Work(response),
            )),
        })
    }

    /// Subscribes this connection to the Work board and returns it, with the
    /// revision later boards from [`Self::next_work_board`] supersede.
    pub fn watch_work(&mut self) -> Result<(u64, Board), ControlError> {
        match self
            .request_with_deadline(ClientRequest::WatchWork, Instant::now() + BOARD_TIMEOUT)?
        {
            ServerResponse::Work(Response::Watching { revision, board }) => Ok((revision, *board)),
            response => Err(unexpected_response("a Work board subscription", &response)),
        }
    }

    /// Blocks until the daemon sends a board newer than `revision`.
    ///
    /// A board change has no deadline, so this drops the read timeout rather
    /// than polling: a timeout expiring mid-frame would desynchronize the
    /// stream, and a subscribed connection issues no further requests.
    pub fn next_work_board(&mut self, revision: u64) -> Result<(u64, Board), ControlError> {
        if let Some((observed, board)) = self.observed_work.take()
            && observed > revision
        {
            return Ok((observed, *board));
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::WorkBoard {
                    revision: observed,
                    board,
                } if observed > revision => return Ok((observed, *board)),
                // The daemon is about to close this connection. Reporting it as
                // a closed connection is what makes a watcher reconnect and
                // resubscribe to the successor's board.
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }
}

impl ControlClient {
    /// Subscribes this connection to the pull requests `conversation`
    /// worked on or mentioned, and returns them with the revision later
    /// lists from [`Self::next_conversation_pull_requests`] supersede.
    pub fn watch_conversation_pull_requests(
        &mut self,
        conversation: TerminalId,
    ) -> Result<(u64, ConversationPullRequests), ControlError> {
        match self.request_with_deadline(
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

    /// Blocks until the daemon sends a list newer than `revision`, as
    /// [`Self::next_work_board`] does for boards.
    pub fn next_conversation_pull_requests(
        &mut self,
        revision: u64,
    ) -> Result<(u64, ConversationPullRequests), ControlError> {
        if let Some((observed, pull_requests)) = self.observed_conversation.take()
            && observed > revision
        {
            return Ok((observed, *pull_requests));
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::ConversationPullRequests {
                    revision: observed,
                    pull_requests,
                    ..
                } if observed > revision => return Ok((observed, *pull_requests)),
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }
}
