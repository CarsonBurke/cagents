//! The window's size, how it fills its screen and where it is: what it opens
//! with next time, and what the process that takes its place is told of it. A
//! tiling compositor sizes a window as it likes either way.

use super::*;
use cosmic::iced::{Point, Size};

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

    /// `settings` for a window that opens as this one was. Where the window
    /// chooses its place, the shell keeps all of it on a monitor.
    pub(super) fn placed(&self, settings: window::Settings) -> window::Settings {
        window::Settings {
            size: self.size().unwrap_or(settings.size),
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
    pub maximized: bool,
    pub fullscreen: bool,
    /// Whether a Wayland compositor has tiled it along any edge.
    pub tiled: bool,
    pub focused: bool,
}

impl WindowNow {
    /// `settings` for a window that is to look like this one from its first
    /// picture on. Its place, which Wayland says nothing of, is in the view it
    /// saved.
    pub(super) fn placed(&self, settings: window::Settings) -> window::Settings {
        let frame = WindowFrame {
            width: self.width,
            height: self.height,
            ..WindowFrame::default()
        };
        // Filling its screen, it goes back to the size it had before.
        let size = (!self.maximized && !self.fullscreen)
            .then(|| frame.size())
            .flatten();
        window::Settings {
            size: size.unwrap_or(settings.size),
            maximized: self.maximized,
            fullscreen: self.fullscreen,
            ..settings
        }
    }
}

impl Cagents {
    /// The window as it is, for the process that takes its place.
    pub fn window_now(&self) -> WindowNow {
        self.window_geometry.now(self.refresh_ui.focused)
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

#[cfg(test)]
mod tests {
    use super::super::tests::alt_tab_test_app;
    use super::super::window_lifecycle::WindowFill;
    use super::*;

    const MAXIMIZED: WindowFill = WindowFill {
        maximized: true,
        fullscreen: false,
    };

    /// A process of the window kept in `database`, and how the window opens.
    fn opened(database: &Path) -> (Cagents, window::Id, window::Settings) {
        let (session, _) = SessionRuntime::open(
            database.to_owned(),
            crate::model::BootId::new("window-frame"),
        )
        .unwrap();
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
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(resized(main, 1_200.0, 800.0)));
        let fullscreen = WindowFill {
            maximized: false,
            fullscreen: true,
        };
        drop(app.update(state(main, fullscreen)));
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
        drop(app.update(state(main, MAXIMIZED)));
        drop(app.update(resized(main, 1_920.0, 1_080.0)));
        assert!(app.window_now().maximized);
        killed(app);

        // The person maximizes that one.
        let (mut app, main, opens) = opened(&database);
        assert!(!opens.maximized);
        drop(app.update(state(main, MAXIMIZED)));
        drop(app.update(state(main, WindowFill::default())));
        drop(app.update(state(main, MAXIMIZED)));
        killed(app);
        assert!(opened(&database).2.maximized);
    }

    /// X11 tells the size first, and what it was the size of when asked.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_window_on_x11_opens_at_the_size_and_place_it_was_left_at() {
        let (_directory, database) = database();
        let (mut app, main, _) = opened(&database);
        app.settings.ui_scale = 1.25;
        drop(app.update(resized(main, 960.0, 640.0)));
        drop(app.update(Message::WindowFilled(main, WindowFill::default())));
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
        drop(app.update(Message::WindowFilled(main, MAXIMIZED)));
        killed(app);

        let (_, _, opens) = opened(&database);
        assert!(opens.maximized);
        assert_eq!(opens.size, Size::new(1_200.0, 800.0));
        let window::Position::Specific(position) = opens.position else {
            panic!("the window opens where the system likes");
        };
        assert_eq!(position, Point::new(2_000.0, 40.0));
    }

    #[test]
    fn a_window_seen_for_the_first_time_opens_as_it_always_has() {
        let (_directory, database) = database();
        let (_, _, opens) = opened(&database);
        assert_eq!(opens.size, Size::new(1_440.0, 900.0));
        assert!(!opens.maximized && !opens.fullscreen);
        assert!(matches!(opens.position, window::Position::Default));
    }
}
