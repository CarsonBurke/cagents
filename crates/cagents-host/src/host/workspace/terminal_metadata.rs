//! Publishes live terminals' self-reported metadata (`resume_hint` and
//! `transcript_path`) to the shared workspace view, even with no attached
//! window.
use super::{unavailable, writer};
use crate::{
    host::{model::EditError, service, state::SharedHost},
    model::TerminalId,
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Clone)]
pub(in crate::host) struct Updates {
    pending: Arc<Mutex<BTreeSet<TerminalId>>>,
    /// Set, with `pending`'s lock held, while a step works on what it took.
    #[cfg(test)]
    working: Arc<AtomicBool>,
    wake: crossbeam_channel::Sender<()>,
}

impl Updates {
    pub(in crate::host) fn offer(&self, terminal: TerminalId) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(terminal);
        let _ = self.wake.try_send(());
    }

    /// Whether nothing offered is waiting or being worked on.
    #[cfg(test)]
    pub(in crate::host) fn idle(&self) -> bool {
        let pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending.is_empty() && !self.working.load(Ordering::Acquire)
    }
}

/// How long names the disk had no room for wait before they are tried again:
/// a full disk may stay full for hours.
pub(super) const FULL_DISK_WAIT: Duration = Duration::from_secs(5);

pub(in crate::host) fn install(host: &SharedHost) {
    if host.services().workspace_registry().is_none() {
        return;
    }
    let live: BTreeSet<TerminalId> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.terminals.keys().copied().collect()
    };
    let owner = Arc::downgrade(host);
    let waiting = !live.is_empty();
    let pending = Arc::new(Mutex::new(live));
    let work = pending.clone();
    let working = Arc::new(AtomicBool::new(false));
    let working_step = working.clone();
    let (wake, receive) = crossbeam_channel::bounded(1);
    if let Err(error) = service::spawn(
        "cagents-terminal-metadata",
        Duration::from_secs(1),
        move || {
            if receive.recv().is_err() {
                return service::Next::Stop;
            }
            let Some(host) = owner.upgrade() else {
                return service::Next::Stop;
            };
            let targets = {
                let mut pending = work.lock().unwrap_or_else(|p| p.into_inner());
                working_step.store(true, Ordering::Release);
                std::mem::take(&mut *pending)
            };
            let mut retry = Vec::new();
            let mut wait = Duration::from_millis(100);
            for terminal in targets {
                if let Err(error) = refresh(&host, terminal) {
                    match error.code {
                        ProtocolErrorCode::QueueFull | ProtocolErrorCode::StoreBusy => {
                            if crate::terminal_ipc::says_disk_is_full(&error.message) {
                                wait = FULL_DISK_WAIT;
                            }
                            retry.push(terminal);
                        }
                        ProtocolErrorCode::InvalidRequest => {}
                        _ => {
                            tracing::warn!(
                                %terminal,
                                error = %error.message,
                                "cannot publish terminal self-reported metadata"
                            );
                        }
                    }
                }
            }
            if !retry.is_empty() {
                std::thread::sleep(wait);
                if let Some(updates) = host.services().terminal_metadata() {
                    for terminal in retry {
                        updates.offer(terminal);
                    }
                }
            }
            working_step.store(false, Ordering::Release);
            service::Next::Continue
        },
    ) {
        tracing::error!(%error, "cannot start the terminal metadata publisher");
        return;
    }
    if waiting {
        let _ = wake.try_send(());
    }
    host.services().set_terminal_metadata(Some(Updates {
        pending,
        #[cfg(test)]
        working,
        wake,
    }));
}

fn store_error(message: String) -> ProtocolError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("busy")
    {
        ProtocolError::new(ProtocolErrorCode::StoreBusy, message, true)
    } else {
        unavailable(message)
    }
}

pub(super) fn refresh(host: &SharedHost, terminal: TerminalId) -> Result<(), ProtocolError> {
    if host.is_shutting_down() {
        return Ok(());
    }
    let _control = host.control_gate().shared();
    let writer = writer(host)?;
    let mut registry = super::Registry::lock_syncing_late(&writer);
    let admission = registry.source_admission().map_err(store_error)?;
    let published = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some((session, worker)) = state.terminal_metadata_target(terminal) else {
            return Ok(());
        };
        admission
            .publish_terminal_metadata(&session, &worker)
            .map_err(|error| match error {
                EditError::Store(message) => store_error(message),
                other => {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, other.to_string(), false)
                }
            })?
    };
    if let Some((edit, receipt)) = published {
        host.announce_model_edit(0, receipt.sequence, &edit, &receipt.effects);
    }
    Ok(())
}
