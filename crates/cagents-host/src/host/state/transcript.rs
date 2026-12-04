//! Transcript metadata belongs to the captured writer and is read off HostState.

use super::{HostState, SharedHost, TerminalId};
use crate::{
    host::lock::HostGuard,
    model::{TranscriptLocationReceipt, TranscriptMetadata},
    terminal::TerminalHandle,
    terminal_ipc::TerminalDescriptor,
};
use std::{fs, path::Path, time::UNIX_EPOCH};

#[cfg(test)]
thread_local! {
    static BEFORE_METADATA: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

pub(in crate::host) struct DescriptorProjection {
    descriptor: TerminalDescriptor,
    location: Option<TranscriptLocationReceipt>,
}

impl DescriptorProjection {
    pub(in crate::host) fn new(descriptor: TerminalDescriptor, handle: &TerminalHandle) -> Self {
        Self {
            descriptor,
            location: handle.transcript_location(),
        }
    }

    pub(in crate::host) fn resolve_transcript(mut self) -> TerminalDescriptor {
        self.descriptor.transcript = self
            .descriptor
            .session
            .transcript_path
            .as_deref()
            .and_then(|path| metadata(path, self.location));
        self.descriptor
    }
}

/// Release the guard for the file read and return it only if the same worker
/// still owns the terminal. A change to that worker's path or receipt requires
/// another read before callers can publish the descriptor.
pub(in crate::host) fn resolve_current_transcript<'a>(
    host: &'a SharedHost,
    mut state: HostGuard<'a, HostState>,
    id: TerminalId,
) -> Option<(HostGuard<'a, HostState>, Option<TranscriptMetadata>)> {
    let mut record = state.terminals.get(&id)?;
    let instance = record.handle.execution_instance();
    loop {
        let Some(path) = record.session.transcript_path.clone() else {
            return Some((state, None));
        };
        let location = record.handle.transcript_location();
        drop(state);
        let transcript = metadata(&path, location);
        state = host.lock().unwrap_or_else(|p| p.into_inner());
        record = state
            .terminals
            .get(&id)
            .filter(|record| record.handle.execution_instance() == instance)?;
        if record.session.transcript_path.as_ref() == Some(&path)
            && record.handle.transcript_location() == location
        {
            return Some((state, transcript));
        }
    }
}

fn metadata(
    path: &Path,
    location: Option<TranscriptLocationReceipt>,
) -> Option<TranscriptMetadata> {
    #[cfg(test)]
    if let Some(before) = BEFORE_METADATA.take() {
        before();
    }
    let metadata = fs::metadata(path).ok()?;
    let updated_at_unix_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default();
    Some(TranscriptMetadata {
        path: path.to_owned(),
        byte_len: metadata.len(),
        // The existing worker flushes on orderly close but does not fsync each
        // output batch. Zero is the only crash-durability claim the host can
        // make without changing that worker's persistence contract.
        durable_offset: 0,
        updated_at_unix_ms,
        // Original writer identity evidence, not pathname availability. The
        // UI validates it against freshly opened descriptors when probing and
        // activating; listing terminals never mints a replacement receipt.
        location,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::service::test_host, model::LaunchRecipe, terminal::RenderStreamFixture,
        terminal_ipc::ServerMessage,
    };
    use std::sync::Arc;

    #[test]
    fn creation_broadcast_reads_transcript_off_lock_and_uses_the_current_source() {
        let host = test_host();
        let id = TerminalId::new();
        let terminal = RenderStreamFixture::new(|_| {});
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("old.log");
        let replacement = directory.path().join("new.log");
        fs::write(&old, "old").unwrap();
        fs::write(&replacement, "current transcript").unwrap();
        let observer = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            let observer = state.register_client(2);
            state.watch_terminals(2);
            state.reserve_spawn(id).unwrap();
            state
                .finish_spawn(
                    1,
                    TerminalDescriptor::relaunchable(
                        id,
                        LaunchRecipe::shell(directory.path().to_owned()).unwrap(),
                        Some(old.clone()),
                    )
                    .session,
                    terminal.handle.clone(),
                    false,
                )
                .unwrap();
            observer
        };
        BEFORE_METADATA.set(Some(Box::new({
            let host = Arc::clone(&host);
            let replacement = replacement.clone();
            move || {
                host.lock()
                    .unwrap()
                    .terminals
                    .get_mut(&id)
                    .unwrap()
                    .session
                    .transcript_path = Some(replacement);
            }
        })));
        // Proof consumers can still read transcript identity under the lock.
        let source = host.lock().unwrap().descriptor_with_lineage(0, id).unwrap();
        assert_eq!(source.session.transcript_path, Some(old));

        HostState::announce_created(&host, 1, id);
        observer.close_after_drain();
        let ServerMessage::TerminalCreated { terminal } = observer.pop().unwrap().into_message()
        else {
            panic!("expected a terminal creation announcement");
        };
        assert_eq!(
            terminal.session.transcript_path.as_deref(),
            Some(replacement.as_path())
        );
        let metadata = terminal.transcript.unwrap();
        assert_eq!(metadata.path, replacement);
        assert_eq!(metadata.byte_len, 18);
        assert!(observer.pop().is_none());

        let next_worker = RenderStreamFixture::new(|_| {});
        BEFORE_METADATA.set(Some(Box::new({
            let host = Arc::clone(&host);
            let next_handle = next_worker.handle.clone();
            move || {
                host.lock().unwrap().terminals.get_mut(&id).unwrap().handle = next_handle;
            }
        })));
        let state = host.lock().unwrap();
        assert!(resolve_current_transcript(&host, state, id).is_none());
    }
}
