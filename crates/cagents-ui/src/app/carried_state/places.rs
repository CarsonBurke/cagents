//! How far the window's lists are scrolled and which control has the
//! keyboard.

use super::*;
use crate::interaction::{OwedPlaces, Places, watch_places_input, window_places};

/// A [`Places`].
pub(super) const PLACES: &str = "window.places";

/// A conversation keeps the reader's place by its rows. A repository pane's
/// diff and preview are named after their checkout, not after what they show.
fn keeps_its_own_place(name: &str) -> bool {
    name.ends_with(".chat-transcript") || name.starts_with("repository.")
}

/// Which pages are open in the window, for forgetting lists that have yet to
/// appear once another page opens whose lists may share their names.
#[derive(PartialEq, Eq)]
pub(in crate::app) struct PlacesPage {
    channel: Option<crate::model::ChannelId>,
    worktree: Option<PathBuf>,
    slots: bool,
    start: Option<start_ui::Page>,
    settings: SettingsCategory,
    work_layout: crate::work_ui::Layout,
    candidate: Option<crate::candidates::CandidateId>,
    automations: crate::automation_ui::Shown,
    commands: crate::command_ui::Shown,
}

impl State {
    pub(super) fn restore_places(&mut self) {
        if let Some((places, false)) = self.found.take::<Places>(CarriedKey::Window, PLACES) {
            self.places = OwedPlaces::left(places);
        }
    }

    /// Forgets carried lists that have not yet appeared once another page
    /// opens.
    pub(in crate::app) fn give_up_places(&self) {
        self.places.give_up();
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

    /// `content`, drawn outside [`Self::keeping_places`] (such as a dialog or
    /// a popup surface), whose input still lets carried places know the person
    /// has moved on.
    pub(in crate::app) fn watching_places<'a>(
        &self,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        watch_places_input(content, &self.places)
    }
}

impl Cagents {
    /// The open pages while any carried list has yet to appear, or `None` once
    /// none is owed or while the start page is still loading.
    pub(in crate::app) fn places_page_if_owed(&self) -> Option<PlacesPage> {
        if !self.carried.places.has_unfound() {
            return None;
        }
        let start = self.start_page();
        if start == Some(start_ui::Page::Loading) {
            return None;
        }
        Some(PlacesPage {
            channel: self.durable.active_channel,
            worktree: self.active_workspace.clone(),
            slots: self.slots_ui.installed,
            start,
            settings: self.settings_ui.category,
            work_layout: self.work_ui.layout(),
            candidate: self
                .candidates_ui
                .page()
                .map(crate::candidates_ui::Page::id),
            automations: self.automation_ui.shown().without_search(),
            commands: self.commands.pane.shown(),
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

    #[test]
    fn opening_another_page_forgets_lists_that_have_not_appeared_yet() {
        let (mut app, _) = super::super::super::tests::alt_tab_test_app();
        app.carried.places = OwedPlaces::left(Places {
            scrolled: [("automations.page".to_owned(), 200.0)].into(),
            focused: None,
        });
        // Searching within settings stays on the same page.
        drop(app.update(Message::SettingsSearchChanged("theme".into())));
        assert!(app.carried.places.has_unfound());

        let other_category = if app.settings_ui.category == SettingsCategory::Terminal {
            SettingsCategory::Appearance
        } else {
            SettingsCategory::Terminal
        };
        drop(app.update(Message::SelectSettingsCategory(other_category)));
        assert!(!app.carried.places.has_unfound());
    }

    #[test]
    fn a_press_in_a_modal_dialog_yields_carried_focus_but_keeps_unfound_lists() {
        let (mut app, _) = super::super::super::tests::alt_tab_test_app();
        app.carried.places = OwedPlaces::left(Places {
            scrolled: [("automations.page".to_owned(), 200.0)].into(),
            focused: Some("field".to_owned()),
        });
        app.settings_ui.reset_confirm = true;
        let dialog = app.modal_view().expect("reset confirmation dialog");
        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui =
            UserInterface::build(dialog, Size::new(800.0, 600.0), Cache::new(), &mut renderer);
        drop(ui.update(
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            mouse::Cursor::Available(cosmic::iced::Point::new(400.0, 300.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        ));
        assert!(app.carried.places.has_unfound());
        assert_eq!(
            format!("{:?}", app.carried.places),
            format!(
                "{:?}",
                OwedPlaces::left(Places {
                    scrolled: [("automations.page".to_owned(), 200.0)].into(),
                    focused: None,
                })
            )
        );
    }

    #[test]
    fn scrolling_after_let_go_writes_nothing_until_taken_back() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let store = StateStore::open(&database, BootId::new("test")).unwrap();
        let workspace = WorkspaceId::new();
        let window = State::open(&store, workspace);
        shown(&window, Some(100.0));
        let lent = window
            .barrier()
            .expect("carried barrier")
            .lend(Duration::from_secs(5))
            .expect("lent carried state");

        // The next program opens carried state, raising its change count and
        // writing its own places.
        let next = State::open(&store, workspace);
        shown(&next, Some(300.0));
        assert!(next.flush());
        let next_changes = next.store.as_ref().unwrap().changes();
        drop(next);

        // Scrolling the old window while standing still must overwrite neither
        // `window.places` nor the next program's change count.
        shown(&window, Some(200.0));
        std::thread::sleep(Duration::from_millis(200));
        let mut on_disk = CarriedState::read(&database).unwrap();
        let (places, missed) = on_disk
            .take::<Places>(CarriedKey::Window, PLACES)
            .expect("next program's places");
        assert!(!missed);
        assert_eq!(places.scrolled.get(INSPECTOR), Some(&300.0));
        // `CarriedState::view_later` reports `changes + 1` directly from disk
        // without opening a new takeover session.
        assert_eq!(on_disk.view_later(), Some(next_changes + 1));

        // If the handover fails and the old window takes back carried state,
        // the scroll that happened while standing still reaches disk.
        lent.take_back();
        assert!(window.flush());
        let mut on_disk = CarriedState::read(&database).unwrap();
        let (places, missed) = on_disk
            .take::<Places>(CarriedKey::Window, PLACES)
            .expect("old program's places after take_back");
        assert!(!missed);
        assert_eq!(places.scrolled.get(INSPECTOR), Some(&200.0));
    }
}
