use std::{collections::VecDeque, sync::Arc};

use cagents::terminal::{
    KeyAction, KeyInput, PasteOrigin, TerminalKey, TerminalSendError, ipc::MAX_INPUT_BYTES,
};

use super::TerminalSurface;

const MAX_QUEUED_INPUTS: usize = 128;

#[derive(Debug)]
pub(super) enum Input {
    Bytes(Vec<u8>),
    Key(KeyInput),
    Paste(String, PasteOrigin),
}

impl Input {
    fn size(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Key(key) => key.text.as_ref().map_or(0, String::len),
            Self::Paste(text, _) => text.len(),
        }
    }
}

#[derive(Debug)]
enum Entry {
    Input(Input),
    Pending {
        id: u64,
        ready: Option<Option<Input>>,
    },
}

impl Entry {
    fn input(&self) -> Option<&Input> {
        match self {
            Self::Input(input)
            | Self::Pending {
                ready: Some(Some(input)),
                ..
            } => Some(input),
            Self::Pending { .. } => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyIdentity(TerminalKey, Option<char>);

impl From<&KeyInput> for KeyIdentity {
    fn from(input: &KeyInput) -> Self {
        let key = match input.key {
            TerminalKey::Character(value) => {
                TerminalKey::Character(input.unshifted_codepoint.unwrap_or(value))
            }
            key => key,
        };
        Self(key, input.unshifted_codepoint)
    }
}

#[derive(Default)]
pub(super) struct Queue {
    execution: Option<uuid::Uuid>,
    serial: u64,
    entries: VecDeque<Entry>,
    bytes: usize,
    // Presses already sent while draining up to another pending reservation.
    submitted_presses: Vec<KeyIdentity>,
    // Their eventual state after all currently queued keys have been sent.
    held_presses: Vec<KeyIdentity>,
}

impl std::fmt::Debug for Queue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InputQueue")
            .field("waiting", &self.entries.len())
            .finish()
    }
}

impl Queue {
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.submitted_presses.clear();
        self.held_presses.clear();
    }

    fn for_execution(&mut self, execution: Option<uuid::Uuid>) {
        if self.execution != execution {
            self.clear();
            self.execution = execution;
        }
    }

    fn reservation(&self, id: u64) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| matches!(entry, Entry::Pending { id: pending, .. } if *pending == id))
    }

    fn discard_after(&mut self, id: u64) -> bool {
        let Some(position) = self.reservation(id) else {
            return false;
        };
        self.discard_dependents(position + 1)
    }

    fn discard_dependents(&mut self, keep: usize) -> bool {
        let before = self.entries.len();
        let mut position = 0;
        self.entries.retain(|entry| {
            let preceding = position < keep;
            position += 1;
            // A release can belong to a press sent before the failed paste.
            // The worker pairs it with that press or ignores it.
            preceding
                || matches!(
                    entry.input(),
                    Some(Input::Key(KeyInput {
                        action: KeyAction::Release,
                        ..
                    }))
                )
        });
        self.bytes = self
            .entries
            .iter()
            .filter_map(Entry::input)
            .map(Input::size)
            .sum();
        self.refresh_held_presses();
        self.entries.len() != before
    }

    fn refresh_held_presses(&mut self) {
        self.held_presses.clone_from(&self.submitted_presses);
        for entry in &self.entries {
            if let Some(Input::Key(key)) = entry.input() {
                Self::update_held_presses(&mut self.held_presses, key.action, key.into());
            }
        }
    }

    fn update_held_presses(held: &mut Vec<KeyIdentity>, action: KeyAction, identity: KeyIdentity) {
        match (action, held.iter().position(|press| *press == identity)) {
            (KeyAction::Press | KeyAction::Repeat, None) => held.push(identity),
            (KeyAction::Release, Some(index)) => {
                held.swap_remove(index);
            }
            _ => {}
        }
    }

    fn has_room(&self, additional: usize) -> bool {
        // Each admitted press owns room for its release. Other input cannot
        // use that room, even if it arrives before the release.
        self.entries.len() + self.held_presses.len() + additional <= MAX_QUEUED_INPUTS
    }

    fn push(&mut self, input: Input) -> Result<(), TerminalSendError> {
        let additional = match &input {
            Input::Key(key) => match (key.action, self.held_presses.contains(&key.into())) {
                // The worker can treat a repeat without a press as a new press.
                (KeyAction::Press | KeyAction::Repeat, false) => 2,
                (KeyAction::Release, true) => 0,
                _ => 1,
            },
            _ => 1,
        };
        let size = input.size();
        if !self.has_room(additional) || self.bytes.saturating_add(size) > MAX_INPUT_BYTES {
            return Err(TerminalSendError::Full);
        }
        if let Input::Key(key) = &input {
            Self::update_held_presses(&mut self.held_presses, key.action, key.into());
        }
        self.bytes += size;
        self.entries.push_back(Entry::Input(input));
        Ok(())
    }

    fn ready(&mut self, id: u64, input: Option<Input>) -> Result<(), TerminalSendError> {
        let Some(position) = self.reservation(id) else {
            return Ok(());
        };
        let Entry::Pending { ready, .. } = &mut self.entries[position] else {
            unreachable!("a reservation is pending");
        };
        if ready.is_some() {
            return Ok(());
        }
        let size = input.as_ref().map_or(0, Input::size);
        let is_paste = matches!(input, Some(Input::Paste(..)));
        let error = if is_paste && size > MAX_INPUT_BYTES {
            Some(TerminalSendError::PasteTooLarge(size))
        } else if self.bytes.saturating_add(size) > MAX_INPUT_BYTES {
            Some(TerminalSendError::Full)
        } else {
            None
        };
        if let Some(error) = error {
            *ready = Some(None);
            if is_paste {
                self.discard_after(id);
            }
            return Err(error);
        }
        self.bytes += size;
        *ready = Some(input);
        Ok(())
    }

    fn drain(
        &mut self,
        mut send: impl FnMut(Input) -> Result<(), TerminalSendError>,
    ) -> Result<(), TerminalSendError> {
        let mut result = Ok(());
        while matches!(
            self.entries.front(),
            Some(Entry::Input(_) | Entry::Pending { ready: Some(_), .. })
        ) {
            let entry = self.entries.pop_front().expect("an input is ready");
            let input = match entry {
                Entry::Input(input)
                | Entry::Pending {
                    ready: Some(Some(input)),
                    ..
                } => input,
                Entry::Pending { .. } => continue,
            };
            self.bytes -= input.size();
            let is_paste = matches!(input, Input::Paste(..));
            let key = match &input {
                Input::Key(key) => Some((key.action, key.into())),
                _ => None,
            };
            match send(input) {
                Ok(()) => {
                    if let Some((action, identity)) = key {
                        Self::update_held_presses(&mut self.submitted_presses, action, identity);
                    }
                }
                Err(error) if is_paste => {
                    self.discard_dependents(0);
                    result = Err(error);
                }
                Err(error) => {
                    result = result.and(Err(error));
                }
            }
        }
        if self.entries.is_empty() {
            self.submitted_presses.clear();
            self.held_presses.clear();
        } else {
            self.refresh_held_presses();
        }
        result
    }
}

