//! How far the window's lists are scrolled and which control has the
//! keyboard.

use super::*;
use crate::interaction::{OwedPlaces, Places, window_places};

/// A [`Places`].
pub(super) const PLACES: &str = "window.places";

/// A conversation keeps the reader's place by its rows. A repository pane's
/// diff and preview are named after their checkout, not after what they show.
fn keeps_its_own_place(name: &str) -> bool {
    name.ends_with(".chat-transcript") || name.starts_with("repository.")
}

impl State {
    pub(super) fn restore_places(&mut self) {
        if let Some((places, false)) = self.found.take::<Places>(CarriedKey::Window, PLACES) {
            self.places = OwedPlaces::left(places);
        }
    }

    /// The window's `content`, which begins with its lists and the keyboard
    /// where they were. Neither needs an update to move, so this hands them
    /// over itself.
    pub(in crate::app) fn keeping_places<'a>(
        &self,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let store = self.store.as_ref().map(Rc::downgrade);
        window_places(content, &self.places, keeps_its_own_place, move |places| {
            if let Some(store) = store.as_ref().and_then(std::rc::Weak::upgrade) {
                store.keep(CarriedKey::Window, PLACES, places);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, WorkspaceId};
    use cosmic::iced::advanced::{
        clipboard,
        widget::operation::scrollable::{AbsoluteOffset, scroll_to},
    };
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, mouse, window};

    const INSPECTOR: &str = "card.7.inspector.sections";

    /// The window for half a second, whose inspector was just `scrolled`.
    fn shown(state: &State, scrolled: Option<f32>) {
        let mut renderer = crate::app::tests::headless_renderer();
        let inspector = || widget::Id::new(INSPECTOR);
        let list = widget::scrollable(widget::Space::new().width(10.0).height(1_000.0))
            .id(inspector())
            .width(100.0)
            .height(100.0);
        let mut ui = UserInterface::build(
            state.keeping_places(list),
            Size::new(100.0, 100.0),
            Cache::new(),
            &mut renderer,
        );
        if let Some(y) = scrolled {
            let to = AbsoluteOffset {
                x: None,
                y: Some(y),
            };
            ui.operate(&renderer, &mut scroll_to::<()>(inspector(), to));
        }
        let now = Instant::now();
        for frame in 0..3 {
            let now = now + Duration::from_millis(250) * frame;
            drop(ui.update(
                &[Event::Window(window::Event::RedrawRequested(now))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            ));
        }
    }

    /// The window is killed, and another process opens on what it had on disk.
    fn killed(state: State, store: &StateStore, workspace: WorkspaceId) -> State {
        assert!(state.flush());
        std::mem::forget(state);
        let mut next = State::open(store, workspace);
        next.restore_places();
        next
    }

    #[test]
    fn a_killed_windows_lists_are_left_where_they_were_for_every_later_process() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let store = StateStore::open(database, BootId::new("test")).unwrap();
        let workspace = WorkspaceId::new();
        let window = State::open(&store, workspace);
        shown(&window, Some(200.0));
        let mut next = killed(window, &store, workspace);
        // Opened and killed again without anyone having touched it.
        for _ in 0..2 {
            shown(&next, None);
            next = killed(next, &store, workspace);
        }
        assert_eq!(
            format!("{:?}", next.places),
            format!(
                "{:?}",
                OwedPlaces::left(Places {
                    scrolled: [(INSPECTOR.to_owned(), 200.0)].into(),
                    focused: None,
                })
            )
        );
    }
}
