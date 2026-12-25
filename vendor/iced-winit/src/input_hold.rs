//! Holds user interaction events while a window stands still (for example,
//! while handing off to another version of the application) and replays them
//! in order once the window resumes.

use crate::core::{Event, mouse, window};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;

/// One user interaction event held while the window stood still, together with
/// the cursor position in its window at the moment it arrived.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldEvent {
    pub window: Option<window::Id>,
    pub event: Event,
    pub cursor: mouse::Cursor,
}

/// Whether `event` is a user interaction that should wait while input is held
/// rather than mutate widgets against frozen application state.
///
/// Focus transitions (`Focused` / `Unfocused`) are held in order with presses,
/// keys and IME events so a held press or composition cannot replay after an
/// `Unfocused` that happened later and leave drag/hand state stuck.
pub fn should_hold(event: &Event) -> bool {
    match event {
        Event::Window(window_event) => matches!(
            window_event,
            window::Event::Focused
                | window::Event::Unfocused
                | window::Event::FileHovered(_)
                | window::Event::FileDropped(_)
                | window::Event::FilesHoveredLeft
        ),
        Event::ClipboardReadFailed | Event::PlatformSpecific(_) => false,
        // Every user interaction: Keyboard, Mouse, Touch, InputMethod, Dnd,
        // and A11y (which may be enabled on `iced_core` independently of
        // `iced_winit`'s `a11y` feature).
        _ => true,
    }
}

/// FIFO queue of user interaction events held while a window stands still,
/// tracking per-window cursor positions so replayed presses target the location
/// they happened at even if later pointer motion arrived before release.
#[derive(Debug, Default)]
pub struct InputHoldQueue {
    queued: VecDeque<HeldEvent>,
    cursors: FxHashMap<window::Id, mouse::Cursor>,
}

impl InputHoldQueue {
    /// Whether no held events are waiting to be replayed.
    pub fn is_empty(&self) -> bool {
        self.queued.is_empty()
    }

    /// Records the latest cursor position known for `window` before any events
    /// are held, so a press preceding a motion in the first held batch keeps
    /// its own position.
    pub fn track_cursor(&mut self, window: window::Id, cursor: mouse::Cursor) {
        self.cursors.insert(window, cursor);
    }

    /// Keeps cursor state only for windows satisfying `keep`.
    pub fn retain_windows(&mut self, mut keep: impl FnMut(window::Id) -> bool) {
        self.cursors.retain(|id, _| keep(*id));
    }

    /// Extracts every holdable user interaction from `events` into the queue in
    /// arrival order, leaving non-held lifecycle events in `events`.
    /// `window_cursor` supplies a window's current cursor when no earlier
    /// position was recorded for it. `on_held` is called for each held event.
    pub fn hold_from(
        &mut self,
        events: &mut Vec<(Option<window::Id>, Event)>,
        window_cursor: impl Fn(window::Id) -> mouse::Cursor,
        mut on_held: impl FnMut(&Event),
    ) {
        let mut remaining = Vec::with_capacity(events.len());
        let mut has_motion = FxHashSet::<window::Id>::default();
        for (window, event) in events.as_slice() {
            if let (
                Some(id),
                Event::Mouse(
                    mouse::Event::CursorMoved { .. }
                    | mouse::Event::CursorLeft,
                ),
            ) = (window, event)
            {
                has_motion.insert(*id);
            }
        }

        for (window, event) in events.drain(..) {
            if !should_hold(&event) {
                remaining.push((window, event));
                continue;
            }

            let cursor = match window {
                Some(id) => {
                    let batch_has_motion = has_motion.contains(&id);
                    let mut current = match self.cursors.get(&id).copied() {
                        Some(saved)
                            if batch_has_motion
                                || saved == mouse::Cursor::Unavailable =>
                        {
                            saved
                        }
                        _ if batch_has_motion => mouse::Cursor::Unavailable,
                        _ => window_cursor(id),
                    };
                    match &event {
                        Event::Mouse(mouse::Event::CursorMoved {
                            position,
                        }) => {
                            current = mouse::Cursor::Available(*position);
                        }
                        Event::Mouse(mouse::Event::CursorLeft) => {
                            current = mouse::Cursor::Unavailable;
                        }
                        Event::Mouse(mouse::Event::CursorEntered)
                            if !batch_has_motion =>
                        {
                            current = window_cursor(id);
                        }
                        _ => {}
                    }
                    self.cursors.insert(id, current);
                    current
                }
                None => mouse::Cursor::Unavailable,
            };

            on_held(&event);
            if matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }))
                && let Some(last) = self.queued.back_mut()
                && last.window == window
                && matches!(
                    last.event,
                    Event::Mouse(mouse::Event::CursorMoved { .. })
                )
            {
                last.event = event;
                last.cursor = cursor;
            } else {
                self.queued.push_back(HeldEvent {
                    window,
                    event,
                    cursor,
                });
            }
        }

        *events = remaining;
    }

    /// Pops the next held event in arrival order.
    pub fn pop_next(&mut self) -> Option<HeldEvent> {
        self.queued.pop_front()
    }
}
