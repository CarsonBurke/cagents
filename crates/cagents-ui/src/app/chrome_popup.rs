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
    /// An overlay's surface failed to open, so overlays are drawn in the
    /// window for the rest of the session, hiding pages as they did.
    overlay_in_window: bool,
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
                if matches!(shows, Shows::Popup(_))
                    && self.window_overlay_open()
                    && self.window_overlay_is_surface()
                {
                    self.chrome_ui.close();
                    return Task::none();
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
                tracing::warn!("the palette's surface couldn't be shown; drawing it in the window");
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
                Shows::Overlay if self.palette.is_open() => {
                    self.update_palette(super::palette_ui::Action::Close)
                }
                Shows::Overlay => self.update_chrome(chrome_ui::Action::RenameCancel),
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
            Shows::Overlay => self.refocus_window_overlay(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
