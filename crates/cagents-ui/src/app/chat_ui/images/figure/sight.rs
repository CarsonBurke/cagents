//! Which pictures are in sight, and image memory for one that waits for it
//! while pictures out of sight hold theirs.
//!
//! A picture is in sight when the transcript's last redraw reached the mark
//! beside it: a row that leaves the viewport hears nothing of it, so there is
//! no event to go by. Only pictures out of sight give their pixels back, and
//! one out of sight asks for nothing, so two pictures never take each other's
//! memory in turn.

use super::*;
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer, widget::Tree};
use iced::{Event, Length, Rectangle, Size};

/// A picture waiting for memory, until it is read or leaves sight.
pub(super) struct Short {
    id: u64,
    pressure: Pressure,
    room: Room,
}

/// What came of looking for memory for a waiting picture.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Room {
    Unsought,
    /// Nothing more was out of sight anywhere.
    Lacking,
    /// Enough was given back. The last frame may still hold it, and its
    /// waiter hears once it doesn't, so no more is asked for until then.
    Made,
}

impl Store {
    /// Whether the last redraw found picture `id` in sight. Until the first
    /// one, every picture counts as in sight.
    fn in_sight(&self, id: u64) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.seen == self.frame)
    }

    /// Notes that picture `id` waits for the memory `pressure` names.
    pub(super) fn wait(&mut self, id: u64, pressure: Pressure) {
        self.waits_no_more(id);
        self.short.push(Short {
            id,
            pressure,
            room: Room::Unsought,
        });
    }

    pub(super) fn waits_no_more(&mut self, id: u64) {
        self.short.retain(|short| short.id != id);
    }

    /// Ends the wait of picture `id`, which left sight: it asks again once it
    /// is back.
    pub(super) fn wait_ends(&mut self, id: u64) {
        self.waits_no_more(id);
        if let Some(entry) = self.entries.get_mut(&id)
            && let State::Loading { size } | State::Waiting { size } = entry.state
        {
            entry.state = State::Unseen { size };
            unanswered(entry);
            self.changed();
        }
    }
}

impl Figures {
    /// A redraw of the transcript starts, in which every picture in sight
    /// says so.
    pub(in crate::app::chat_ui) fn redrawing(&self) {
        self.store().frame += 1;
    }

    /// A viewer opened over the transcript, which is redrawn only once it
    /// closes: until then no picture in it is in sight.
    pub(in crate::app::chat_ui) fn covered(&self) {
        self.store().frame += 1;
    }

    /// The transcript was redrawn: memory is asked for if a picture in sight
    /// newly waits for it, or if a picture anywhere does and one here has
    /// left sight.
    pub(in crate::app::chat_ui) fn redrawn(&self, shell: &mut Shell<'_, Message>) {
        if self.wants_room() {
            shell.publish(action(Action::MakeImageRoom));
        }
    }

    fn wants_room(&self) -> bool {
        let mut store = self.store();
        if store.short.is_empty() && !store.wanted {
            return false;
        }
        let mut short = std::mem::take(&mut store.short);
        let mut unsought = false;
        for one in &mut short {
            let in_sight = store.in_sight(one.id);
            // One that comes back into sight is looked for afresh.
            if one.room == Room::Lacking && !in_sight {
                one.room = Room::Unsought;
            }
            unsought |= in_sight && one.room == Room::Unsought;
        }
        store.short = short;
        let unseen = |(id, entry): (&u64, &Entry)| {
            matches!(entry.state, State::Ready { .. }) && !store.in_sight(*id)
        };
        unsought || (store.wanted && store.entries.iter().any(unseen))
    }

    /// The pictures in sight that lack memory, and what each waits for.
    fn shortages(&self) -> Vec<(u64, Pressure)> {
        let store = self.store();
        store
            .short
            .iter()
            .filter(|short| short.room != Room::Made && store.in_sight(short.id))
            .map(|short| (short.id, short.pressure.clone()))
            .collect()
    }

    /// Records whether `enough` was given back for picture `id`.
    fn room_made(&self, id: u64, enough: bool) {
        let mut store = self.store();
        if let Some(short) = store.short.iter_mut().find(|short| short.id == id) {
            short.room = if enough { Room::Made } else { Room::Lacking };
        }
    }

