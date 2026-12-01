//! The chrome's popups as surfaces of their own.
//!
//! A browser page is a native surface that draws over everything the window
//! draws, so a popup drawn in the window was hidden under any page beside
//! it, and the pages were hidden instead while one was open. Where the window
//! system has popups, each chrome popup is an xdg popup instead: the
//! compositor places it beside its opener, above the window and its pages,
//! which stay in view. See [`crate::ui_controls::surface_popover`].
//!
//! It takes no grab. A grab needs the serial of a press still held or a key,
//! and a button acts as its press is let go of. The window keeps the keyboard
//! focus and the shell hands the popup the window's keys, so Tab, Enter,
//! Space and Escape work in it as they did in the window, while a press in
//! the window beyond the opener closes it, as it did. Where the compositor
//! can't move a popup it shows, the popup closes when its opener moves.

use super::chrome_ui::Popup;
use super::*;
use cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::{
    Anchor, Gravity,
};
use cosmic::iced::runtime::platform_specific::{
    self,
    wayland::{
        self as wayland_platform,
        popup::{self as wayland_popup, SctkPopupSettings, SctkPositioner},
    },
};

/// Whether chrome popups are surfaces of their own in this session.
pub(super) fn surfaces() -> bool {
    #[cfg(test)]
    if tests::SURFACES.get() {
        return true;
    }
    crate::window_system::popups_available()
}

/// What the shown surface shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shows {
    /// A chrome popup, beside its opener.
    Popup(Popup),
    /// The command palette or a rename, where the window drew them: near
    /// its top, centred.
    Overlay,
}

/// The chrome popup or overlay shown as a surface, if one is.
#[derive(Default)]
pub(super) struct State {
    shown: Option<Shown>,
    /// The open overlay's surface couldn't be shown, or the compositor
    /// closed it, so until it closes the overlay is drawn in the window,
    /// hiding pages as it did, with what was typed into it kept.
    overlay_in_window: bool,
    /// The open overlay's surface has opened once, so its field has had
    /// the keyboard and what it opened with selected: shown again, it gets
    /// the keyboard back without its draft being selected to be typed over.
    overlay_was_shown: bool,
}

struct Shown {
    shows: Shows,
    surface: window::Id,
    /// Where the popup's opener, or the overlay's place, was laid out, in
    /// the window's coordinates, at the interface scale it was placed at.
    anchor: iced::Rectangle,
    ui_scale: f32,
    /// Whether the surface has opened, and the keyboard been put in it.
    opened: bool,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// What `0` shows is laid out to go here, in the window's coordinates:
    /// when it opens, and whenever that moves after.
    Placed(Shows, iced::Rectangle),
    /// Surface `0` should have opened by now.
    Due(window::Id),
}

/// How long a surface may take to open before its popup gives up on it:
/// the shell drops a popup it couldn't create without saying so.
const OPEN_DEADLINE: Duration = Duration::from_secs(2);

/// Constraint adjustments: slide along the output's edge, and flip above
/// the opener when there is no room below.
const SLIDE_X: u32 = 1;
const SLIDE_Y: u32 = 2;
const FLIP_Y: u32 = 8;

/// Where what `shows` goes, from `anchor`, in the window's coordinates, in
/// the window's surface pixels, which the interface scale `scale` enlarges
/// its coordinates to: a popup centred below its opener, an overlay centred
/// on its place with its top at the place's. `size`, when given, is the
/// size it opens at; moved, it keeps the size it took.
fn positioner(
    shows: Shows,
    anchor: iced::Rectangle,
    scale: f32,
    size: Option<(u32, u32)>,
) -> SctkPositioner {
    let px = |length: f32| (length * scale).round() as i32;
    let (x, y) = (px(anchor.x), px(anchor.y));
    let (anchor_edge, constraint_adjustment) = match shows {
        Shows::Popup(_) => (Anchor::Bottom, SLIDE_X | SLIDE_Y | FLIP_Y),
        // An overlay has no opener to flip around.
        Shows::Overlay => (Anchor::Top, SLIDE_X | SLIDE_Y),
    };
    SctkPositioner {
        size,
        anchor_rect: iced::Rectangle {
            x,
            y,
            width: (px(anchor.x + anchor.width) - x).max(1),
            height: (px(anchor.y + anchor.height) - y).max(1),
        },
        anchor: anchor_edge,
        gravity: Gravity::Bottom,
        constraint_adjustment,
        offset: (0, 0),
        reactive: true,
        ..Default::default()
    }
}