/// Reserves the position of an asynchronous paste in this terminal's input.
/// Dropping an unanswered reservation lets subsequent input through.
#[derive(Clone, Debug)]
pub struct PendingInput(Arc<Reservation>);

#[derive(Debug)]
struct Reservation {
    terminal: TerminalSurface,
    execution: Option<uuid::Uuid>,
    id: u64,
}

impl PendingInput {
    pub fn belongs_to(&self, terminal: &TerminalSurface) -> bool {
        Arc::ptr_eq(&self.0.terminal.inputs, &terminal.inputs)
            && self.0.execution == terminal.execution_instance()
            && terminal
                .inputs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reservation(self.0.id)
                .is_some()
    }

    pub fn paste(&self, text: String, origin: PasteOrigin) -> Result<(), TerminalSendError> {
        self.0.finish(Some(Input::Paste(text, origin)))
    }

    pub fn key(&self, key: KeyInput) -> Result<(), TerminalSendError> {
        self.0.finish(Some(Input::Key(key)))
    }

    pub fn release(&self) -> Result<(), TerminalSendError> {
        self.0.finish(None)
    }

    /// Discards input that depended on a paste which could not fully land.
    pub fn discard_following(&self) -> bool {
        let mut queue = self
            .0
            .terminal
            .inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        queue.execution == self.0.execution && queue.discard_after(self.0.id)
    }

    /// A closing or replaced terminal must receive neither the paste nor
    /// any input held behind it.
    pub fn discard(&self) {
        let mut queue = self
            .0
            .terminal
            .inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if queue.execution == self.0.execution
            && queue
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Pending { id, .. } if *id == self.0.id))
        {
            queue.clear();
        }
    }
}

impl Reservation {
    fn finish(&self, input: Option<Input>) -> Result<(), TerminalSendError> {
        let mut queue = self
            .terminal
            .inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        queue.for_execution(self.terminal.execution_instance());
        if queue.execution != self.execution {
            return Ok(());
        }
        let ready = queue.ready(self.id, input);
        let drained = queue.drain(|input| self.terminal.send_input(input));
        ready.and(drained)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = self.finish(None);
    }
}

