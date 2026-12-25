mod input;

pub use input::PendingInput;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crossbeam_channel::Receiver;

use cagents::model::HostSessionProof;

use cagents::terminal::{
    KeyAction, KeyInput, MouseInput, PasteOrigin, RenderSnapshot, TerminalEvent, TerminalSendError,
    TerminalSize,
};

use super::{HostedTerminalHandle, ScrollbackClearUpdates, TerminalCommandRefusal};

/// UI-side rendering and input surface backed by the daemon protocol.
///
/// Terminal emulation and PTY ownership live exclusively in `cagentsd`; the UI
/// never links the host implementation.
#[derive(Clone, Debug)]
pub struct TerminalSurface {
    handle: HostedTerminalHandle,
    inputs: Arc<Mutex<input::Queue>>,
    /// Set while a terminal this client just started still has the size it
    /// was spawned with, which nobody chose.
    unsized_spawn: Arc<AtomicBool>,
    /// Counts reader-initiated viewport scrolls, typing/paste, and clear
    /// requests on this surface so carried-state restoration yields as soon as
    /// the reader acts.
    reader_moves: Arc<AtomicU64>,
}

impl TerminalSurface {
    /// Marks a terminal this client just started, so its first layout sizes
    /// the PTY at once rather than as a resize that waits to settle.
    pub fn spawned(self) -> Self {
        self.unsized_spawn.store(true, Ordering::Relaxed);
        self
    }

    /// Returns whether `self` and `other` point to the exact same terminal
    /// surface handle and input queue without locking.
    pub fn same_surface(&self, other: &Self) -> bool {
        self.handle.same_handle(&other.handle)
            && Arc::ptr_eq(&self.inputs, &other.inputs)
            && Arc::ptr_eq(&self.unsized_spawn, &other.unsized_spawn)
            && Arc::ptr_eq(&self.reader_moves, &other.reader_moves)
    }

    pub fn reader_moves(&self) -> u64 {
        self.reader_moves.load(Ordering::Acquire)
    }

    pub(super) fn note_reader_move(&self) {
        self.reader_moves.fetch_add(1, Ordering::Release);
    }

    pub fn is_unsized_spawn(&self) -> bool {
        self.unsized_spawn.load(Ordering::Relaxed)
    }

    /// Semantic surfaces must reset when a card attaches a replacement terminal.
    pub fn terminal_id(&self) -> cagents::model::TerminalId {
        self.handle.terminal_id()
    }

    pub fn snapshot(&self) -> Arc<RenderSnapshot> {
        self.handle.snapshot()
    }

    /// The grid to draw; see [`HostedTerminalHandle::frame`].
    pub fn frame(&self) -> Arc<RenderSnapshot> {
        self.handle.frame()
    }

    pub fn activity(&self) -> Option<cagents::model::TerminalOutputActivity> {
        self.handle.activity()
    }

    pub fn agent_activity(&self) -> Option<cagents::agent::Activity> {
        self.handle.agent_activity()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn visibility(&self) -> cagents::terminal_ipc::TerminalVisibility {
        self.handle.visibility()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn stop_for_test(&self) {
        self.handle.stop_for_test();
    }

    pub fn generation(&self) -> u64 {
        self.handle.generation()
    }

    pub fn host_proof(&self) -> Option<HostSessionProof> {
        self.handle.proof()
    }

    /// See [`HostedTerminalHandle::current_attachment`].
    pub fn current_attachment(&self) -> Result<Option<HostSessionProof>, String> {
        self.handle.current_attachment()
    }

    pub fn has_current_attachment(&self) -> bool {
        self.handle.has_current_attachment()
    }

    /// See [`HostedTerminalHandle::attachment_expected`].
    pub fn attachment_expected(&self) -> bool {
        self.handle.attachment_expected()
    }

    /// See [`HostedTerminalHandle::typing_waiting`]. A paste that is still being
    /// read, sent as files or asked about waits too, with what was typed behind
    /// it.
    pub fn typing_waiting(&self) -> bool {
        // The queue is locked until the handle has counted what leaves it, so
        // looking there second misses nothing.
        (self.input_held() && self.attachment_expected()) || self.handle.typing_waiting()
    }

    /// See [`HostedTerminalHandle::attachment_failure`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn attachment_failure(&self) -> Option<String> {
        self.handle.attachment_failure()
    }

    pub fn acknowledge_redraw(&self, observed_generation: u64) {
        self.handle.acknowledge_redraw(observed_generation);
    }

    pub fn take_observed_output(&self) -> bool {
        self.handle.take_observed_output()
    }

    /// See [`HostedTerminalHandle::take_input_resumed`].
    pub fn take_input_resumed(&self) -> bool {
        self.handle.take_input_resumed()
    }

    /// See [`HostedTerminalHandle::take_typing_lost`]. What was typed behind a
    /// paste still being read counts too, once the terminal runs another
    /// program than the one it was for.
    pub fn take_typing_lost(&self) -> bool {
        let replaced = self.take_replaced_input();
        self.handle.take_typing_lost() || replaced
    }

    /// See [`HostedTerminalHandle::take_paste_held`].
    pub fn take_paste_held(&self) -> bool {
        self.handle.take_paste_held()
    }

    pub fn acknowledge_updates(&self) -> Result<(), TerminalSendError> {
        self.handle.acknowledge_updates()
    }

    /// Acknowledge attention for the conversation the person has read.
    pub fn acknowledge_conversation_attention(&self) -> Result<(), TerminalSendError> {
        self.handle.acknowledge_conversation_attention()
    }

    pub fn events(&self) -> Receiver<TerminalEvent> {
        self.handle.events()
    }

    /// The terminal worker's execution instance, once one is confirmed.
    pub fn execution_instance(&self) -> Option<uuid::Uuid> {
        self.handle.execution_instance()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_worker_receipt_for_test(&self, owner: &HostSessionProof, worker: uuid::Uuid) {
        self.handle.set_worker_receipt_for_test(owner, worker);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn publish_snapshot_for_test(&self, snapshot: RenderSnapshot) {
        self.handle.publish_snapshot_for_test(snapshot);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_proof_for_test(&self, proof: HostSessionProof) {
        self.handle.set_proof_for_test(proof);
    }

    pub fn input(&self, bytes: impl Into<Vec<u8>>) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.ordered_input(input::Input::Bytes(bytes.into()))
    }

    /// Pastes text the way a terminal does: framed as a bracketed paste when
    /// the child asked for one, and otherwise typed, with as much of it acting
    /// as keys as `origin` allows; see [`PasteOrigin`].
    pub fn paste(
        &self,
        text: impl Into<String>,
        origin: PasteOrigin,
    ) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.ordered_input(input::Input::Paste(text.into(), origin))
    }

    pub fn key(&self, key: KeyInput) -> Result<(), TerminalSendError> {
        if !matches!(key.action, KeyAction::Release) {
            self.note_reader_move();
        }
        self.ordered_input(input::Input::Key(key))
    }

    pub fn mouse(&self, mouse: MouseInput) -> Result<(), TerminalSendError> {
        self.handle.mouse(mouse)
    }

    pub fn focus(&self, focused: bool) -> Result<(), TerminalSendError> {
        self.handle.focus(focused)
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), TerminalSendError> {
        self.handle.resize(size)?;
        self.unsized_spawn.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub fn scroll_lines(&self, delta: isize) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.handle.scroll_lines(delta)
    }

    pub fn scroll_to_top(&self) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.handle.scroll_to_top()
    }

    pub fn scroll_to_bottom(&self) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.handle.scroll_to_bottom()
    }