/// What following the opener to `anchor` at interface scale `ui_scale`
/// does to the shown popup.
#[derive(Debug, PartialEq)]
enum Follow {
    Stays,
    Moves,
    /// The compositor can't move a popup it shows.
    Closes,
}

impl Shown {
    fn follow(&mut self, anchor: iced::Rectangle, ui_scale: f32, repositions: bool) -> Follow {
        if self.anchor == anchor && self.ui_scale == ui_scale {
            Follow::Stays
        } else if repositions {
            self.anchor = anchor;
            self.ui_scale = ui_scale;
            Follow::Moves
        } else {
            Follow::Closes
        }
    }
}

impl Cagents {
    /// Whether the palette or a rename is open over the window.
    fn window_overlay_open(&self) -> bool {
        self.palette.is_open() || self.chrome_ui.is_renaming()
    }

    /// Whether the palette or a rename is open in a surface of its own,
    /// which the keyboard is in.
    pub(super) fn window_overlay_holds_surface(&self) -> bool {
        self.window_overlay_open() && self.window_overlay_is_surface()
    }

    /// Whether the palette and renames are drawn as surfaces of their own,
    /// so the pages beside them stay in view.
    pub(super) fn window_overlay_is_surface(&self) -> bool {
        surfaces() && !self.chrome_popup.overlay_in_window
    }

    /// Whether what `shows` is open.
    fn shows_open(&self, shows: Shows) -> bool {
        match shows {
            Shows::Popup(popup) => self.chrome_ui.open_popup() == Some(popup),
            Shows::Overlay => self.window_overlay_open(),
        }
    }

