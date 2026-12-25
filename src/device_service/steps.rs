//! One connection to the selected device for steps that follow one another.
//!
//! Before a device hears the first question on a new connection, three round
//! trips have gone: opening it, the handshake, and saying who asks. A commit
//! of everything and a new worktree each ask several things in turn, each as
//! soon as the last is answered, so only the first of them needs to wait for
//! that.
//!
//! The steps change things, so none is ever sent again: one whose answer is
//! lost fails as it would on a connection of its own.

use super::{Operation, Reply, Unanswered};
use crate::{
    control::{ControlClient, ControlError},
    process::CancellationToken,
    terminal_ipc::{ProtocolErrorCode, named},
};
use std::time::{Duration, Instant};

/// Holds the connection between one step and the next, but only after an
/// answer: a step that fails takes the connection with it.
#[derive(Default)]
pub struct Steps {
    client: Option<ControlClient>,
}

impl Steps {
    /// The connection the last step left here, or the one `connect` makes if
    /// it left none or its daemon has closed it since. Only [`Self::keep`]
    /// puts it back.
    pub(super) fn take<E>(
        &mut self,
        connect: impl FnOnce() -> Result<ControlClient, E>,
    ) -> Result<ControlClient, E> {
        self.client
            .take()
            .filter(ControlClient::is_quiet)
            .map_or_else(connect, Ok)
    }

    /// Leaves `client`, whose every request was answered, for the next step.
    pub(super) fn keep(&mut self, client: ControlClient) {
        self.client = Some(client);
    }

    /// [`request_for_reader`](super::request_for_reader) as one of the steps.
    pub fn request_for_reader(&mut self, operation: Operation) -> Result<Reply, String> {
        let mut client = self.take(|| connect(super::reader_message))?;
        let reply = client
            .device_operation(operation)
            .map_err(super::reader_message)?;
        self.keep(client);
        Ok(reply)
    }

    /// Asks the selected daemon for a named operation. `cancel` closes the
    /// connection, so the step after a cancelled one has a new one. `cannot`
    /// is what a daemon without the operation can't do, as
    /// [`device_outdated`](super::device_outdated) says it.
    pub(crate) fn request_named<R: named::Operation>(
        &mut self,
        request: R,
        within: Duration,
        cancel: &CancellationToken,
        cannot: &str,
    ) -> Result<R::Reply, Unanswered> {
        let connect = || {
            connect(super::read_failure).map_err(|error| Unanswered::Unreached(error.to_string()))
        };
        self.request_named_over(connect, request, within, cancel, cannot)
    }

    pub(super) fn request_named_over<R: named::Operation>(
        &mut self,
        connect: impl FnOnce() -> Result<ControlClient, Unanswered>,
        request: R,
        within: Duration,
        cancel: &CancellationToken,
        cannot: &str,
    ) -> Result<R::Reply, Unanswered> {
        let mut client = self.take(connect)?;
        // Preparing a checkout asks through here, so the pane knows whether it
        // can offer to cancel one by the time it offers one.
        super::repository_change::learn(&client);
        match client.request_named_unless(request, Instant::now() + within, cancel) {
            Ok(Some(reply)) => {
                // Cancelling may have closed it just as the answer came.
                if !cancel.is_cancelled() {
                    self.keep(client);
                }
                Ok(reply)
            }
            Ok(None) => Err(Unanswered::Outdated(super::device_outdated(
                crate::device::selected().map(|device| device.name.as_str()),
                cannot,
            ))),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message,
                ..
            }) => Err(Unanswered::Refused(message)),
            Err(error) => Err(Unanswered::Unreached(
                super::read_failure(error).to_string(),
            )),
        }
    }
}

/// An authenticated connection to the selected daemon.
pub(super) fn connect<E: From<String>>(
    describe: impl FnMut(ControlError) -> E,
) -> Result<ControlClient, E> {
    super::connect_described(
        crate::agent_execution::Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
        super::ready_client,
        describe,
    )
}
