//! The window's size, how it fills its screen and where it is: what it opens
//! with next time, and what the process that takes its place is told of it. A
//! tiling compositor sizes a window as it likes either way.

use super::*;
use cosmic::iced::{Point, Size};

/// The most a side of a window opens with: a saved size beyond it is damage,
/// and no renderer could draw it.
const LONGEST: f32 = 8_192.0;

/// What the window opens with next time, in the system's units: independent
/// of the interface's scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct WindowFrame {
    /// The size it has when it doesn't fill its screen.
    pub(super) width: Option<f32>,
    pub(super) height: Option<f32>,
    pub(super) maximized: bool,
    pub(super) fullscreen: bool,
    /// Its top left corner, which Wayland neither says nor lets it choose.
    pub(super) x: Option<f32>,
    pub(super) y: Option<f32>,
}

impl WindowFrame {
    /// The frame in the view a window saved last.
    pub(super) fn of(view: Option<&WindowView>) -> Self {
        view.map(|view| view.frame).unwrap_or_default()
    }

    pub(super) fn size(&self) -> Option<Size> {
        let whole = |length: &f32| length.is_finite() && *length >= 1.0;
        Some(Size::new(
            self.width.filter(whole)?,
            self.height.filter(whole)?,
        ))
    }

    pub(super) fn position(&self) -> Option<Point> {
        Some(Point::new(
            self.x.filter(|x| x.is_finite())?,
            self.y.filter(|y| y.is_finite())?,
        ))
    }

    pub(super) fn hash(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let Self {
            width,
            height,
            maximized,
            fullscreen,
            x,
            y,
        } = self;
        for length in [width, height, x, y] {
            length.map(f32::to_bits).hash(state);
        }
        (maximized, fullscreen).hash(state);
    }

    /// `settings` for a window that opens as this one was. Where the window
    /// chooses its place, the shell keeps all of it on a monitor.
    pub(super) fn placed(&self, settings: window::Settings) -> window::Settings {
        let least = settings.min_size.unwrap_or(Size::new(1.0, 1.0));
        let size = self.size().map_or(settings.size, |size| {
            Size::new(
                size.width.clamp(least.width, LONGEST),
                size.height.clamp(least.height, LONGEST),
            )
        });
        window::Settings {
            size,
            maximized: self.maximized,
            fullscreen: self.fullscreen,
            position: self
                .position()
                .map_or(settings.position, window::Position::Specific),
            ..settings
        }
    }
}

/// The window as it is, in the system's units.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WindowNow {
    /// The size it has, also while it fills its screen. Absent until the
    /// system has said.
    pub width: Option<f32>,
    pub height: Option<f32>,
    /// How it fills its screen, whether the person had it do so or the
    /// compositor did by itself. [`Startup::placed`] asks for the former only.
    pub maximized: bool,
    pub fullscreen: bool,
    /// Whether a Wayland compositor has tiled it along any edge.
    pub tiled: bool,
    pub focused: bool,
}

impl Cagents {
    /// The window as it is, for the process that takes its place.
    pub fn window_now(&self) -> WindowNow {
        self.window_geometry.now(self.refresh_ui.focused)
    }

    /// Does what the person asked of the window with the application's own
    /// header.
    pub(super) fn native_window_action(&mut self, action: cosmic::app::Action) -> Task<Message> {
        if matches!(action, cosmic::app::Action::Maximize) {
            self.window_geometry.filled_by_hand();
        }
        Task::done(cosmic::Action::Cosmic(action))
    }

    /// Takes in what the system said of the window, and keeps what it changes
    /// of how the window opens next time.
    pub(super) fn window_observed(
        &mut self,
        observe: impl FnOnce(&mut window_lifecycle::WindowGeometry, f32),
    ) -> Task<Message> {
        let before = self.window_geometry.frame();
        observe(&mut self.window_geometry, self.settings.ui_scale);
        if self.window_geometry.frame() == before {
            return Task::none();
        }
        self.save_window_view_soon()
    }
}

