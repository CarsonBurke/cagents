//! Terminal inventory for listing clients. Keep the exact transcript receipt
//! with the descriptor, then read its file and size the page outside HostState.

use super::{ClientId, HostState, SharedHost, TerminalId, transcript_metadata};
use crate::{
    model::TranscriptLocationReceipt,
    terminal_ipc::{
        ProtocolError, ProtocolErrorCode, TERMINAL_INVENTORY_CHANGED, TerminalDescriptor,
    },
};
use std::ops::Bound::{Excluded, Unbounded};

/// Cap work under a single guard even for a page of many small descriptors.
/// A whole inventory of long recipes need not be cloned to fill one page.
const CAPTURE_BATCH: usize = 32;

pub(super) struct Projection {
    pub(super) descriptor: TerminalDescriptor,
    pub(super) location: Option<TranscriptLocationReceipt>,
}

impl Projection {
    pub(super) fn resolve_transcript(mut self) -> TerminalDescriptor {
        self.descriptor.transcript = transcript_metadata(
            self.descriptor.session.transcript_path.as_deref(),
            self.location,
        );
        self.descriptor
    }
}

#[derive(PartialEq, Eq)]
struct Version {
    generation: u64,
    completed: Vec<TerminalId>,
}

impl Version {
    fn capture(state: &HostState) -> Self {
        Self {
            generation: state.inventory_generation,
            completed: completed_ids(state).collect(),
        }
    }

    fn check_generation(&self, state: &HostState) -> Result<(), ProtocolError> {
        if self.generation != state.inventory_generation {
            return Err(changed());
        }
        Ok(())
    }

    fn check(&self, state: &HostState) -> Result<(), ProtocolError> {
        self.check_generation(state)?;
        // Workers can publish completion before the daemon sees an event or
        // changes the generation.
        if completed_ids(state).ne(self.completed.iter().copied()) {
            return Err(changed());
        }
        Ok(())
    }
}

fn completed_ids(state: &HostState) -> impl Iterator<Item = TerminalId> + '_ {
    state
        .terminals
        .iter()
        .filter(|(_, terminal)| terminal.handle.is_completed())
        .map(|(&id, _)| id)
}

pub(super) struct Cursor {
    after: TerminalId,
    version: Version,
}

fn changed() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::NotAdmitted,
        TERMINAL_INVENTORY_CHANGED,
        true,
    )
}

pub(in crate::host) fn list(host: &SharedHost, client: ClientId) -> Vec<TerminalDescriptor> {
    let captured = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .terminals
            .iter()
            .map(|(&id, terminal)| {
                state.capture_terminal(
                    terminal,
                    state.subscriptions.attached(client, id),
                    terminal.handle.is_completed(),
                )
            })
            .collect::<Vec<_>>()
    };
    captured
        .into_iter()
        .map(Projection::resolve_transcript)
        .collect()
}

fn capture_batch(
    state: &HostState,
    client: ClientId,
    after: Option<TerminalId>,
    version: &Version,
    budget: usize,
) -> (Vec<Projection>, bool) {
    let mut following = state
        .terminals
        .range((after.map_or(Unbounded, Excluded), Unbounded));
    let mut batch = Vec::new();
    let mut recipe_bytes = 0;
    while batch.len() < CAPTURE_BATCH {
        let Some((&id, terminal)) = following.next() else {
            return (batch, true);
        };
        let completed = version.completed.binary_search(&id).is_ok();
        let launch = &terminal.session.launch;
        // Bound eager cloning when the first few recipes carry large input.
        // Completed descriptors include their launch recipe twice. Actual
        // budget accounting takes place after transcript resolution.
        let strings =
            launch.arguments.len() + 2 * launch.environment.len() + launch.unset_environment.len();
        let bytes = strings * size_of::<String>()
            + launch.program.len()
            + launch.working_directory.as_os_str().len()
            + launch.arguments.iter().map(String::len).sum::<usize>()
            + launch
                .environment
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum::<usize>()
            + launch
                .unset_environment
                .iter()
                .map(String::len)
                .sum::<usize>();
        recipe_bytes += if completed { 2 * bytes } else { bytes };
        if !batch.is_empty() && recipe_bytes > budget {
            return (batch, false);
        }
        batch.push(state.capture_terminal(
            terminal,
            state.subscriptions.attached(client, id),
            completed,
        ));
    }
    (batch, following.next().is_none())
}