impl TerminalSurface {
    pub fn reserve_input(&self) -> Result<PendingInput, TerminalSendError> {
        let mut queue = self.inputs.lock().unwrap_or_else(|p| p.into_inner());
        let execution = self.execution_instance();
        queue.for_execution(execution);
        if !queue.has_room(1) {
            return Err(TerminalSendError::Full);
        }
        let id = queue.serial;
        queue.serial = queue.serial.wrapping_add(1);
        queue.entries.push_back(Entry::Pending { id, ready: None });
        Ok(PendingInput(Arc::new(Reservation {
            terminal: self.clone(),
            execution,
            id,
        })))
    }

    /// Ctrl+C escapes a pending paste before it is sent to the program.
    pub fn interrupt_pending_input(&self) -> bool {
        let mut queue = self.inputs.lock().unwrap_or_else(|p| p.into_inner());
        let interrupted = !queue.entries.is_empty();
        queue.clear();
        interrupted
    }

    /// Whether input waits here for a paste that isn't ready yet.
    pub(super) fn input_held(&self) -> bool {
        let queue = self.inputs.lock().unwrap_or_else(|p| p.into_inner());
        !queue.entries.is_empty()
    }

    /// Drops what waits behind a paste for a program that the terminal doesn't
    /// run any more, and returns whether there was any.
    pub(super) fn forget_replaced_input(&self) -> bool {
        let execution = self.execution_instance();
        let mut queue = self.inputs.lock().unwrap_or_else(|p| p.into_inner());
        let replaced =
            queue.execution.is_some() && queue.execution != execution && !queue.entries.is_empty();
        if replaced {
            queue.for_execution(execution);
        }
        replaced
    }

    pub(super) fn ordered_input(&self, input: Input) -> Result<(), TerminalSendError> {
        let mut queue = self.inputs.lock().unwrap_or_else(|p| p.into_inner());
        if let Input::Paste(text, _) = &input
            && text.len() > MAX_INPUT_BYTES
        {
            return Err(TerminalSendError::PasteTooLarge(text.len()));
        }
        if !queue.entries.is_empty() {
            queue.for_execution(self.execution_instance());
        }
        if queue.entries.is_empty() {
            self.send_input(input)
        } else {
            queue.push(input)
        }
    }