    /// Moves to the previous or next shell prompt, or that many of them.
    pub fn scroll_prompts(&self, delta: isize) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.handle.scroll_prompts(delta)
    }

    pub fn scroll_to_row(&self, row: u64) -> Result<(), TerminalSendError> {
        self.note_reader_move();
        self.handle.scroll_to_row(row)
    }

    /// Scrolls to `row` on behalf of carried-state restoration without
    /// counting as a live gesture by the reader.
    pub fn restore_scroll_to_row(&self, row: u64) -> Result<(), TerminalSendError> {
        self.handle.scroll_to_row(row)
    }

    pub fn clear_scrollback(&self) -> Result<(), TerminalCommandRefusal> {
        let result = self.handle.clear_scrollback();
        if result.is_ok() {
            self.note_reader_move();
        }
        result
    }

    pub fn take_scrollback_clear_updates(&self) -> ScrollbackClearUpdates {
        self.handle.take_scrollback_clear_updates()
    }

    pub fn copy_selection(
        &self,
        request: uuid::Uuid,
        selection: cagents::terminal::SearchMatch,
    ) -> Result<(), TerminalSendError> {
        self.handle.copy_selection(request, selection)
    }

    pub fn set_theme(
        &self,
        theme: cagents::terminal::TerminalTheme,
        minimum_contrast: cagents::terminal::TerminalMinimumContrast,
    ) -> Result<(), TerminalSendError> {
        self.handle.set_theme(theme, minimum_contrast)
    }

    pub fn search(
        &self,
        request: u64,
        query: String,
        case_sensitive: bool,
    ) -> Result<(), TerminalSendError> {
        self.handle.search(request, query, case_sensitive)
    }

    pub fn hide(&self) -> Result<(), TerminalSendError> {
        self.handle.hide()
    }

    pub fn reveal(&self) -> Result<(), TerminalSendError> {
        self.handle.reveal()
    }

    pub fn hibernate(&self) -> Result<(), TerminalSendError> {
        self.handle.hibernate()
    }

    pub fn restore(&self, visible: bool) -> Result<(), TerminalSendError> {
        self.handle.restore(visible)
    }

    pub fn shutdown(&self) -> Result<(), TerminalSendError> {
        self.handle.shutdown()
    }

    /// Drop this client's attachment without stopping the daemon-owned PTY.
    ///
    /// [`shutdown`](Self::shutdown) asks the worker to kill its child. A Codex
    /// thread stays alive in that child while native chat is attached, so the
    /// UI has to leave the process hosted and only disconnect itself.
    pub fn release(self) {
        drop(self);
    }
}

impl From<HostedTerminalHandle> for TerminalSurface {
    fn from(handle: HostedTerminalHandle) -> Self {
        Self {
            handle,
            unsized_spawn: Arc::default(),
            inputs: Arc::default(),
            reader_moves: Arc::default(),
        }
    }
}
