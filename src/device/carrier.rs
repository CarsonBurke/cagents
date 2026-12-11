//! Transport boundary for a device window's daemon connections.

use super::shared_ssh::{Admission, DialLock};
use super::*;
use std::fs::File;

pub(super) trait Carrier: Send + Sync {
    /// Diagnostic context before a session has been opened.
    fn diagnostics(&self) -> CarrierDiagnostics;

    /// Whether a session may start now. `waited` is how long this transport
    /// has been told to wait.
    fn admit(&self, _device: &Device, _no_start: bool, _waited: Duration) -> Admission {
        Admission::Start(None)
    }

    /// Starts a session, holding `dial` if admitted with it. Unless `shared`,
    /// it uses no connection shared with other sessions, as after one stopped
    /// answering.
    fn connect(
        &self,
        device: &Device,
        no_start: bool,
        shared: bool,
        dial: Option<DialLock>,
    ) -> Result<Link, StartFailure>;

    /// A session stopped answering.
    fn unanswered(&self, _device: &Device) {}

    /// Used only when this carrier reports that its peer needs the
    /// per-connection bridge.
    fn forward_legacy(&self, _transport: &Arc<Transport>, _stream: UnixStream) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn close_bridge(&self, _transport: &Transport) {}
}

/// A pollable duplex byte stream. A carrier can supply separate pipes or
/// two handles to the same socket. Both handles close before teardown.
pub(super) struct Link {
    pub(super) input: File,
    pub(super) output: File,
    pub(super) diagnostics: CarrierDiagnostics,
    pub(super) peer_reached: bool,
    pub(super) lifecycle: Box<dyn LinkLifecycle>,
}

/// Owns any resources that outlive the stream handles. Dropping it must
/// also clean up a link that could not finish setup.
pub(super) trait LinkLifecycle: Send {
    fn start_diagnostics(&mut self, _status: &Arc<StreamStatus>) -> io::Result<()> {
        Ok(())
    }

    /// The device answered the session's greeting.
    fn greeted(&mut self) {}

    /// Whether teardown has settled. Return promptly while waiting for the
    /// peer, or stop it immediately when the window cancels or times out.
    fn poll_end(&mut self, _force: bool) -> bool {
        true
    }

    /// Collect the diagnostics before closing any waiting daemon streams.
    fn finish(
        self: Box<Self>,
        transport: &Transport,
        status: &StreamStatus,
        greeting: Greeting,
    ) -> LinkEnd;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Greeting {
    Pending,
    Incompatible,
    Accepted,
}

pub(super) enum LinkEnd {
    Legacy,
    Failed(StreamFailure),
}

#[derive(Debug)]
pub(super) struct StartFailure {
    pub(super) carrier: CarrierDiagnostics,
    pub(super) error: io::Error,
}

impl StartFailure {
    pub(super) fn failure(&self, device: &Device) -> StreamFailure {
        if let Some(reason) = self
            .error
            .get_ref()
            .and_then(|error| error.downcast_ref::<UnreachableReason>())
        {
            return StreamFailure {
                unreachable: Some(reason.clone()),
                ..StreamFailure::default()
            };
        }
        let error = &self.error;
        let diagnostic = match self.carrier {
            CarrierDiagnostics::Ssh => format!("Could not start SSH to {}: {error}", device.host),
            CarrierDiagnostics::Peer(_) => format!("Could not connect to {}: {error}", device.name),
        };
        StreamFailure {
            diagnostic: Some(diagnostic),
            ..StreamFailure::default()
        }
    }
}
