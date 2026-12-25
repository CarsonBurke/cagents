//! Check the running Antigravity actor's account without sending a prompt.
use super::{Event, ProcessSpec};
use crate::account::{
    probe::{AntigravitySignInCheck, AntigravitySignInLaunch},
    scope::LaunchAccountScope,
};
use std::{io::Write as _, os::unix::net::UnixStream, path::Path, sync::Arc};

/// What the chat says when the check settles nothing. The check is stricter
/// than the agent, which may well take the next message.
pub(super) const UNCONFIRMED: &str = "This sign-in couldn't be confirmed. Send a message to try it";

pub(super) struct Probe {
    launch: Arc<AntigravitySignInLaunch>,
    wake: UnixStream,
    pending: Option<Pending>,
}

struct Pending {
    failure: String,
    result: crossbeam_channel::Receiver<Result<(), String>>,
    _check: AntigravitySignInCheck,
}

impl Probe {
    pub(super) fn new(
        spec: &ProcessSpec,
        scope: &LaunchAccountScope,
        wake: &UnixStream,
    ) -> Result<Self, String> {
        let selected_home =
            crate::agent::antigravity::selected_home(&spec.arguments)?.map(Path::to_path_buf);
        Ok(Self {
            launch: Arc::new(AntigravitySignInLaunch {
                scope: scope.clone(),
                program: spec.program.clone(),
                working_directory: spec.working_directory.clone(),
                environment: spec.environment.clone(),
                selected_home,
            }),
            wake: wake.try_clone().map_err(|error| error.to_string())?,
            pending: None,
        })
    }

    pub(super) fn start(&mut self, failure: String, version: &str) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("Antigravity is already checking its sign-in".into());
        }
        let mut wake = self.wake.try_clone().map_err(|error| error.to_string())?;
        let (send, result) = crossbeam_channel::bounded(1);
        let check = self.launch.check(version, move |outcome| {
            if send.send(outcome).is_ok() {
                // A full wake pipe already has a queued notification.
                let _ = wake.write(&[1]);
            }
        })?;
        self.pending = Some(Pending {
            failure,
            result,
            _check: check,
        });
        Ok(())
    }

    pub(super) fn completed(&mut self) -> Option<Event> {
        let result = match self.pending.as_ref()?.result.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Err("Antigravity's sign-in check stopped without a reply".into())
            }
        };
        let failure = self.pending.take()?.failure;
        Some(match result {
            Ok(()) => Event::LoginRecovered { failure },
            Err(detail) => {
                tracing::debug!(%detail, "Antigravity sign-in could not be confirmed");
                Event::LoginVerificationFailed {
                    failure,
                    detail: UNCONFIRMED.into(),
                }
            }
        })
    }

    pub(super) fn cancel(&mut self) {
        self.pending = None;
    }
}