    fn send_input(&self, input: Input) -> Result<(), TerminalSendError> {
        match input {
            Input::Bytes(bytes) => self.handle.input(bytes),
            Input::Key(key) => self.handle.key(key),
            Input::Paste(text, origin) => self.handle.paste(text, origin),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrow(action: cagents::terminal::KeyAction) -> KeyInput {
        KeyInput {
            action,
            key: cagents::terminal::TerminalKey::ArrowUp,
            modifiers: Default::default(),
            text: None,
            unshifted_codepoint: None,
        }
    }

    #[test]
    fn a_queued_press_keeps_a_slot_for_its_release() {
        use KeyAction::{Press, Release, Repeat};

        for action in [Press, Repeat] {
            let mut queue = Queue::default();
            queue
                .entries
                .push_back(Entry::Pending { id: 0, ready: None });
            for _ in 0..125 {
                queue.push(Input::Bytes(vec![0])).unwrap();
            }
            queue.push(Input::Key(arrow(action))).unwrap();
            assert_eq!(
                queue.push(Input::Bytes(vec![1])),
                Err(TerminalSendError::Full)
            );
            queue.push(Input::Key(arrow(Release))).unwrap();

            queue
                .ready(0, Some(Input::Paste("path".into(), PasteOrigin::Drop)))
                .unwrap();
            let mut keys = Vec::new();
            queue
                .drain(|input| {
                    if let Input::Key(key) = input {
                        keys.push(key.action);
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(keys, [action, Release]);
        }
    }

    #[test]
    fn a_refused_paste_stops_the_drain_before_dependent_keys() {
        let mut queue = Queue::default();
        queue
            .entries
            .push_back(Entry::Pending { id: 0, ready: None });
        queue
            .push(Input::Key(arrow(cagents::terminal::KeyAction::Press)))
            .unwrap();
        queue
            .ready(0, Some(Input::Paste("path".into(), PasteOrigin::Drop)))
            .unwrap();
        let mut attempts = 0;
        let result = queue.drain(|input| {
            attempts += 1;
            // The sender has room again by the time it would see the key.
            match input {
                Input::Paste(..) => Err(TerminalSendError::Full),
                _ => Ok(()),
            }
        });
        assert_eq!(result, Err(TerminalSendError::Full));
        assert_eq!(attempts, 1);
        assert!(queue.entries.is_empty());
        assert_eq!(queue.bytes, 0);
    }

    #[test]
    fn a_refused_paste_still_sends_key_cleanup_when_the_client_has_room() {
        let mut queue = Queue::default();
        queue
            .entries
            .push_back(Entry::Pending { id: 0, ready: None });
        queue.push(Input::Key(arrow(KeyAction::Repeat))).unwrap();
        queue.push(Input::Key(arrow(KeyAction::Release))).unwrap();
        queue
            .ready(0, Some(Input::Paste("path".into(), PasteOrigin::Drop)))
            .unwrap();

        let mut keys = Vec::new();
        let result = queue.drain(|input| match input {
            Input::Paste(..) => Err(TerminalSendError::Full),
            Input::Key(key) => {
                keys.push(key.action);
                Ok(())
            }
            _ => panic!("unexpected input"),
        });

        assert_eq!(result, Err(TerminalSendError::Full));
        assert_eq!(keys, [KeyAction::Release]);
    }

    #[test]
    fn an_oversize_paste_preserves_the_release_for_an_earlier_press() {
        let mut queue = Queue::default();
        queue
            .entries
            .push_back(Entry::Pending { id: 0, ready: None });
        queue.push(Input::Key(arrow(KeyAction::Press))).unwrap();
        queue
            .entries
            .push_back(Entry::Pending { id: 1, ready: None });
        queue.push(Input::Key(arrow(KeyAction::Repeat))).unwrap();
        queue.push(Input::Key(arrow(KeyAction::Release))).unwrap();

        let size = MAX_INPUT_BYTES + 1;
        assert_eq!(
            queue.ready(
                1,
                Some(Input::Paste("x".repeat(size), PasteOrigin::Clipboard))
            ),
            Err(TerminalSendError::PasteTooLarge(size)),
        );
        queue.ready(0, None).unwrap();
        let mut keys = Vec::new();
        queue
            .drain(|input| {
                let Input::Key(key) = input else {
                    panic!("expected a key");
                };
                keys.push(key.action);
                Ok(())
            })
            .unwrap();

        assert_eq!(keys, [KeyAction::Press, KeyAction::Release]);
    }

    #[test]
    fn an_oversize_paste_never_releases_its_dependent_keys() {
        use cagents::model::TerminalId;

        let (handle, _receiver) =
            crate::HostedTerminalHandle::blocked_commands_for_test(TerminalId::new());
        let terminal = TerminalSurface::from(handle);
        let paste = terminal.reserve_input().unwrap();
        terminal
            .key(arrow(cagents::terminal::KeyAction::Press))
            .unwrap();

        let size = MAX_INPUT_BYTES + 1;
        assert_eq!(
            paste.paste("x".repeat(size), PasteOrigin::Clipboard),
            Err(TerminalSendError::PasteTooLarge(size)),
        );
        assert!(!terminal.interrupt_pending_input());
    }

    #[test]
    fn a_failed_paste_can_discard_later_input_without_losing_earlier_input() {
        let mut queue = Queue::default();
        queue
            .entries
            .push_back(Entry::Pending { id: 0, ready: None });
        queue.push(Input::Bytes(vec![1])).unwrap();
        queue
            .entries
            .push_back(Entry::Pending { id: 1, ready: None });
        queue.push(Input::Bytes(vec![2])).unwrap();
        assert!(queue.discard_after(1));
        queue.ready(1, None).unwrap();
        queue.ready(0, Some(Input::Bytes(vec![0]))).unwrap();
        let mut bytes = Vec::new();
        queue
            .drain(|input| {
                let Input::Bytes(input) = input else {
                    panic!("expected bytes");
                };
                bytes.extend(input);
                Ok(())
            })
            .unwrap();
        assert_eq!(bytes, [0, 1]);
        assert!(queue.entries.is_empty());
        assert_eq!(queue.bytes, 0);
    }

    #[test]
    fn paste_replies_are_delivered_in_input_order_even_when_they_finish_out_of_order() {
        let mut queue = Queue::default();
        queue
            .entries
            .push_back(Entry::Pending { id: 0, ready: None });
        queue.push(Input::Bytes(vec![1])).unwrap();
        queue
            .entries
            .push_back(Entry::Pending { id: 1, ready: None });
        queue.push(Input::Bytes(vec![3])).unwrap();
        queue.ready(1, Some(Input::Bytes(vec![2]))).unwrap();
        queue
            .drain(|_| panic!("the first paste is pending"))
            .unwrap();
        queue.ready(0, Some(Input::Bytes(vec![0]))).unwrap();
        let mut bytes = Vec::new();
        queue
            .drain(|input| {
                let Input::Bytes(input) = input else {
                    panic!("expected bytes")
                };
                bytes.extend(input);
                Ok(())
            })
            .unwrap();
        assert_eq!(bytes, [0, 1, 2, 3]);
        assert!(queue.entries.is_empty());
        assert_eq!(queue.bytes, 0);
    }
}
