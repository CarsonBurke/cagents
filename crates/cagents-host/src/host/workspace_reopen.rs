//! Reopen a managed replacement's workspace without stopping its adopted owners.
use super::{SharedHost, adopt_workspace_after_reopen, open_workspace, service};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);

/// The daemon joins this worker before releasing its saved-state claim.
pub(super) struct Retry {
    begin: Option<mpsc::Sender<()>>,
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Retry {
    pub(super) fn new(host: &SharedHost) -> io::Result<Self> {
        let host = Arc::clone(host);
        let (begin, admitted) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let mut backoff = service::Backoff::new(FIRST_RETRY);
        let mut wait = FIRST_RETRY;
        let mut admitted = Some(admitted);
        let mut published = false;
        let thread = service::spawn("cagents-workspace-reopen", FIRST_RETRY, move || {
            if let Some(admitted) = admitted.take()
                && admitted.recv().is_err()
            {
                return service::Next::Stop;
            }
            thread::park_timeout(wait);
            if stop.load(Ordering::Acquire) {
                return service::Next::Stop;
            }
            if published {
                if host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .startup_recovery()
                    .is_some()
                {
                    // Leave unresolved custody to the ordinary recovery
                    // path. Reopening the database is no proof of ownership.
                    return service::Next::Stop;
                }
                let terminals = super::state::reconcile_reopened_terminal_authority(&host);
                let native = super::chat::reconcile_reopened_authority(&host);
                return match terminals.and(native) {
                    Ok(()) => service::Next::Stop,
                    Err(error) => {
                        wait = backoff.fail().min(MAX_RETRY);
                        tracing::warn!(%error, "cannot publish deferred session authority yet");
                        service::Next::Continue
                    }
                };
            }
            match open_workspace(false, true) {
                Ok((workspace, _)) => {
                    published = adopt_workspace_after_reopen(&host, workspace, &stop);
                    wait = if published {
                        backoff.succeed();
                        Duration::ZERO
                    } else {
                        backoff.fail().min(MAX_RETRY)
                    };
                    service::Next::Continue
                }
                Err(error) => {
                    wait = backoff.fail().min(MAX_RETRY);
                    tracing::warn!(%error, "the shared workspace is still unavailable; retrying");
                    service::Next::Continue
                }
            }
        })?;
        Ok(Self {
            begin: Some(begin),
            cancelled,
            thread: Some(thread),
        })
    }

    pub(super) fn begin(&mut self) {
        if let Some(begin) = self.begin.take() {
            let _ = begin.send(());
        }
    }
}

impl Drop for Retry {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.begin.take();
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}
