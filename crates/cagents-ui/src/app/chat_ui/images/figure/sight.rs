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

/// A picture waiting for memory, until others have given back enough for it.
pub(super) struct Short {
    id: u64,
    pressure: Pressure,
    /// Nothing more was out of sight anywhere when it was last looked for.
    tried: bool,
}

impl Store {
    fn in_sight(&self, id: u64) -> bool {
        self.frame != 0
            && self
                .entries
                .get(&id)
                .is_some_and(|entry| entry.seen == self.frame)
    }

    /// Notes that picture `id` waits for the memory `pressure` names.
    pub(super) fn wait(&mut self, id: u64, pressure: Pressure) {
        self.waits_no_more(id);
        self.short.push(Short {
            id,
            pressure,
            tried: false,
        });
    }

    pub(super) fn waits_no_more(&mut self, id: u64) {
        self.short.retain(|short| short.id != id);
    }
}

impl Figures {
    /// A redraw of the transcript starts, in which every picture in sight
    /// says so.
    pub(in crate::app::chat_ui) fn redrawing(&self) {
        self.store().frame += 1;
    }

    /// The transcript was redrawn: a picture in sight that waits for memory
    /// asks for that of the pictures that have left it.
    pub(in crate::app::chat_ui) fn redrawn(&self, target: Target, shell: &mut Shell<'_, Message>) {
        if self.wants_room() {
            shell.publish(action(Action::MakeFigureRoom(target)));
        }
    }

    fn wants_room(&self) -> bool {
        let mut store = self.store();
        if store.short.is_empty() {
            return false;
        }
        let mut short = std::mem::take(&mut store.short);
        let (mut waiting, mut untried) = (false, false);
        for one in &mut short {
            let in_sight = store.in_sight(one.id);
            // One that comes back into sight is looked for afresh.
            one.tried &= in_sight;
            waiting |= in_sight;
            untried |= in_sight && !one.tried;
        }
        store.short = short;
        let unseen = |(id, entry): (&u64, &Entry)| {
            matches!(entry.state, State::Ready { .. }) && !store.in_sight(*id)
        };
        untried || (waiting && store.entries.iter().any(unseen))
    }

    /// The first picture in sight that waits for memory, and how much of it
    /// is missing.
    pub(super) fn shortage(&self) -> Option<(u64, usize)> {
        let store = self.store();
        store
            .short
            .iter()
            .find(|short| store.in_sight(short.id))
            .map(|short| (short.id, short.pressure.missing()))
    }

    /// Records whether `enough` was given back for picture `id`, which then
    /// waits only for the last frame to let go of it.
    pub(super) fn room_made(&self, id: u64, enough: bool) {
        let mut store = self.store();
        if enough {
            store.waits_no_more(id);
        } else {
            for short in &mut store.short {
                short.tried = true;
            }
        }
    }

    /// Gives back the pixels of pictures out of sight, the least recently
    /// seen first, until `missing` bytes are, and says how many still are
    /// missing. Each is read again once it comes back into sight. All are out
    /// of sight while a viewer has the transcript `covered`; the picture it
    /// shows, `kept`, would free nothing.
    pub(super) fn give_back(&self, mut missing: usize, covered: bool, kept: Option<Id>) -> usize {
        if missing == 0 {
            return 0;
        }
        let mut store = self.store();
        let mut unseen: Vec<(u64, u64, u64)> = store
            .entries
            .iter()
            .filter(|(id, entry)| {
                matches!(&entry.state, State::Ready { handle, .. } if Some(handle.id()) != kept)
                    && (covered || !store.in_sight(**id))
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
            missing = runtime.figures.give_back(missing, viewer.is_some(), kept);
        }
        missing
    }

    /// Makes room for the pictures in sight in `target`'s transcript that
    /// wait for memory, as far as pictures out of sight hold it. Those under
    /// an open viewer wait until it closes.
    pub(in crate::app::chat_ui) fn make_figure_room(&self, target: Target) {
        let Some(figures) = self
            .chat_runtime(target)
            .filter(|runtime| runtime.image_viewer.is_none())
            .map(|runtime| runtime.figures.clone())
        else {
            return;
        };
        while let Some((id, missing)) = figures.shortage() {
            let enough = self.release_unseen_figures(missing, Some(target)) == 0;
            figures.room_made(id, enough);
            if !enough {
                return;
            }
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
