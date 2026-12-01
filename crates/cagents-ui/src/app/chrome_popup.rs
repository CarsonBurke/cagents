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

/// The chrome popup shown as a surface, if one is.
#[derive(Default)]
pub(super) struct State {
    shown: Option<Shown>,
}

struct Shown {
    popup: Popup,
    surface: window::Id,
    /// Where the popup's opener was laid out, in the window's coordinates,
    /// at the interface scale it was placed at.
    anchor: iced::Rectangle,
    ui_scale: f32,
    /// Whether the surface has opened, and the keyboard been put in it.
    opened: bool,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Chrome popup `popup`'s opener is laid out here, in the window's
    /// coordinates: when it opens, and whenever the opener moves after.
    Placed(Popup, iced::Rectangle),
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

/// Where a popup opened from `anchor`, in the window's coordinates, goes:
/// centred below it, as the window drew it, in the window's surface pixels,
/// which the interface scale `scale` enlarges its coordinates to. `size`,
/// when given, is the size it opens at; moved, it keeps the size it took.
fn positioner(anchor: iced::Rectangle, scale: f32, size: Option<(u32, u32)>) -> SctkPositioner {
    let px = |length: f32| (length * scale).round() as i32;
    let (x, y) = (px(anchor.x), px(anchor.y));
    SctkPositioner {
        size,
        anchor_rect: iced::Rectangle {
            x,
            y,
            width: (px(anchor.x + anchor.width) - x).max(1),
            height: (px(anchor.y + anchor.height) - y).max(1),
        },
        anchor: Anchor::Bottom,
        gravity: Gravity::Bottom,
        constraint_adjustment: SLIDE_X | SLIDE_Y | FLIP_Y,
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
    pub(super) fn update_chrome_popup(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Placed(popup, anchor) => {
                if self.chrome_ui.open_popup() != Some(popup) || self.modal_is_open() {
                    return Task::none();
                }
                let ui_scale = self.settings.ui_scale;
                let Some(shown) = self
                    .chrome_popup
                    .shown
                    .as_mut()
                    .filter(|shown| shown.popup == popup)
                else {
                    let replaced = self.destroy_chrome_popup();
                    return replaced.chain(self.show_chrome_popup(popup, anchor));
                };
                match shown.follow(anchor, ui_scale, crate::window_system::popups_reposition()) {
                    Follow::Stays => Task::none(),
                    Follow::Moves => {
                        let reposition = wayland_popup::Action::Reposition {
                            id: shown.surface,
                            positioner: positioner(anchor, ui_scale, None),
                        };
                        cosmic::iced::runtime::task::effect(
                            cosmic::iced::runtime::Action::PlatformSpecific(
                                platform_specific::Action::Wayland(
                                    wayland_platform::Action::Popup(reposition),
                                ),
                            ),
                        )
                    }
                    Follow::Closes => self.give_up_chrome_popup(popup),
                }
            }
            Action::Due(surface) => match &self.chrome_popup.shown {
                Some(shown) if shown.surface == surface && !shown.opened => {
                    tracing::debug!(popup = ?shown.popup, "a chrome popup's surface never opened");
                    self.give_up_chrome_popup(shown.popup)
                }
                _ => Task::none(),
            },
        }
    }

    /// Closes popup `popup`, which can't be shown where it belongs, and
    /// takes its surface down. The keyboard was in it, so it goes back to
    /// the popup's opener, as Escape sends it.
    fn give_up_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        self.chrome_ui.close();
        Task::batch([
            self.destroy_chrome_popup(),
            crate::ui_controls::return_focus(popup.opener()).map(cosmic::Action::App),
        ])
    }

