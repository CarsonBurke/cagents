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
const WORKER: &str = "cagents-workspace-reopen";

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
        let thread = thread::Builder::new().name(WORKER.into()).spawn(move || {
            if admitted.recv().is_err() {
                return;
            }
            let mut backoff = service::Backoff::new(FIRST_RETRY);
            let mut wait = FIRST_RETRY;
            loop {
                thread::park_timeout(wait);
                if stop.load(Ordering::Acquire) || crate::daemon::termination_requested() {
                    break;
                }
                match service::attempt(WORKER, || reopen_step(&host, &stop)) {
                    Ok(Step::Finished) => break,
                    Ok(Step::Reopened) => {
                        backoff.succeed();
                        wait = Duration::ZERO;
                    }
                    Ok(Step::AwaitingAdmission) => wait = backoff.fail().min(MAX_RETRY),
                    Err(error) => {
                        wait = backoff.fail().min(MAX_RETRY);
                        tracing::warn!(%error, "workspace reopening work is still pending; retrying");
                    }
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

enum Step {
    Reopened,
    AwaitingAdmission,
    Finished,
}

fn reopen_step(host: &SharedHost, stop: &AtomicBool) -> Result<Step, String> {
    let reopening = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // Reopening the database is no proof of ownership. Leave unresolved
        // custody to the ordinary recovery path once writers are available.
        if state.is_shutting_down()
            || (!state.workspace_reopening && state.startup_recovery().is_some())
        {
            return Ok(Step::Finished);
        }
        state.workspace_reopening
    };
    if reopening {
        let (workspace, _) = open_workspace(false, true, super::UnopenedWorkspace::Left)
            .map_err(|error| error.to_string())?;
        return Ok(if !adopt_workspace_after_reopen(host, workspace, stop) {
            Step::AwaitingAdmission
        } else if super::workspace_reopening(host) {
            // Shutdown won admission before the writers were installed.
            Step::Finished
        } else {
            Step::Reopened
        });
    }
    let terminals = super::state::reconcile_reopened_terminal_authority(host);
    let native = super::chat::reconcile_reopened_authority(host);
    terminals.and(native).map(|()| Step::Finished)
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