/// An ownership-consistent traversal per connection. The cursor stores only
/// the last returned ID and the inventory version, independent of recipe size.
pub(in crate::host) fn next_page(
    host: &SharedHost,
    client: ClientId,
    after: Option<TerminalId>,
    budget: usize,
) -> Result<(Vec<TerminalDescriptor>, bool), ProtocolError> {
    let (version, mut batch) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let previous = state.terminal_list_cursors.remove(&client);
        let version = Version::capture(&state);
        if let Some(after) = after
            && !previous
                .is_some_and(|previous| previous.after == after && previous.version == version)
        {
            return Err(changed());
        }
        let batch = capture_batch(&state, client, after, &version, budget);
        (version, batch)
    };

    let mut page = Vec::new();
    let mut used = 0;
    let complete = 'page: loop {
        let (captured, last_batch) = batch;
        for projection in captured {
            let descriptor = projection.resolve_transcript();
            // A descriptor that cannot be measured cannot be encoded either.
            // A descriptor always gets a page of its own if it cannot fit.
            let size = postcard::experimental::serialized_size(&descriptor).unwrap_or(budget);
            if !page.is_empty() && used + size > budget {
                break 'page false;
            }
            used += size;
            page.push(descriptor);
        }
        if last_batch {
            break true;
        }
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        // Keep the original completion observations for every batch. The
        // publication check will reject a worker that completed in between.
        version.check_generation(&state)?;
        let after = page.last().map(|terminal| terminal.session.id);
        batch = capture_batch(&state, client, after, &version, budget - used.min(budget));
    };

    publish(
        host,
        client,
        version,
        (!complete).then(|| page.last().expect("a partial page is nonempty").session.id),
    )?;
    Ok((page, complete))
}

fn publish(
    host: &SharedHost,
    client: ClientId,
    version: Version,
    after: Option<TerminalId>,
) -> Result<(), ProtocolError> {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    version.check(&state)?;
    if let Some(after) = after {
        state
            .terminal_list_cursors
            .insert(client, Cursor { after, version });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::LaunchRecipe, terminal::RenderStreamFixture};

    fn add_terminal(state: &mut HostState, terminal: &RenderStreamFixture) -> TerminalId {
        let id = TerminalId::new();
        let recipe = LaunchRecipe::shell("/".into()).unwrap();
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(
                1,
                TerminalDescriptor::relaunchable(id, recipe, None).session,
                terminal.handle.clone(),
                false,
            )
            .unwrap();
        id
    }

    #[test]
    fn completion_before_publication_refuses_the_page_and_leaves_no_cursor() {
        let host = crate::host::service::test_host();
        let terminal = RenderStreamFixture::new(|_| {});
        let (id, version) = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            let id = add_terminal(&mut state, &terminal);
            (id, Version::capture(&state))
        };
        terminal.complete();
        assert_eq!(
            host.lock().unwrap().inventory_generation,
            version.generation
        );
        let refusal = publish(&host, 1, version, Some(id)).unwrap_err();
        assert_eq!(refusal.message, TERMINAL_INVENTORY_CHANGED);
        assert!(!host.lock().unwrap().terminal_list_cursors.contains_key(&1));
    }

    #[test]
    fn transcript_metadata_is_read_after_the_descriptor_is_captured() {
        let host = crate::host::service::test_host();
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("transcript.log");
        let captured = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            let id = add_terminal(&mut state, &RenderStreamFixture::new(|_| {}));
            let record = state.terminals.get_mut(&id).unwrap();
            record.session.transcript_path = Some(transcript.clone());
            state.capture_terminal(&state.terminals[&id], true, false)
        };
        std::fs::write(&transcript, "terminal output").unwrap();
        let metadata = captured.resolve_transcript().transcript.unwrap();
        assert_eq!(metadata.path, transcript);
        assert_eq!(metadata.byte_len, 15);
    }

    #[test]
    fn a_page_can_span_capture_batches_and_continue_after_its_last_returned_id() {
        let host = crate::host::service::test_host();
        let mut expected = {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            (0..CAPTURE_BATCH + 2)
                .map(|_| add_terminal(&mut state, &RenderStreamFixture::new(|_| {})))
                .collect::<Vec<_>>()
        };
        expected.sort();
        let sizes = list(&host, 1);
        let budget = sizes
            .iter()
            .take(CAPTURE_BATCH + 1)
            .map(|terminal| postcard::experimental::serialized_size(terminal).unwrap())
            .sum();
        let (mut page, complete) = next_page(&host, 1, None, budget).unwrap();
        assert!(!complete);
        assert_eq!(page.len(), CAPTURE_BATCH + 1);
        let last = page.last().unwrap().session.id;
        let (tail, complete) = next_page(&host, 1, Some(last), budget).unwrap();
        assert!(complete);
        page.extend(tail);
        assert_eq!(
            page.into_iter()
                .map(|terminal| terminal.session.id)
                .collect::<Vec<_>>(),
            expected
        );
    }
}