    /// Gives back the pixels of pictures out of sight, the least recently
    /// seen first, until `missing` bytes are, and says how many still are
    /// missing. Each is read again once it comes back into sight. The picture
    /// an open viewer shows, `kept`, would free nothing.
    fn give_back(&self, mut missing: usize, kept: Option<Id>) -> usize {
        if missing == 0 {
            return 0;
        }
        let mut store = self.store();
        let mut unseen: Vec<(u64, u64, u64)> = store
            .entries
            .iter()
            .filter(|(id, entry)| {
                matches!(&entry.state, State::Ready { handle, .. } if Some(handle.id()) != kept)
                    && !store.in_sight(**id)
            })
            .map(|(id, entry)| (entry.seen, entry.used, *id))
            .collect();
        if unseen.is_empty() {
            return missing;
        }
        unseen.sort_unstable();
        for (_, _, id) in unseen {
            if missing == 0 {
                break;
            }
            let entry = store.entries.get_mut(&id).expect("listed entry");
            if let State::Ready { handle, .. } = &entry.state {
                missing = missing.saturating_sub(super::super::handle_bytes(handle));
            }
            release(entry);
            // A row kept around the viewport remembers that it asked.
            entry.sight = entry.sight.wrapping_add(1);
        }
        store.changed();
        missing
    }

    /// The pixel that keeps picture `id` in sight, asking for nothing.
    pub(super) fn mark(&self, id: u64) -> Element<'static, Message> {
        Element::new(Mark {
            figures: self.clone(),
            id,
        })
    }
}

impl Cagents {
    /// Has pictures out of sight in every pane give back `missing` bytes, the
    /// pane `own`'s last, and says how many still are missing.
    pub(in crate::app::chat_ui) fn release_unseen_figures(
        &self,
        mut missing: usize,
        own: Option<Target>,
    ) -> usize {
        let mut panes: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(runtime),
                _ => None,
            })
            .collect();
        panes.sort_by_key(|runtime| Some(runtime.target) == own);
        for runtime in panes {
            let viewer = runtime.image_viewer.as_ref();
            let kept = viewer.and_then(Gallery::shown_pixels);
            missing = runtime.figures.give_back(missing, kept);
        }
        missing
    }

    /// Makes room for the pictures people wait for, those in open viewers
    /// first and then those in sight in transcripts, as far as pictures out
    /// of sight hold it. While one still lacks memory, every pane says when a
    /// picture of its own leaves sight.
    pub(in crate::app::chat_ui) fn make_image_room(&mut self) {
        let panes: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some((runtime.target, runtime.figures.clone())),
                _ => None,
            })
            .collect();
        let mut lacking = false;
        let shelf = self.chat_ui.shelf.viewing();
        for target in shelf
            .into_iter()
            .chain(panes.iter().map(|(target, _)| *target))
        {
            lacking |= self.make_viewer_room(target);
        }
        for (target, figures) in &panes {
            for (id, pressure) in figures.shortages() {
                let enough = self.release_unseen_figures(pressure.missing(), Some(*target)) == 0;
                figures.room_made(id, enough);
                lacking |= !enough;
            }
        }
        for (_, figures) in &panes {
            figures.store().wanted = lacking;
        }
    }
}

/// See [`Figures::mark`].
struct Mark {
    figures: Figures,
    id: u64,
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Mark {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(1.0), Length::Fixed(1.0))
    }

    fn layout(
        &mut self,
        _: &mut Tree,
        _: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, 1.0, 1.0)
    }

    fn draw(
        &self,
        _: &Tree,
        _: &mut cosmic::Renderer,
        _: &cosmic::Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
    }

    fn update(
        &mut self,
        _: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &cosmic::Renderer,
        _: &mut dyn Clipboard,
        _: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if !matches!(
            event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        ) {
            return;
        }
        // As near as a sensor counts it, so one that asks is in sight too.
        let bounds = layout.bounds();
        let end = bounds.position() + iced::Vector::from(bounds.size());
        let near = viewport
            .distance(bounds.position())
            .min(viewport.distance(end));
        if near <= ANTICIPATE {
            let mut store = self.figures.store();
            let frame = store.frame;
            if let Some(entry) = store.entries.get_mut(&self.id) {
                entry.seen = frame;
            }
        }
    }
}
