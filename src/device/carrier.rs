//! Transport boundary for a device window's daemon connections.

use super::shared_ssh::{Admission, Plan};
use super::*;
use std::fs::File;

pub(super) trait Carrier: Send + Sync {
    /// Diagnostic context before a session has been opened.
    fn diagnostics(&self) -> CarrierDiagnostics;

    /// Whether a session may start now, and how. `unattended` is true when no
    /// explicit connection is asking for a dial (such as a `no_start` bridge
    /// or a probe for a silent session). `waiting_since` is when this
    /// transport was first told to wait, while it still is.
    fn admit(
        &self,
        _device: &Device,
        _unattended: bool,
        _waiting_since: Option<std::time::SystemTime>,
    ) -> Admission {
        Admission::Start(Plan::default())
    }

    /// Starts a session as `plan` says.
    fn connect(&self, device: &Device, no_start: bool, plan: Plan) -> Result<Link, StartFailure>;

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

    /// How long the session has to reach the device before it is given up
    /// for another, if it has a limit.
    fn reach_within(&self) -> Option<Duration> {
        None
    }

    /// The session stopped answering, or did not reach the device in time.
    fn unanswered(&mut self) {}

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