    /// Opens chrome popup `popup` as a surface beside its opener at `anchor`.
    fn show_chrome_popup(&mut self, popup: Popup, anchor: iced::Rectangle) -> Task<Message> {
        let Some(parent) = self.core.main_window_id() else {
            return self.give_up_chrome_popup(popup);
        };
        let ui_scale = self.settings.ui_scale;
        let surface = window::Id::unique();
        self.chrome_popup.shown = Some(Shown {
            popup,
            surface,
            anchor,
            ui_scale,
            opened: false,
        });
        // The surface takes the size its content lays out at; it opens at
        // this estimate of it, its width as the content sets it.
        let width = match popup {
            Popup::NewTab => design::COMMAND_POPOVER_WIDTH,
            Popup::Notices => design::NOTICE_POPOVER_WIDTH,
            Popup::Attention => (self.window_width - 16.0).clamp(160.0, 420.0),
            Popup::Update => design::NOTICE_POPOVER_WIDTH,
        } + 2.0 * space::XS;
        let size = (
            (width * ui_scale).ceil() as u32,
            (240.0 * ui_scale).ceil() as u32,
        );
        let action = cosmic::surface::action::app_popup::<Cagents>(
            |_| Default::default(),
            move |_| SctkPopupSettings {
                parent,
                id: surface,
                positioner: positioner(anchor, ui_scale, Some(size)),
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

    /// Takes the shown popup's surface down, if there is one.
    fn destroy_chrome_popup(&mut self) -> Task<Message> {
        match self.chrome_popup.shown.take() {
            Some(shown) => {
                cosmic::surface::surface_task(cosmic::surface::action::destroy_popup(shown.surface))
            }
            None => Task::none(),
        }
    }

    /// The chrome popup drawn in surface `surface`, while it is the shown one.
    fn chrome_popup_view(&self, surface: window::Id) -> Element<'_, Message> {
        match self.chrome_popup.shown.as_ref().filter(|shown| {
            shown.surface == surface && self.chrome_ui.open_popup() == Some(shown.popup)
        }) {
            Some(shown) => crate::ui_controls::popover_surface(
                self.chrome_popup_content(shown.popup),
                shown.popup.close(),
                shown.ui_scale,
            ),
            None => iced::widget::Space::new().into(),
        }
    }

    /// After an update's `task`, takes the shown popup's surface down once
    /// its popup has closed, another has taken its place, or a dialog has
    /// opened over the window; and closes it once the interface scale has
    /// changed under it.
    pub(super) fn reconcile_chrome_popup(&mut self, task: Task<Message>) -> Task<Message> {
        let Some(shown) = &self.chrome_popup.shown else {
            return task;
        };
        let popup = shown.popup;
        if self.chrome_ui.open_popup() != Some(popup) || self.modal_is_open() {
            return Task::batch([task, self.destroy_chrome_popup()]);
        }
        // Its surface pixels were placed at the interface scale it opened
        // at, and an opener at the window's start keeps its place in the
        // window's own coordinates at another.
        if shown.ui_scale != self.settings.ui_scale {
            return Task::batch([task, self.give_up_chrome_popup(popup)]);
        }
        task
    }

    /// The compositor closed surface `window`: if it was the shown popup's,
    /// the popup closes, and the keyboard that was in it goes back to its
    /// opener.
    pub(super) fn chrome_popup_surface_closed(&mut self, window: window::Id) -> Task<Message> {
        match self.chrome_popup.shown.take() {
            Some(shown) if shown.surface == window => {
                self.chrome_ui.close();
                crate::ui_controls::return_focus(shown.popup.opener()).map(cosmic::Action::App)
            }
            shown => {
                self.chrome_popup.shown = shown;
                Task::none()
            }
        }
    }

    /// Surface `window` opened: if it is the shown popup's, the keyboard
    /// goes to the control the popup opens on, which the window focused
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
        let popup = shown.popup;
        self.refocus_chrome_popup(popup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown() -> Shown {
        Shown {
            popup: Popup::NewTab,
            surface: window::Id::unique(),
            anchor: iced::Rectangle::new(iced::Point::new(10.0, 4.0), iced::Size::new(32.0, 32.0)),
            ui_scale: 1.0,
            opened: true,
        }
    }

    #[test]
    fn the_popup_opens_centred_below_its_opener_in_surface_pixels() {
        let anchor = iced::Rectangle::new(iced::Point::new(10.2, 4.0), iced::Size::new(32.0, 30.0));
        let positioner = positioner(anchor, 1.25, Some((300, 200)));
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
