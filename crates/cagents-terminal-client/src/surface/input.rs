use std::{collections::VecDeque, sync::Arc};

use cagents::terminal::{KeyInput, PasteOrigin, TerminalSendError, ipc::MAX_INPUT_BYTES};

use super::TerminalSurface;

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

#[derive(Default)]
pub(super) struct Queue {
    execution: Option<uuid::Uuid>,
    serial: u64,
    entries: VecDeque<Entry>,
    bytes: usize,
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
        if position + 1 == self.entries.len() {
            return false;
        }
        self.entries.truncate(position + 1);
        self.bytes = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Input(input)
                | Entry::Pending {
                    ready: Some(Some(input)),
                    ..
                } => Some(input.size()),
                Entry::Pending { .. } => None,
            })
            .sum();
        true
    }

    fn has_room(&self) -> bool {
        // A drain should fit in the terminal client's command channel.
        self.entries.len() < 128
    }

    fn push(&mut self, input: Input) -> Result<(), TerminalSendError> {
        let size = input.size();
        if !self.has_room() || self.bytes.saturating_add(size) > MAX_INPUT_BYTES {
            return Err(TerminalSendError::Full);
        }
        self.bytes += size;
        self.entries.push_back(Entry::Input(input));
        Ok(())
    }

    fn ready(&mut self, id: u64, input: Option<Input>) -> Result<(), TerminalSendError> {
        let Some(ready) = self.entries.iter_mut().find_map(|entry| match entry {
            Entry::Pending { id: pending, ready } if *pending == id && ready.is_none() => {
                Some(ready)
            }
            _ => None,
        }) else {
            return Ok(());
        };
        let size = input.as_ref().map_or(0, Input::size);
        if self.bytes.saturating_add(size) > MAX_INPUT_BYTES {
            *ready = Some(None);
            return Err(TerminalSendError::Full);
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
            if let Err(error) = send(input) {
                result = Err(error);
            }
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
        if text.len() > MAX_INPUT_BYTES {
            self.release()?;
            return Err(TerminalSendError::PasteTooLarge(text.len()));
        }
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
        if !queue.has_room() {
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