// macOS keeps how a window fills its screen as a size and a place alone.
#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::super::tests::alt_tab_test_app;
    use super::super::window_lifecycle::WindowFill;
    use super::*;

    const MAXIMIZED: WindowFill = WindowFill {
        maximized: true,
        fullscreen: false,
    };

    const FULLSCREEN: WindowFill = WindowFill {
        maximized: false,
        fullscreen: true,
    };

    /// A process of the window kept in `database`, and how the window opens.
    fn opened(database: &Path) -> (Cagents, window::Id, window::Settings) {
        let (session, _) =
            SessionRuntime::open(database, crate::model::BootId::new("window-frame")).unwrap();
        let view = (session.operation_store().load_window_view())
            .unwrap()
            .map(|view| serde_json::from_str(&view).unwrap());
        let frame = WindowFrame::of(view.as_ref());
        let (mut app, _) = alt_tab_test_app();
        app.session = Some(session);
        let main = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        app.window_geometry = window_lifecycle::WindowGeometry::opening(frame);
        let settings = frame.placed(window::Settings {
            size: Size::new(1_440.0, 900.0),
            ..window::Settings::default()
        });
        (app, main, settings)
    }

    /// The process ends with what the window's timer saved, if it had
    /// anything to.
    fn killed(mut app: Cagents) {
        if app.settings_persistence.take_window_view_save_pending() {
            app.capture_window_view_save().unwrap().write().unwrap();
        }
    }

    /// The window has opened: what it reports from now on is the person's doing.
    fn settled(app: &mut Cagents) {
        app.window_geometry.opening = Some(Instant::now());
    }

    fn resized(window: window::Id, width: f32, height: f32) -> Message {
        Message::WindowResized {
            window,
            size: Size::new(width, height),
        }
    }

    fn state(window: window::Id, fill: WindowFill) -> Message {
        Message::WindowEdgeState {
            window,
            fill,
            tiled: false,
            right_edge_tiled: false,
        }
    }

    fn filled_at(
        window: window::Id,
        fill: WindowFill,
        asked_at: Option<Size>,
        generation: u64,
    ) -> Message {
        Message::WindowFilled {
            window,
            fill,
            asked_at,
            generation,
        }
    }

    fn filled(
        app: &Cagents,
        window: window::Id,
        fill: WindowFill,
        asked_at: Option<Size>,
    ) -> Message {
        filled_at(
            window,
            fill,
            asked_at,
            app.window_geometry.fill_query_generation,
        )
    }

    fn moved(window: window::Id, x: f32, y: f32) -> Message {
        Message::WindowMoved {
            window,
            position: Point::new(x, y),
        }
    }

    fn specific_position(opens: &window::Settings) -> Point {
        let window::Position::Specific(position) = opens.position else {
            panic!("the window opens where the system likes");
        };
        position
    }

    fn database() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        (directory, database)
    }

    #[test]
    fn a_maximized_window_opens_maximized_and_keeps_the_size_it_goes_back_to() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.25;
        // Wayland tells the state before the size that goes with it.
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(resized(main, 960.0, 640.0)));
        settled(&mut app);
        drop(app.update(state(main, MAXIMIZED)));
        drop(app.update(resized(main, 1_536.0, 864.0)));
        killed(app);

        // The next one leaves it, for full screen.
        let (mut app, main, opens) = opened(&database);
        assert!(opens.maximized && !opens.fullscreen);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(app.window_edge_inset(), 0.0);
        drop(app.update(state(main, MAXIMIZED)));
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        settled(&mut app);
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(resized(main, 1_200.0, 800.0)));
        drop(app.update(state(main, FULLSCREEN)));
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
        assert_eq!(
            app.window_now(),
            WindowNow {
                width: Some(1_920.0),
                height: Some(1_080.0),
                fullscreen: true,
                focused: true,
                ..WindowNow::default()
            }
        );
        killed(app);
        let (_, _, opens) = opened(&database);
        assert!(!opens.maximized && opens.fullscreen);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
    }

    #[test]
    fn a_window_its_compositor_maximized_does_not_ask_for_it() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        // Some do so once they have shown it.
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(resized(main, 1_440.0, 900.0)));
        drop(app.update(state(main, MAXIMIZED)));
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        assert!(app.window_now().maximized);
        settled(&mut app);
        drop(app.update(state(main, FULLSCREEN)));
        drop(app.update(state(main, MAXIMIZED)));
        killed(app);

        // The person maximizes that one.
        let (mut app, main, opens) = opened(&database);
        assert!(!opens.maximized);
        drop(app.update(state(main, MAXIMIZED)));
        settled(&mut app);
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(state(main, MAXIMIZED)));
        killed(app);
        assert!(opened(&database).2.maximized);
    }

    #[test]
    fn a_window_maximized_from_its_header_as_it_opens_is_maximized_again() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(resized(main, 1_440.0, 900.0)));
        drop(app.update(Message::NativeWindowAction(cosmic::app::Action::Maximize)));
        drop(app.update(state(main, MAXIMIZED)));
        killed(app);
        let (app, _, opens) = opened(&database);
        assert!(opens.maximized);
        // It isn't there yet.
        assert_eq!(app.window_now(), WindowNow::default());
    }

    #[test]
    fn a_window_its_compositor_tiled_keeps_the_size_it_had_before() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(resized(main, 1_200.0, 800.0)));
        settled(&mut app);
        drop(app.update(Message::WindowEdgeState {
            window: main,
            fill: WindowFill::default(),
            tiled: true,
            right_edge_tiled: false,
        }));
        drop(app.update(resized(main, 960.0, 1_080.0)));
        assert!(app.window_now().tiled);
        killed(app);
        assert_eq!(opened(&database).2.size, Size::new(1_200.0, 800.0));
    }

    /// X11 tells the size first, and what it was the size of when asked.
    #[test]
    fn a_window_on_x11_opens_at_the_size_and_place_it_was_left_at() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.25;
        drop(app.update(resized(main, 960.0, 640.0)));
        let free = app.window_geometry.size_there;
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        settled(&mut app);
        drop(app.update(Message::WindowMoved {
            window: main,
            position: Point::new(1_600.0, 32.0),
        }));
        // A menu is no window of its own to remember.
        drop(app.update(Message::WindowMoved {
            window: window::Id::unique(),
            position: Point::new(7.0, 7.0),
        }));
        drop(app.update(resized(main, 1_536.0, 864.0)));
        // An answer from before it was maximized comes late.
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        let whole = app.window_geometry.size_there;
        drop(app.update(filled(&app, main, MAXIMIZED, whole)));
        // Maximized on the same 1920x1080 monitor containing (2000, 40).
        drop(app.update(moved(main, 1_536.0, 0.0)));
        killed(app);

        let (_, _, opens) = opened(&database);
        assert!(opens.maximized);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(specific_position(&opens), Point::new(2_000.0, 40.0));
    }

    #[test]
    fn a_move_before_the_fill_answer_waits_until_fill_is_known() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.25;

        // Opening free: the move arrives before the fill answer, and commits
        // only once the answer for the opening size is in.
        drop(app.update(resized(main, 960.0, 640.0)));
        let free = app.window_geometry.size_there;
        drop(app.update(moved(main, 160.0, 32.0)));
        assert_eq!(app.window_geometry.frame().position(), None);
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        assert_eq!(
            app.window_geometry.frame().position(),
            Some(Point::new(200.0, 40.0))
        );
        settled(&mut app);

        // Moving without a resize once the answer is in commits right away.
        drop(app.update(moved(main, 240.0, 64.0)));
        assert_eq!(
            app.window_geometry.frame().position(),
            Some(Point::new(300.0, 80.0))
        );

        // Maximizing: the move to the monitor's corner arrives before the
        // fill answer and must not overwrite the window's own place.
        drop(app.update(resized(main, 1_536.0, 864.0)));
        let whole = app.window_geometry.size_there;
        drop(app.update(moved(main, 0.0, 0.0)));
        assert_eq!(
            app.window_geometry.frame().position(),
            Some(Point::new(300.0, 80.0))
        );
        drop(app.update(filled(&app, main, MAXIMIZED, whole)));
        assert_eq!(
            app.window_geometry.frame().position(),
            Some(Point::new(300.0, 80.0))
        );

        // Unmaximizing: when the fill answer arrives before the restored move
        // settles, the monitor's corner is still not saved as the window's own.
        drop(app.update(resized(main, 960.0, 640.0)));
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        assert_eq!(
            app.window_geometry.frame().position(),
            Some(Point::new(300.0, 80.0))
        );

        // Maximizing again with the move before the fill answer keeps the
        // free corner and size across restarts.
        drop(app.update(resized(main, 1_536.0, 864.0)));
        drop(app.update(moved(main, 0.0, 0.0)));
        drop(app.update(filled(&app, main, MAXIMIZED, whole)));
        killed(app);

        let (_, _, opens) = opened(&database);
        assert!(opens.maximized);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(specific_position(&opens), Point::new(300.0, 80.0));
    }

    #[test]
    fn a_filled_window_moved_to_another_monitor_opens_there_next_time() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        drop(app.update(resized(main, 1_200.0, 800.0)));
        let free = app.window_geometry.size_there;
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        settled(&mut app);
        drop(app.update(moved(main, 300.0, 80.0)));

        // Maximizing on the first monitor keeps the free corner inside it.
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        let monitor_one = app.window_geometry.size_there;
        drop(app.update(moved(main, 0.0, 0.0)));
        drop(app.update(filled(&app, main, MAXIMIZED, monitor_one)));
        assert_eq!(
            app.window_geometry.frame().position(),
            Some(Point::new(300.0, 80.0))
        );

        // Moving the maximized window to a second monitor of the same size
        // sends no resize; the saved corner is outside it, so the new
        // monitor's corner is saved.
        drop(app.update(moved(main, 1_920.0, 0.0)));
        killed(app);

        let (mut app, main, opens) = opened(&database);
        assert!(opens.maximized);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(specific_position(&opens), Point::new(1_920.0, 0.0));

        // Moving to a differently sized monitor to the left sends a resize
        // and a move before the fill answer.
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        drop(app.update(moved(main, 1_920.0, 0.0)));
        drop(app.update(filled(&app, main, MAXIMIZED, monitor_one)));
        settled(&mut app);
        drop(app.update(resized(main, 2_560.0, 1_440.0)));
        let monitor_left = app.window_geometry.size_there;
        drop(app.update(moved(main, -2_560.0, 0.0)));
        drop(app.update(filled(&app, main, MAXIMIZED, monitor_left)));
        killed(app);

        let (_, _, opens) = opened(&database);
        assert!(opens.maximized);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(specific_position(&opens), Point::new(-2_560.0, 0.0));
    }

    #[test]
    fn a_state_change_that_keeps_the_size_queries_and_saves_the_new_fill() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.0;

        // Free -> maximized at 1920x1080.
        drop(app.update(resized(main, 1_200.0, 800.0)));
        let free = app.window_geometry.size_there;
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        settled(&mut app);
        drop(app.update(moved(main, 300.0, 80.0)));
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        let whole = app.window_geometry.size_there;
        drop(app.update(moved(main, 0.0, 0.0)));
        drop(app.update(filled(&app, main, MAXIMIZED, whole)));
        assert_eq!(app.window_edge_inset(), 0.0);

        // Another window's state change asks nothing of the main window.
        let other = window_geometry_message(&window::Event::StateChanged, window::Id::unique())
            .expect("state change event");
        let without_query = app.update(other).units();

        // Maximized -> fullscreen with no resize asks the backend and saves
        // fullscreen while keeping the free size and place.
        let state_changed =
            window_geometry_message(&window::Event::StateChanged, main).expect("state change");
        assert!(app.update(state_changed).units() > without_query);
        drop(app.update(filled(&app, main, FULLSCREEN, whole)));
        assert!(app.window_now().fullscreen && !app.window_now().maximized);
        killed(app);

        let (mut app, main, opens) = opened(&database);
        assert!(opens.fullscreen && !opens.maximized);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(specific_position(&opens), Point::new(300.0, 80.0));

        // Leaving fullscreen to a same-size free window updates fill and
        // restores the resize border without needing a resize event.
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        let whole = app.window_geometry.size_there;
        drop(app.update(filled(&app, main, FULLSCREEN, whole)));
        settled(&mut app);
        let without_query = app
            .update(Message::WindowStateChanged(window::Id::unique()))
            .units();
        assert!(app.update(Message::WindowStateChanged(main)).units() > without_query);
        drop(app.update(filled(&app, main, WindowFill::default(), whole)));
        assert_eq!(app.window_edge_inset(), design::WINDOW_RESIZE_BORDER);
        killed(app);

        let (_, _, opens) = opened(&database);
        assert!(!opens.fullscreen && !opens.maximized);
        assert_eq!(opens.size, Size::new(1_920.0, 1_080.0));
    }

    #[test]
    fn a_stale_fill_answer_at_the_same_size_does_not_overwrite_a_newer_query() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.0;

        drop(app.update(resized(main, 1_200.0, 800.0)));
        let free = app.window_geometry.size_there;
        drop(app.update(filled(&app, main, WindowFill::default(), free)));
        settled(&mut app);
        drop(app.update(moved(main, 300.0, 80.0)));

        // Resize to 1920x1080 starts query 1; before it answers, a same-size
        // `_NET_WM_STATE` change starts query 2 at the same `size_there`.
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        let whole = app.window_geometry.size_there;
        let first_generation = app.window_geometry.fill_query_generation;
        drop(app.update(Message::WindowStateChanged(main)));
        let second_generation = app.window_geometry.fill_query_generation;
        assert!(second_generation > first_generation);

        // Query 2 answers first with fullscreen; a late answer from query 1 at
        // the exact same `whole` size must not overwrite fullscreen.
        drop(app.update(filled_at(main, FULLSCREEN, whole, second_generation)));
        assert!(app.window_now().fullscreen && !app.window_now().maximized);
        drop(app.update(filled_at(main, MAXIMIZED, whole, first_generation)));
        assert!(app.window_now().fullscreen && !app.window_now().maximized);

        // Also when a newer query is already in flight before the earlier one
        // answers: the earlier answer is dropped, then the newer one applies.
        drop(app.update(Message::WindowStateChanged(main)));
        let third_generation = app.window_geometry.fill_query_generation;
        drop(app.update(Message::WindowStateChanged(main)));
        let fourth_generation = app.window_geometry.fill_query_generation;
        drop(app.update(filled_at(
            main,
            WindowFill::default(),
            whole,
            third_generation,
        )));
        assert!(app.window_now().fullscreen);
        drop(app.update(filled_at(main, MAXIMIZED, whole, fourth_generation)));
        assert!(app.window_now().maximized && !app.window_now().fullscreen);
        killed(app);

        let (_, _, opens) = opened(&database);
        assert!(opens.maximized && !opens.fullscreen);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        assert_eq!(specific_position(&opens), Point::new(300.0, 80.0));
    }

    #[test]
    fn a_window_seen_for_the_first_time_opens_as_it_always_has() {
        let (_directory, database) = database();
        let (_, _, opens) = opened(&database);
        assert_eq!(opens.size, Size::new(1_440.0, 900.0));
        assert!(!opens.maximized && !opens.fullscreen);
        assert!(matches!(opens.position, window::Position::Default));
    }

    #[test]
    fn initial_opened_position_is_kept_without_a_drag_and_uses_display_scale() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.25;
        settled(&mut app);
        let message = crate::app::routing::window_geometry_message(
            &window::Event::Opened {
                position: Some(Point::new(0.0, 25.0)),
                size: Size::new(819.2, 544.8),
            },
            main,
        )
        .expect("Opened maps to WindowOpened");
        drop(app.update(message));
        drop(app.update(filled(
            &app,
            main,
            WindowFill::default(),
            app.window_geometry.size_there,
        )));
        killed(app);

        let (_, _, opens) = opened(&database);
        assert_eq!(opens.size, Size::new(1_024.0, 681.0));
        assert_eq!(specific_position(&opens), Point::new(0.0, 25.0));
    }
}