    /// The window overlay's place, for the window to lay out where it would
    /// draw the overlay itself, while the overlay is open and drawn as a
    /// surface: see [`crate::ui_controls::surface_overlay_anchor`].
    pub(super) fn window_overlay_anchor(&self) -> Option<Element<'_, Message>> {
        if !self.window_overlay_is_surface() || !self.window_overlay_open() {
            return None;
        }
        let place = iced::widget::Space::new().width(Length::Fill).height(0);
        Some(crate::ui_controls::surface_overlay_anchor(
            place,
            (!self.modal_is_open()).then(|| {
                Box::new(|at| Message::ChromePopup(Action::Placed(Shows::Overlay, at)))
                    as Box<dyn Fn(iced::Rectangle) -> Message>
            }),
        ))
    }

    pub(super) fn update_chrome_popup(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Placed(shows, anchor) => {
                if !self.shows_open(shows) || self.modal_is_open() {
                    return Task::none();
                }
                // There is one popup surface at a time, and the palette or a
                // rename is the one the keyboard is in.
                if matches!(shows, Shows::Popup(_)) && self.window_overlay_holds_surface() {
                    self.chrome_ui.close();
                    return self.refocus_window_overlay();
                }
                if shows == Shows::Overlay && !self.window_overlay_is_surface() {
                    return Task::none();
                }
                let ui_scale = self.settings.ui_scale;
                let Some(shown) = self
                    .chrome_popup
                    .shown
                    .as_mut()
                    .filter(|shown| shown.shows == shows)
                else {
                    if shows == Shows::Overlay {
                        // The overlay takes the place of a popup open with it.
                        self.chrome_ui.close();
                    }
                    let replaced = self.destroy_chrome_popup();
                    return replaced.chain(self.show_chrome_popup(shows, anchor));
                };
                match shown.follow(anchor, ui_scale, crate::window_system::popups_reposition()) {
                    Follow::Stays => Task::none(),
                    Follow::Moves => {
                        let reposition = wayland_popup::Action::Reposition {
                            id: shown.surface,
                            positioner: positioner(shows, anchor, ui_scale, None),
                        };
                        cosmic::iced::runtime::task::effect(
                            cosmic::iced::runtime::Action::PlatformSpecific(
                                platform_specific::Action::Wayland(
                                    wayland_platform::Action::Popup(reposition),
                                ),
                            ),
                        )
                    }
                    // An overlay the reader is typing into opens again where
                    // its place has gone.
                    Follow::Closes if shows == Shows::Overlay => {
                        let closed = self.destroy_chrome_popup();
                        closed.chain(self.show_chrome_popup(shows, anchor))
                    }
                    Follow::Closes => self.give_up_chrome_popup(shows),
                }
            }
            Action::Due(surface) => match &self.chrome_popup.shown {
                Some(shown) if shown.surface == surface && !shown.opened => {
                    tracing::debug!(shows = ?shown.shows, "a chrome surface never opened");
                    self.give_up_chrome_popup(shown.shows)
                }
                _ => Task::none(),
            },
        }
    }

    /// Gives up showing what `shows` as a surface where it belongs, and
    /// takes its surface down. A popup closes, and the keyboard that was in
    /// it goes back to its opener, as Escape sends it. An overlay, which
    /// the reader is typing into, is drawn in the window instead.
    fn give_up_chrome_popup(&mut self, shows: Shows) -> Task<Message> {
        let destroyed = self.destroy_chrome_popup();
        match shows {
            Shows::Popup(popup) => {
                self.chrome_ui.close();
                Task::batch([
                    destroyed,
                    crate::ui_controls::return_focus(popup.opener()).map(cosmic::Action::App),
                ])
            }
            Shows::Overlay => {
                tracing::debug!("the palette's surface isn't shown; drawing it in the window");
                self.chrome_popup.overlay_in_window = true;
                destroyed.chain(self.refocus_window_overlay())
            }
        }
    }

    /// Opens what `shows` as a surface at `anchor`.
    fn show_chrome_popup(&mut self, shows: Shows, anchor: iced::Rectangle) -> Task<Message> {
        let Some(parent) = self.core.main_window_id() else {
            return self.give_up_chrome_popup(shows);
        };
        let ui_scale = self.settings.ui_scale;
        let surface = window::Id::unique();
        self.chrome_popup.shown = Some(Shown {
            shows,
            surface,
            anchor,
            ui_scale,
            opened: false,
        });
        // The surface takes the size its content lays out at; it opens at
        // this estimate of it, its width as the content sets it.
        let width = match shows {
            Shows::Popup(Popup::NewTab) => design::COMMAND_POPOVER_WIDTH + 2.0 * space::XS,
            Shows::Popup(Popup::Notices | Popup::Update) => {
                design::NOTICE_POPOVER_WIDTH + 2.0 * space::XS
            }
            Shows::Popup(Popup::Attention) => {
                (self.window_width - 16.0).clamp(160.0, 420.0) + 2.0 * space::XS
            }
            Shows::Overlay => self.window_overlay_width(),
        };
        let size = (
            (width * ui_scale).ceil() as u32,
            (240.0 * ui_scale).ceil() as u32,
        );
        let action = cosmic::surface::action::app_popup::<Cagents>(
            |_| Default::default(),
            move |_| SctkPopupSettings {
                parent,
                id: surface,
                positioner: positioner(shows, anchor, ui_scale, Some(size)),
                parent_size: None,
                grab: false,
                takes_keyboard: true,
                close_with_children: true,
                input_zone: None,
            },
            Some(Box::new(move |app: &Cagents| {
                app.chrome_popup_view(surface).map(cosmic::Action::App)
            })),
        );
        Task::batch([
            cosmic::surface::surface_task(action),
            cosmic::task::future(async move {
                tokio::time::sleep(OPEN_DEADLINE).await;
                Message::ChromePopup(Action::Due(surface))
            }),
        ])
    }

    /// Takes the shown surface down, if there is one.
    fn destroy_chrome_popup(&mut self) -> Task<Message> {
        match self.chrome_popup.shown.take() {
            Some(shown) => {
                cosmic::surface::surface_task(cosmic::surface::action::destroy_popup(shown.surface))
            }
            None => Task::none(),
        }
    }

    /// What surface `surface` draws, while it is the shown one.
    fn chrome_popup_view(&self, surface: window::Id) -> Element<'_, Message> {
        let shown = self
            .chrome_popup
            .shown
            .as_ref()
            .filter(|shown| shown.surface == surface && self.shows_open(shown.shows));
        match shown {
            Some(Shown {
                shows: Shows::Popup(popup),
                ui_scale,
                ..
            }) => crate::ui_controls::popover_surface(
                self.chrome_popup_content(*popup),
                popup.close(),
                *ui_scale,
            ),
            Some(Shown {
                shows: Shows::Overlay,
                ui_scale,
                ..
            }) => match self
                .palette_surface()
                .or_else(|| self.pane_rename_surface())
            {
                Some(overlay) => crate::ui_controls::overlay_surface(overlay, *ui_scale),
                None => iced::widget::Space::new().into(),
            },
            None => iced::widget::Space::new().into(),
        }
    }

    /// After an update's `task`, takes the shown surface down once what it
    /// shows has closed, another popup has taken its place, or a dialog has
    /// opened over the window; and once the interface scale has changed
    /// under it, which closes a popup and places an overlay afresh.
    pub(super) fn reconcile_chrome_popup(&mut self, task: Task<Message>) -> Task<Message> {
        // Each opening of the overlay tries a surface afresh.
        if !self.window_overlay_open() {
            self.chrome_popup.overlay_in_window = false;
            self.chrome_popup.overlay_was_shown = false;
        }
        let Some(shown) = &self.chrome_popup.shown else {
            return task;
        };
        let shows = shown.shows;
        if !self.shows_open(shows) || self.modal_is_open() {
            return Task::batch([task, self.destroy_chrome_popup()]);
        }
        // Its surface pixels were placed at the interface scale it opened
        // at, and an opener at the window's start keeps its place in the
        // window's own coordinates at another. The overlay's place, as wide
        // as the window, is laid out anew at the new scale and placed again.
        if shown.ui_scale != self.settings.ui_scale {
            return Task::batch([
                task,
                match shows {
                    Shows::Popup(_) => self.give_up_chrome_popup(shows),
                    Shows::Overlay => self.destroy_chrome_popup(),
                },
            ]);
        }
        task
    }

    /// The compositor closed surface `window`: if it was the shown one,
    /// what it shows closes, and the keyboard that was in it goes back to
    /// where closing it sends it.
    pub(super) fn chrome_popup_surface_closed(&mut self, window: window::Id) -> Task<Message> {
        match self.chrome_popup.shown.take() {
            Some(shown) if shown.surface == window => match shown.shows {
                Shows::Popup(popup) => {
                    self.chrome_ui.close();
                    crate::ui_controls::return_focus(popup.opener()).map(cosmic::Action::App)
                }
                // The reader may be typing into it: it goes on in the window.
                Shows::Overlay => {
                    self.chrome_popup.shown = Some(shown);
                    self.give_up_chrome_popup(Shows::Overlay)
                }
            },
            shown => {
                self.chrome_popup.shown = shown;
                Task::none()
            }
        }
    }

    /// Surface `window` opened: if it is the shown one, the keyboard goes
    /// to the control what it shows opens on, which the window focused
    /// before the surface had any.
    pub(super) fn chrome_popup_surface_opened(&mut self, window: window::Id) -> Task<Message> {
        let Some(shown) = self
            .chrome_popup
            .shown
            .as_mut()
            .filter(|shown| shown.surface == window && !shown.opened)
        else {
            return Task::none();
        };
        shown.opened = true;
        match shown.shows {
            Shows::Popup(popup) => self.refocus_chrome_popup(popup),
            Shows::Overlay => {
                let refocus = self.refocus_window_overlay();
                self.chrome_popup.overlay_was_shown = true;
                refocus
            }
        }
    }

    /// Whether the open rename's draft is the reader's own rather than the
    /// title it opened with: its surface has opened before, or text was
    /// typed into it before it had.
    pub(super) fn window_overlay_was_shown(&self) -> bool {
        self.chrome_popup.overlay_was_shown
    }

    /// Text typed into the palette's or a rename's field while its surface
    /// is still opening, which nothing in it can take yet: it goes into the
    /// field as it would have. The rename's title, selected to be typed
    /// over, is replaced by the first of it.
    pub(super) fn window_overlay_type_ahead(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed {
            text: Some(text),
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        let typed = !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo()
            && !text.is_empty()
            && text.chars().all(|character| !character.is_control());
        let opening = self.window_overlay_holds_surface()
            && self
                .chrome_popup
                .shown
                .as_ref()
                .is_none_or(|shown| shown.shows != Shows::Overlay || !shown.opened);
        if !typed || !opening {
            return None;
        }
        if let Some(query) = self.palette.query() {
            let query = format!("{query}{text}");
            return Some(self.update_palette(super::palette_ui::Action::Query(query)));
        }
        if self.palette.is_open() {
            // A shortcut being recorded reads every key itself.
            return None;
        }
        let draft = self.chrome_ui.rename_draft()?;
        let draft = if self.chrome_popup.overlay_was_shown {
            format!("{draft}{text}")
        } else {
            self.chrome_popup.overlay_was_shown = true;
            text.to_string()
        };
        Some(self.update_chrome(chrome_ui::Action::RenameChanged(draft)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::palette_ui::{Action as PaletteAction, MessageBox};

    thread_local! {
        /// Has this thread's tests run as though the window system had
        /// popups.
        pub(super) static SURFACES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Surfaces for as long as it lives.
    struct WithSurfaces;

    impl WithSurfaces {
        fn on() -> Self {
            SURFACES.set(true);
            Self
        }
    }

    impl Drop for WithSurfaces {
        fn drop(&mut self) {
            SURFACES.set(false);
        }
    }

    fn surface_app() -> Cagents {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app
    }

    fn place() -> iced::Rectangle {
        iced::Rectangle::new(iced::Point::new(96.0, 96.0), iced::Size::new(1408.0, 0.0))
    }

    /// The overlay's place is laid out and its surface asked for.
    fn show_overlay(app: &mut Cagents) -> window::Id {
        drop(app.update_chrome_popup(Action::Placed(Shows::Overlay, place())));
        let shown = app
            .chrome_popup
            .shown
            .as_ref()
            .expect("the overlay's surface");
        assert_eq!(shown.shows, Shows::Overlay);
        shown.surface
    }

    fn open_rename(app: &mut Cagents) {
        let card = app.workspace.focused().unwrap();
        drop(app.update_chrome(chrome_ui::Action::Rename(card)));
    }

    fn typed(text: &str) -> keyboard::Event {
        match crate::app::tests::KeyPress::character(text).event() {
            keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                modifiers,
                repeat,
                ..
            } => keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                modifiers,
                text: Some(text.into()),
                repeat,
            },
            _ => unreachable!(),
        }
    }

    /// A title-bar popup asked for over the palette's surface doesn't open,
    /// so it takes neither the surface nor the keyboard from the palette.
    #[test]
    fn a_title_bar_popup_stays_closed_while_the_palette_has_the_surface() {
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        drop(app.update_chrome(chrome_ui::Action::ToggleNewTab));
        assert_eq!(app.chrome_ui.open_popup(), None);
        let shown = app.chrome_popup.shown.as_ref().unwrap();
        assert_eq!((shown.shows, shown.surface), (Shows::Overlay, surface));
        assert!(app.palette.is_open());
    }

    /// A surface slow to open draws that one opening in the window; the
    /// next one tries a surface again.
    #[test]
    fn a_slow_surface_falls_back_for_that_opening_only() {
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        drop(app.update_chrome_popup(Action::Due(surface)));
        assert!(app.chrome_popup.shown.is_none());
        assert!(!app.window_overlay_is_surface());
        assert!(app.palette.is_open(), "the palette goes on in the window");
        drop(app.update_palette(PaletteAction::Close));
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.window_overlay_is_surface());
        drop(app.update_palette(PaletteAction::Open));
        show_overlay(&mut app);
    }

    /// Where the compositor can't move a popup, an overlay whose place
    /// moved opens again there, still as a surface.
    #[test]
    fn a_moved_overlay_opens_again_where_its_place_went() {
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        let moved = iced::Rectangle::new(iced::Point::new(96.0, 96.0), iced::Size::new(900.0, 0.0));
        drop(app.update_chrome_popup(Action::Placed(Shows::Overlay, moved)));
        let shown = app.chrome_popup.shown.as_ref().expect("opened again");
        assert_ne!(shown.surface, surface);
        assert_eq!(shown.anchor, moved);
        assert!(app.window_overlay_is_surface());
    }

    /// The rename's title is selected to be typed over once: once its
    /// surface has opened, showing it again keeps the reader's draft, and
    /// a compositor closing it carries the draft on in the window.
    #[test]
    fn a_rename_keeps_its_draft_through_its_surface_closing() {
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        open_rename(&mut app);
        let surface = show_overlay(&mut app);
        assert!(!app.window_overlay_was_shown());
        drop(app.chrome_popup_surface_opened(surface));
        assert!(app.window_overlay_was_shown());
        drop(app.update_chrome(chrome_ui::Action::RenameChanged("Logs".into())));
        drop(app.chrome_popup_surface_closed(surface));
        assert_eq!(app.chrome_ui.rename_draft(), Some("Logs"));
        assert!(!app.window_overlay_is_surface(), "it goes on in the window");
        assert!(app.window_overlay_was_shown());
    }

    /// Text typed before the surface has the keyboard goes into the field:
    /// the rename's first letter replaces the title it opened with.
    #[test]
    fn text_typed_while_the_surface_opens_reaches_the_field() {
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        open_rename(&mut app);
        let surface = show_overlay(&mut app);
        for letter in ["L", "o"] {
            assert!(app.window_overlay_type_ahead(&typed(letter)).is_some());
        }
        assert_eq!(app.chrome_ui.rename_draft(), Some("Lo"));
        drop(app.chrome_popup_surface_opened(surface));
        assert!(
            app.window_overlay_type_ahead(&typed("g")).is_none(),
            "once open, its field takes the text itself"
        );
        drop(app.update_chrome(chrome_ui::Action::RenameCancel));
        drop(app.reconcile_chrome_popup(Task::none()));
        drop(app.update_palette(PaletteAction::Open));
        assert!(app.window_overlay_type_ahead(&typed("t")).is_some());
        assert_eq!(app.palette.query(), Some("t"));
    }

    /// A palette command that opens a rename keeps the one surface, which
    /// shows the rename in the palette's place.
    #[test]
    fn a_rename_from_the_palette_keeps_its_surface() {
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        drop(app.chrome_popup_surface_opened(surface));
        let card = app.workspace.focused().unwrap();
        drop(
            app.update_palette(PaletteAction::Run(MessageBox(Box::new(Message::ChromeUi(
                chrome_ui::Action::Rename(card),
            ))))),
        );
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(!app.palette.is_open());
        assert!(app.chrome_ui.is_renaming());
        let shown = app.chrome_popup.shown.as_ref().expect("the surface stays");
        assert_eq!(shown.surface, surface);
    }

    fn shown() -> Shown {
        Shown {
            shows: Shows::Popup(Popup::NewTab),
            surface: window::Id::unique(),
            anchor: iced::Rectangle::new(iced::Point::new(10.0, 4.0), iced::Size::new(32.0, 32.0)),
            ui_scale: 1.0,
            opened: true,
        }
    }

    #[test]
    fn the_popup_opens_centred_below_its_opener_in_surface_pixels() {
        let anchor = iced::Rectangle::new(iced::Point::new(10.2, 4.0), iced::Size::new(32.0, 30.0));
        let positioner = positioner(Shows::Popup(Popup::NewTab), anchor, 1.25, Some((300, 200)));
        assert_eq!(
            (
                positioner.anchor_rect.x,
                positioner.anchor_rect.y,
                positioner.anchor_rect.width,
                positioner.anchor_rect.height,
            ),
            (13, 5, 40, 38)
        );
        assert_eq!(positioner.anchor, Anchor::Bottom);
        assert_eq!(positioner.gravity, Gravity::Bottom);
        assert_eq!(positioner.size, Some((300, 200)));
    }

    /// The palette's surface goes where the window drew it: centred on its
    /// place, its top at the place's, without flipping above it.
    #[test]
    fn the_overlay_opens_centred_with_its_top_at_its_place() {
        let place =
            iced::Rectangle::new(iced::Point::new(96.0, 96.0), iced::Size::new(1408.0, 0.0));
        let positioner = positioner(Shows::Overlay, place, 1.25, None);
        assert_eq!(
            (
                positioner.anchor_rect.x,
                positioner.anchor_rect.y,
                positioner.anchor_rect.width,
                positioner.anchor_rect.height,
            ),
            (120, 120, 1760, 1)
        );
        assert_eq!(positioner.anchor, Anchor::Top);
        assert_eq!(positioner.gravity, Gravity::Bottom);
        assert_eq!(positioner.constraint_adjustment & FLIP_Y, 0);
    }

    #[test]
    fn a_moved_opener_moves_the_popup_only_where_the_compositor_can() {
        let moved = iced::Rectangle::new(iced::Point::new(60.0, 4.0), iced::Size::new(32.0, 32.0));
        let mut popup = shown();
        let anchor = popup.anchor;
        assert_eq!(popup.follow(anchor, 1.0, true), Follow::Stays);
        assert_eq!(popup.follow(anchor, 1.0, false), Follow::Stays);
        assert_eq!(popup.follow(moved, 1.0, false), Follow::Closes);
        assert_eq!(popup.anchor, anchor, "a popup that closes isn't moved");
        assert_eq!(popup.follow(moved, 1.0, true), Follow::Moves);
        assert_eq!(popup.anchor, moved);
        assert_eq!(
            popup.follow(moved, 1.5, true),
            Follow::Moves,
            "a new interface scale moves its surface pixels"
        );
    }
}
