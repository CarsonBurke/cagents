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
//!
//! A dialog, or the workspace switcher, is a surface as wide and as tall as
//! the window, laid over it, with its scrim and its card, so the pages under
//! it stay in view, dimmed as the rest of the window is. Until the surface
//! opens, the window keeps the dialog in its place without drawing it,
//! dimmed as the scrim dims it, and keeps the keyboard: the focus the
//! dialog's opening gives a control, and any keys typed meanwhile, reach it
//! there. Once the surface is open, the focused control's focus moves to
//! the surface's copy, and only then does the surface take the window's
//! keys.
//!
//! The switcher is held for moments at a time, often less than the
//! compositor takes to open a surface, so it is shown from the first frame.
//! With no page in view to keep, the window draws it, as it always did.
//! With one, the window draws it, hiding the pages as it did, until its
//! surface is up; then the pages come back, dimmed, under the surface, and
//! the window keeps only what stops keys and presses reaching the panes.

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
    /// The dialog over the window, or the workspace switcher, over the
    /// whole of it.
    Modal,
}

/// How the window keeps the workspace switcher: see
/// [`Cagents::switcher_in_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SwitcherInWindow {
    /// Drawn, where there are no surfaces.
    Drawn,
    /// Drawn, over everything but a dialog, while it has no surface up.
    Kept,
    /// Only stopping keys and presses, under its surface.
    Covered,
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
    /// The open dialog's surface couldn't be shown, or the compositor
    /// closed it, so until no dialog is open they are drawn in the window,
    /// hiding pages as they did.
    modal_in_window: bool,
    /// The workspace switcher opened with no browser page in view to keep,
    /// so for its hold the window draws it, as it always did.
    switcher_in_window: bool,
    /// Whether the window has drawn the held switcher yet, which its
    /// surface waits for.
    switcher_frame: SwitcherFrame,
}

/// Whether the window has drawn the workspace switcher it holds. Its
/// surface is asked for only once it has: asked for in the update that
/// opens the switcher, the session's first popup surface held up the
/// window's frame for tens of milliseconds, while the pages it hides went
/// at once, leaving their panes blank.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SwitcherFrame {
    /// No switcher is held, or its surface hasn't been wanted yet.
    #[default]
    Unseen,
    /// Its surface waits for the window's next frame.
    Awaited,
    /// The window has drawn it.
    Drawn,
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
    /// For a dialog, the size it was asked for, in the window's surface
    /// pixels; and whether the focus its copy in the window had has moved
    /// to the surface, and to which control, for the window's copy to take
    /// back if the compositor closes the surface.
    size: (u32, u32),
    focus_moved: bool,
    focused: Option<widget::Id>,
    /// Whether the compositor last said the surface has the keyboard. Only
    /// a surface that once had it can be said to have lost it.
    keyboard: Option<bool>,
    /// When the keyboard was last on its way to it: as it was asked for,
    /// and as the window then gave up the keyboard. A surface not yet told
    /// it has the keyboard waits for it [`KEYBOARD_HANDOFF`] from then.
    handoff: std::time::Instant,
}

/// How long a surface, such as the palette's, may wait to be told it has the
/// keyboard, from when it was asked for or the window gave the keyboard up,
/// before the window's loss of it counts as leaving the application: a
/// compositor that never gives the surface the keyboard leaves it with the
/// window, and the window losing it long after means the reader went
/// elsewhere. A surface slow to map, whose window gives the keyboard up only
/// as it appears, still has the whole wait from then.
pub(super) const KEYBOARD_HANDOFF: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Debug)]
pub enum Action {
    /// What `0` shows is laid out to go here, in the window's coordinates:
    /// when it opens, and whenever that moves after.
    Placed(Shows, iced::Rectangle),
    /// Surface `0` should have opened by now.
    Due(window::Id),
    /// Dialog surface `0` opened while control `1` had the keyboard in the
    /// window's copy of it.
    ModalFocused(window::Id, Option<widget::Id>),
    /// The window drew a frame while the switcher's surface waited for one.
    SwitcherDrawn,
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
/// its coordinates to: a popup centred below its opener, or above one in
/// the status bar, flipped to the other side where there is no room; an
/// overlay centred on its place with its top at the place's. `size`, when given, is the
/// size it opens at; moved, it keeps the size it took.
fn positioner(
    shows: Shows,
    anchor: iced::Rectangle,
    scale: f32,
    size: Option<(u32, u32)>,
) -> SctkPositioner {
    let px = |length: f32| (length * scale).round() as i32;
    let (x, y) = (px(anchor.x), px(anchor.y));
    let (anchor_edge, gravity, constraint_adjustment) = match shows {
        Shows::Popup(popup) if popup.opens_above() => {
            (Anchor::Top, Gravity::Top, SLIDE_X | SLIDE_Y | FLIP_Y)
        }
        Shows::Popup(_) => (Anchor::Bottom, Gravity::Bottom, SLIDE_X | SLIDE_Y | FLIP_Y),
        // An overlay has no opener to flip around.
        Shows::Overlay => (Anchor::Top, Gravity::Bottom, SLIDE_X | SLIDE_Y),
        Shows::Modal => return modal_positioner(size),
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
        gravity,
        constraint_adjustment,
        offset: (0, 0),
        reactive: true,
        ..Default::default()
    }
}

/// A dialog's surface goes over the window: its top left corner on the
/// window's, never slid or flipped, so a surface resized where it was first
/// placed, as one is without xdg_wm_base 3, stays over the window.
fn modal_positioner(size: Option<(u32, u32)>) -> SctkPositioner {
    SctkPositioner {
        size,
        anchor_rect: iced::Rectangle {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        anchor: Anchor::TopLeft,
        gravity: Gravity::BottomRight,
        constraint_adjustment: 0,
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
    /// Tells of the window's next frame while the switcher's surface waits
    /// for it.
    pub(super) fn chrome_popup_subscription(&self) -> Subscription<Message> {
        match self.core.main_window_id() {
            Some(window) if self.chrome_popup.switcher_frame == SwitcherFrame::Awaited => {
                crate::workspace_widget::animation_frames(window, |_| {
                    Message::ChromePopup(Action::SwitcherDrawn)
                })
            }
            _ => Subscription::none(),
        }
    }

    /// Whether a chrome popup, the palette, a rename, a dialog or the
    /// switcher is shown on a surface of its own.
    pub(super) fn chrome_popup_surface_shown(&self) -> bool {
        self.chrome_popup.shown.is_some()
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

    /// Whether a dialog, or the workspace switcher in front of everything
    /// but a dialog, is open over the whole window. The palette and renames
    /// are in front of the switcher.
    pub(super) fn window_layer_open(&self) -> bool {
        self.modal_is_open() || (self.workspace_switcher_shown() && !self.window_overlay_open())
    }

    /// What is open over the whole window: the dialog, or else the
    /// workspace switcher.
    fn window_layer_view(&self) -> Option<Element<'_, Message>> {
        self.modal_view().or_else(|| {
            (!self.window_overlay_open())
                .then(|| self.workspace_switcher())
                .flatten()
        })
    }

    /// How the window keeps the workspace switcher while it shows.
    ///
    /// Unlike a dialog, it is drawn in the window while its surface opens,
    /// so a hold shorter than that round trip still shows it. Once the
    /// surface is up, the window keeps only a layer that takes the keys and
    /// presses the panes beneath would have had, so the switcher isn't laid
    /// out twice each frame it is held.
    pub(super) fn switcher_in_window(&self) -> Option<SwitcherInWindow> {
        if !self.workspace_switcher_shown() {
            return None;
        }
        if !surfaces() {
            return Some(SwitcherInWindow::Drawn);
        }
        let surface_up = !self.modal_is_open()
            && self.modal_is_surface()
            && self
                .chrome_popup
                .shown
                .as_ref()
                .is_some_and(|shown| shown.shows == Shows::Modal && shown.opened);
        Some(if surface_up {
            SwitcherInWindow::Covered
        } else {
            SwitcherInWindow::Kept
        })
    }

    /// The workspace switcher, for the window to draw over everything but a
    /// dialog: see [`Self::switcher_in_window`].
    pub(super) fn window_switcher(&self) -> Option<Element<'_, Message>> {
        use crate::ui_controls::InWindow;
        Some(match self.switcher_in_window()? {
            SwitcherInWindow::Drawn => self.workspace_switcher()?,
            // Kept in one place however it is drawn, so its list keeps its
            // scroll if its surface is given up before it opens.
            SwitcherInWindow::Kept => {
                crate::ui_controls::dialog_in_window(self.workspace_switcher()?, InWindow::Shown)
            }
            SwitcherInWindow::Covered => crate::ui_controls::dialog_in_window(
                crate::interaction::keyboard_modal(
                    iced::widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill),
                ),
                InWindow::Hidden,
            ),
        })
    }

    /// Whether a browser page's own surface is in view in the window: what
    /// the window draws over its pane is drawn under it.
    fn browser_page_in_view(&self) -> bool {
        #[cfg(test)]
        if tests::PAGE_IN_VIEW.get() {
            return true;
        }
        self.cards.iter().any(|(&card, runtime)| {
            matches!(runtime, CardRuntime::Browser(browser) if browser.document.is_none())
                && self.workspace.visibility(card) == Some(VisibilityClass::Visible)
                && self.pane_inspector_layout(card) != Some(InspectorLayout::Overlay)
        })
    }

    /// Whether the workspace switcher, opening now, goes on a surface of its
    /// own: only to keep a browser page in view under it. Otherwise the
    /// window draws it, on its next frame, as it always did.
    pub(super) fn workspace_switcher_takes_surface(&self) -> bool {
        self.modal_is_surface() && !self.modal_is_open() && self.browser_page_in_view()
    }

    /// Whether dialogs and the workspace switcher are drawn as surfaces of
    /// their own, so the pages under them stay in view.
    pub(super) fn modal_is_surface(&self) -> bool {
        surfaces()
            && !self.chrome_popup.modal_in_window
            && !(self.chrome_popup.switcher_in_window && !self.modal_is_open())
    }

    /// Whether the window draws the workspace switcher in full while its
    /// surface opens. Pages are hidden meanwhile, as a page would draw over
    /// the panel's middle; a hold shorter than the surface takes to open
    /// looks as it did before the switcher had one.
    pub(super) fn switcher_awaits_surface(&self) -> bool {
        !self.modal_is_open()
            && self.modal_is_surface()
            && self.switcher_in_window() == Some(SwitcherInWindow::Kept)
    }

    /// The window's size in its surface pixels, which a dialog's surface
    /// takes; `None` before the window has been sized.
    fn modal_size(&self) -> Option<(u32, u32)> {
        let ui_scale = self.settings.ui_scale;
        let px = |length: f32| (length * ui_scale).round();
        let (width, height) = (
            px(self.window_geometry.width),
            px(self.window_geometry.height),
        );
        (width.is_finite() && height.is_finite() && width >= 1.0 && height >= 1.0)
            .then_some((width as u32, height as u32))
    }

    /// What the window draws for the open dialog: see
    /// [`Self::window_layer_kept`].
    pub(super) fn window_dialog(&self) -> Option<Element<'_, Message>> {
        let dialog = self.modal_view()?;
        // Without popups, the window draws its dialogs as it always has.
        if !surfaces() {
            return Some(dialog);
        }
        Some(self.window_layer_kept(dialog))
    }

    /// How the window keeps `content`, what the surface over it shows: drawn
    /// while that can't be a surface; while the surface opens, laid out
    /// undrawn and dimmed; and once it is up, laid out undrawn, over
    /// everything beneath, which takes no presses meanwhile.
    fn window_layer_kept<'a>(&'a self, content: Element<'a, Message>) -> Element<'a, Message> {
        use crate::ui_controls::InWindow;
        let shown = self
            .chrome_popup
            .shown
            .as_ref()
            .filter(|shown| shown.shows == Shows::Modal);
        match shown {
            _ if self.chrome_popup.modal_in_window => {
                crate::ui_controls::dialog_in_window(content, InWindow::Shown)
            }
            // The window dims itself until the surface, with its own scrim,
            // is up, so a slow compositor leaves no undimmed wait. Its copy
            // stays, undrawn, while the dialog is open: a key that reaches
            // the window before the surface takes the keyboard over still
            // finds the control focused there. From then on the focus is the
            // surface's alone, or the two copies of a field would take it
            // from each other.
            Some(shown) if shown.focus_moved => {
                crate::ui_controls::dialog_in_window(content, InWindow::HandedOver)
            }
            Some(shown) if shown.opened => {
                crate::ui_controls::dialog_in_window(content, InWindow::Hidden)
            }
            _ => crate::ui_controls::dialog_in_window(content, InWindow::Opening),
        }
    }

    /// Whether what `shows` is open.
    fn shows_open(&self, shows: Shows) -> bool {
        match shows {
            Shows::Popup(popup) => self.chrome_ui.open_popup() == Some(popup),
            Shows::Overlay => self.window_overlay_open(),
            Shows::Modal => self.window_layer_open(),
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
                if !self.shows_open(shows) || self.window_layer_open() {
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
                if shows == Shows::Modal {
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
            Action::SwitcherDrawn => {
                // The surface is asked for as the update ends: see
                // `reconcile_chrome_popup`.
                if self.chrome_popup.switcher_frame == SwitcherFrame::Awaited {
                    self.chrome_popup.switcher_frame = SwitcherFrame::Drawn;
                }
                Task::none()
            }
            Action::ModalFocused(surface, control) => {
                let Some(shown) = self
                    .chrome_popup
                    .shown
                    .as_mut()
                    .filter(|shown| shown.surface == surface && shown.shows == Shows::Modal)
                else {
                    return Task::none();
                };
                shown.focus_moved = true;
                shown.focused.clone_from(&control);
                // Only then does the surface take the window's keys, which
                // until now went to the window's copy and the control
                // focused there.
                let focus = control.map_or_else(Task::none, |control| {
                    iced::widget::operation::focus(control).map(cosmic::Action::App)
                });
                focus.chain(cosmic::iced::runtime::task::effect(
                    cosmic::iced::runtime::Action::PlatformSpecific(
                        platform_specific::Action::Wayland(wayland_platform::Action::Popup(
                            wayland_popup::Action::TakeKeyboard { id: surface },
                        )),
                    ),
                ))
            }
        }
    }

    /// Gives up showing what `shows` as a surface where it belongs, and
    /// takes its surface down. A popup closes, and the keyboard that was in
    /// it goes back to its opener, as Escape sends it. An overlay, which
    /// the reader is typing into, is drawn in the window instead.
    fn give_up_chrome_popup(&mut self, shows: Shows) -> Task<Message> {
        let moved_focus = self
            .chrome_popup
            .shown
            .as_ref()
            .filter(|shown| shown.shows == Shows::Modal && shown.focus_moved)
            .and_then(|shown| shown.focused.clone());
        let destroyed = self.destroy_chrome_popup();
        match shows {
            Shows::Popup(popup) => {
                Task::batch([destroyed, self.close_chrome_popup_to_opener(popup)])
            }
            Shows::Overlay => {
                tracing::debug!("the palette's surface isn't shown; drawing it in the window");
                self.chrome_popup.overlay_in_window = true;
                destroyed.chain(self.refocus_window_overlay())
            }
            // The window's copy, kept in its place, is drawn: until the
            // surface took the focus, it had the focus the dialog opened
            // with; once it had, the copy is built afresh and its control
            // takes the focus back.
            Shows::Modal => {
                tracing::debug!(
                    "the dialog's or switcher's surface isn't shown; drawing it in the window"
                );
                self.chrome_popup.modal_in_window = true;
                let refocus = moved_focus.map_or_else(Task::none, |control| {
                    iced::widget::operation::focus(control).map(cosmic::Action::App)
                });
                // The switcher's copy in the window, built afresh if its
                // surface had opened, is scrolled to the selection again.
                Task::batch([
                    destroyed.chain(refocus),
                    self.restore_workspace_switcher_scroll(),
                ])
            }
        }
    }

    /// Closes chrome popup `popup`, whose surface is gone, and puts the
    /// keyboard that was in it back on its opener; one that opened by
    /// itself had none.
    fn close_chrome_popup_to_opener(&mut self, popup: Popup) -> Task<Message> {
        let opened_itself = self.chrome_ui.popup_opened_itself();
        self.chrome_ui.close();
        if opened_itself {
            return Task::none();
        }
        crate::ui_controls::return_focus(popup.opener()).map(cosmic::Action::App)
    }

    /// Hands the reader's keyboard to popup `popup`'s surface, which opened
    /// by itself without it: the window's keys go to it from now on. One
    /// still opening is asked for afresh, with the keyboard, where it was.
    pub(super) fn adopt_chrome_popup_surface(&mut self, popup: Popup) -> Task<Message> {
        match &self.chrome_popup.shown {
            Some(shown) if shown.shows == Shows::Popup(popup) && shown.opened => {
                cosmic::iced::runtime::task::effect(
                    cosmic::iced::runtime::Action::PlatformSpecific(
                        platform_specific::Action::Wayland(wayland_platform::Action::Popup(
                            wayland_popup::Action::TakeKeyboard { id: shown.surface },
                        )),
                    ),
                )
            }
            Some(shown) if shown.shows == Shows::Popup(popup) => {
                let anchor = shown.anchor;
                let destroyed = self.destroy_chrome_popup();
                destroyed.chain(self.show_chrome_popup(Shows::Popup(popup), anchor))
            }
            _ => Task::none(),
        }
    }

    /// Opens what `shows` as a surface at `anchor`.
    fn show_chrome_popup(&mut self, shows: Shows, anchor: iced::Rectangle) -> Task<Message> {
        let Some(parent) = self.core.main_window_id() else {
            return self.give_up_chrome_popup(shows);
        };
        let ui_scale = self.settings.ui_scale;
        let modal_size = match shows {
            Shows::Modal => match self.modal_size() {
                Some(size) => Some(size),
                None => return self.give_up_chrome_popup(shows),
            },
            _ => None,
        };
        let surface = window::Id::unique();
        self.chrome_popup.shown = Some(Shown {
            shows,
            surface,
            anchor,
            ui_scale,
            opened: false,
            size: modal_size.unwrap_or_default(),
            focus_moved: false,
            focused: None,
            keyboard: None,
            handoff: std::time::Instant::now(),
        });
        // The surface takes the size its content lays out at; it opens at
        // this estimate of it, its width as the content sets it.
        let width = match shows {
            Shows::Popup(Popup::NewTab | Popup::TitleBarOverflow) => {
                design::COMMAND_POPOVER_WIDTH + 2.0 * space::XS
            }
            Shows::Popup(Popup::Notices | Popup::Update) => {
                design::NOTICE_POPOVER_WIDTH + 2.0 * space::XS
            }
            Shows::Popup(Popup::Device) => super::device_ui::POPOVER_WIDTH + 2.0 * space::XS,
            Shows::Popup(Popup::Phone) => {
                super::phone_ui::phone_popover_width() + 2.0 * crate::ui_controls::SCROLLING_FRAME
            }
            Shows::Popup(Popup::Accounts(_)) => {
                super::account_ui::account_popover_width()
                    + 2.0 * crate::ui_controls::SCROLLING_FRAME
            }
            Shows::Overlay => self.window_overlay_width(),
            Shows::Modal => 0.0,
        };
        // One that opened by itself leaves the keys with the reader.
        let takes_keyboard = shows != Shows::Modal && !self.chrome_ui.popup_opened_itself();
        let size = modal_size.unwrap_or((
            (width * ui_scale).ceil() as u32,
            (240.0 * ui_scale).ceil() as u32,
        ));
        let action = cosmic::surface::action::app_popup::<Cagents>(
            // A dialog's surface is as large as the window, which has to stay
            // readable behind the question it asks.
            move |_| cosmic::surface::action::LiveSettings {
                blur: (shows == Shows::Modal).then_some(false),
                ..Default::default()
            },
            move |_| SctkPopupSettings {
                parent,
                id: surface,
                positioner: positioner(shows, anchor, ui_scale, Some(size)),
                parent_size: None,
                grab: false,
                // A dialog's surface takes the window's keys once its
                // focus has moved to it: see `Action::ModalFocused`.
                takes_keyboard,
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
        let content = match shown {
            Some(Shown {
                shows: Shows::Popup(popup),
                ui_scale,
                ..
            }) if popup.scrolls() => crate::ui_controls::scrolling_popover_surface(
                self.chrome_popup_content(*popup),
                self.popup_close(*popup),
                *ui_scale,
            ),
            Some(Shown {
                shows: Shows::Popup(popup),
                ui_scale,
                ..
            }) => crate::ui_controls::popover_surface(
                self.chrome_popup_content(*popup),
                self.popup_close(*popup),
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
            Some(Shown {
                shows: Shows::Modal,
                ..
            }) => crate::interaction::notes_input(
                self.window_layer_view()
                    .unwrap_or_else(|| iced::widget::Space::new().into()),
            ),
            None => iced::widget::Space::new().into(),
        };
        self.carried.watching_places(content)
    }

    /// After an update's `task`, takes the shown surface down once what it
    /// shows has closed, another popup has taken its place, or a dialog has
    /// opened over the window; and once the interface scale has changed
    /// under it, which closes a popup and places an overlay afresh.
    pub(super) fn reconcile_chrome_popup(&mut self, task: Task<Message>) -> Task<Message> {
        // Each opening of the overlay, and each run of dialogs, tries a
        // surface afresh.
        if !self.window_overlay_open() {
            self.chrome_popup.overlay_in_window = false;
            self.chrome_popup.overlay_was_shown = false;
        }
        let modal = self.window_layer_open();
        if !modal {
            self.chrome_popup.modal_in_window = false;
        }
        let shown_modal = self
            .chrome_popup
            .shown
            .as_ref()
            .filter(|shown| shown.shows == Shows::Modal);
        if !self.workspace_switcher_shown() {
            self.chrome_popup.switcher_in_window = false;
            self.chrome_popup.switcher_frame = SwitcherFrame::Unseen;
        }
        // The switcher, opening with no page in view, is drawn in the window
        // for its hold.
        if modal
            && shown_modal.is_none()
            && !self.modal_is_open()
            && self.modal_is_surface()
            && !self.workspace_switcher_takes_surface()
        {
            self.chrome_popup.switcher_in_window = true;
        }
        if modal && self.modal_is_surface() {
            // A dialog takes the place of the popup or overlay open with
            // it, which is placed again once no dialog is open.
            let Some(shown) = shown_modal else {
                // A dialog open with nothing to show would be an invisible
                // surface over the window, taking its presses: it is drawn
                // in the window, which draws nothing for it either.
                if self.window_layer_view().is_none() {
                    tracing::warn!("a dialog is open with nothing to show");
                    return Task::batch([task, self.give_up_chrome_popup(Shows::Modal)]);
                }
                // The switcher's surface waits for the window to draw the
                // switcher, and hide the pages, first; a dialog's doesn't,
                // as the window doesn't draw it meanwhile. A popup open
                // with it goes now, rather than staying over the switcher
                // the window draws.
                if !self.modal_is_open() && self.chrome_popup.switcher_frame != SwitcherFrame::Drawn
                {
                    self.chrome_popup.switcher_frame = SwitcherFrame::Awaited;
                    return Task::batch([task, self.destroy_chrome_popup()]);
                }
                let replaced = self.destroy_chrome_popup();
                let shown = self.show_chrome_popup(Shows::Modal, iced::Rectangle::default());
                return Task::batch([task, replaced.chain(shown)]);
            };
            // It follows the window's size; anchored at the window's corner,
            // it stays over it however the compositor resizes it. A new
            // interface scale leaves that size, in the window's surface
            // pixels, as it was, and lays the dialog out afresh in it.
            let (surface, shown_size) = (shown.surface, shown.size);
            let ui_scale = self.settings.ui_scale;
            if let Some(shown) = self.chrome_popup.shown.as_mut() {
                shown.ui_scale = ui_scale;
            }
            return match self.modal_size() {
                Some(size) if size != shown_size => {
                    if let Some(shown) = self.chrome_popup.shown.as_mut() {
                        shown.size = size;
                    }
                    let resize = wayland_popup::Action::Size {
                        id: surface,
                        width: size.0,
                        height: size.1,
                    };
                    Task::batch([
                        task,
                        cosmic::iced::runtime::task::effect(
                            cosmic::iced::runtime::Action::PlatformSpecific(
                                platform_specific::Action::Wayland(
                                    wayland_platform::Action::Popup(resize),
                                ),
                            ),
                        ),
                    ])
                }
                _ => task,
            };
        }
        let Some(shown) = &self.chrome_popup.shown else {
            return task;
        };
        let shows = shown.shows;
        if !self.shows_open(shows) || modal {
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
                    // Kept above while a dialog is open, and taken down
                    // above once none is.
                    Shows::Modal => Task::none(),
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
                Shows::Popup(popup) => self.close_chrome_popup_to_opener(popup),
                // The reader may be typing into it: it goes on in the window.
                Shows::Overlay | Shows::Modal => {
                    let shows = shown.shows;
                    self.chrome_popup.shown = Some(shown);
                    self.give_up_chrome_popup(shows)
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
            // Whatever has the focus now is in a dialog's copy in the
            // window, the one place it can be: the surface's copy has had
            // none yet. The switcher has no control to focus; its list is
            // scrolled where the window's was.
            Shows::Modal => {
                if let Some(since) = self.chrome_ui.workspace_switcher_shown
                    && !self.modal_is_open()
                {
                    crate::ui_trace::latency_to_next_frame(
                        "workspace switcher surface opened",
                        since,
                    );
                }
                Task::batch([
                    crate::ui_controls::focused_control()
                        .map(move |control| {
                            Message::ChromePopup(Action::ModalFocused(window, control))
                        })
                        .map(cosmic::Action::App),
                    self.restore_workspace_switcher_scroll(),
                ])
            }
        }
    }

    /// The compositor says surface `window` has the keyboard, or lost it.
    /// `Some` with whether it had the keyboard before, when it is the
    /// overlay's surface, which the palette or a rename is drawn in.
    pub(super) fn note_overlay_keyboard(
        &mut self,
        window: window::Id,
        focused: bool,
    ) -> Option<bool> {
        let shown = self
            .chrome_popup
            .shown
            .as_mut()
            .filter(|shown| shown.surface == window && shown.shows == Shows::Overlay)?;
        Some(shown.keyboard.replace(focused) == Some(true))
    }

    /// The window gave up the keyboard: a surface still waiting to be told
    /// it has it may be about to, however long it took to appear.
    pub(super) fn overlay_keyboard_on_its_way(&mut self) {
        if let Some(shown) = self.chrome_popup.shown.as_mut()
            && shown.shows == Shows::Overlay
            && shown.keyboard.is_none()
        {
            shown.handoff = std::time::Instant::now();
        }
    }

    /// Whether the overlay's surface has the keyboard: `Some(None)` while it
    /// has, and `Some` of how much longer it may still be told it has, while
    /// it was asked for a moment ago and has yet to be told either way. The
    /// keyboard on its way to a surface just opened has not been lost; one
    /// that never arrived stayed with the window.
    pub(super) fn overlay_keyboard(&self) -> Option<Option<std::time::Duration>> {
        let shown = self
            .chrome_popup
            .shown
            .as_ref()
            .filter(|shown| shown.shows == Shows::Overlay)?;
        match shown.keyboard {
            Some(true) => Some(None),
            Some(false) => None,
            None => KEYBOARD_HANDOFF
                .checked_sub(shown.handoff.elapsed())
                .filter(|left| !left.is_zero())
                .map(Some),
        }
    }

    /// Whether the open rename's draft is the reader's own rather than the
    /// title it opened with: its surface has opened before, or text was
    /// typed into it before it had.
    pub(super) fn window_overlay_was_shown(&self) -> bool {
        self.chrome_popup.overlay_was_shown
    }

    /// Notes that the rename opens with a draft of the reader's own, which
    /// isn't selected to be typed over.
    pub(super) fn keep_overlay_draft(&mut self) {
        self.chrome_popup.overlay_was_shown = true;
    }

    /// Text typed into the palette's or a rename's field while its surface
    /// is still opening, which nothing in it can take yet: it goes into the
    /// field as it would have. The rename's title, selected to be typed
    /// over, is replaced by the first of it. The Space that pressed the
    /// control which opened it isn't typing, however long it is held. Nor is
    /// text typed at a dialog over them, which hides their surface.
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
            && text.chars().all(|character| !character.is_control())
            && !(text == " " && crate::interaction::space_press_held());
        let opening = self.window_overlay_holds_surface()
            && self
                .chrome_popup
                .shown
                .as_ref()
                .is_none_or(|shown| shown.shows != Shows::Overlay || !shown.opened);
        if !typed || !opening || self.modal_is_open() {
            return None;
        }
        if let Some(task) = self.command_run_type_ahead(text) {
            return Some(task);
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
pub(super) mod tests {
    use super::*;
    use crate::app::palette_ui::{Action as PaletteAction, MessageBox};
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation},
    };

    thread_local! {
        /// Has this thread's tests run as though the window system had
        /// popups.
        pub(super) static SURFACES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Has this thread's tests run as though a browser page were in
        /// view in the window.
        pub(super) static PAGE_IN_VIEW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Surfaces for as long as it lives.
    pub(in crate::app) struct WithSurfaces;

    impl WithSurfaces {
        pub(in crate::app) fn on() -> Self {
            SURFACES.set(true);
            Self
        }

        /// Surfaces, with a browser page in view for them to keep.
        fn over_a_page() -> Self {
            PAGE_IN_VIEW.set(true);
            Self::on()
        }
    }

    impl Drop for WithSurfaces {
        fn drop(&mut self) {
            SURFACES.set(false);
            PAGE_IN_VIEW.set(false);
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

    /// The palette in a surface of its own closes once the application
    /// loses the keyboard, not as the keyboard moves from the window to
    /// its surface, however late the surface is told it has it.
    #[test]
    fn the_palettes_surface_closes_it_only_once_the_keyboard_leaves_the_app() {
        use crate::app::refresh_ui::Action as Refresh;
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        drop(app.update(Message::RefreshUi(Refresh::Focused(main, true))));
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        // The window lets the keyboard go before the surface is told.
        drop(app.update(Message::RefreshUi(Refresh::Focused(main, false))));
        drop(app.update(Message::Palette(PaletteAction::KeyboardLeft)));
        assert!(app.palette.is_open(), "the keyboard is on its way");
        drop(app.update(Message::RefreshUi(Refresh::Focused(surface, true))));
        drop(app.update(Message::Palette(PaletteAction::KeyboardLeft)));
        assert!(app.palette.is_open());
        // Gone to another application, it closes.
        drop(app.update(Message::RefreshUi(Refresh::Focused(surface, false))));
        drop(app.update(Message::Palette(PaletteAction::KeyboardLeft)));
        assert!(!app.palette.is_open());
    }

    /// The palette in a surface the compositor never gives the keyboard,
    /// which stays with the window, closes once the reader leaves the
    /// application: the window losing the keyboard long after the surface
    /// was asked for is not the keyboard moving to it.
    #[test]
    fn the_palettes_surface_never_given_the_keyboard_closes_it_on_leaving() {
        use crate::app::refresh_ui::Action as Refresh;
        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        drop(app.update(Message::RefreshUi(Refresh::Focused(main, true))));
        drop(app.update_palette(PaletteAction::Open));
        show_overlay(&mut app);
        // Just asked for, the surface may yet be told it has the keyboard.
        drop(app.update(Message::RefreshUi(Refresh::Focused(main, false))));
        drop(app.update(Message::Palette(PaletteAction::KeyboardLeft)));
        assert!(app.palette.is_open(), "the keyboard may be on its way");
        drop(app.update(Message::RefreshUi(Refresh::Focused(main, true))));
        // Long since, it never was: the window kept the keyboard, and its
        // losing it again is the reader leaving.
        let shown = app.chrome_popup.shown.as_mut().expect("the overlay");
        shown.handoff -= KEYBOARD_HANDOFF;
        let left = || Message::Palette(PaletteAction::KeyboardLeft);
        drop(app.update(Message::RefreshUi(Refresh::Focused(main, false))));
        drop(app.update(left()));
        assert!(app.palette.is_open(), "the window's loss starts the wait");
        let shown = app.chrome_popup.shown.as_mut().expect("the overlay");
        shown.handoff -= KEYBOARD_HANDOFF;
        drop(app.update(left()));
        assert!(!app.palette.is_open());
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
        app.device_ui.open = true;
        assert!(
            app.window_overlay_type_ahead(&typed("a")).is_none(),
            "text typed at a dialog is the dialog's"
        );
        assert_eq!(app.palette.query(), Some("t"));
    }

    /// Space held on a menu's Rename types nothing over the title while the
    /// rename's surface opens. Once let go, a Space is typed as any letter is.
    #[test]
    fn a_space_held_on_a_menus_rename_keeps_the_title() {
        use crate::app::tests::KeyPress;
        use iced::advanced::{clipboard, mouse, widget::operation::focusable};
        use iced::runtime::{UserInterface, user_interface::Cache};
        use keyboard::key::Named;

        #[derive(Clone, Copy, PartialEq, Eq)]
        struct Rename;
        impl widget::menu::Action for Rename {
            type Message = ();
            fn message(&self) {}
        }

        let _surfaces = WithSurfaces::on();
        let mut app = surface_app();
        let row = widget::Id::new("channel");
        let mut renderer = crate::app::tests::headless_renderer();
        let mut menu = UserInterface::build(
            crate::interaction::window_input(
                crate::interaction::context_menu(
                    widget::button::custom(iced::widget::Space::new().width(100).height(40))
                        .id(row.clone())
                        .on_press(()),
                    widget::menu::items(
                        &HashMap::new(),
                        vec![widget::menu::Item::Button("Rename", None, Rename)],
                    ),
                ),
                true,
            ),
            iced::Size::new(400.0, 400.0),
            Cache::new(),
            &mut renderer,
        );
        menu.operate(&renderer, &mut focusable::focus::<()>(row));
        let mut chosen = Vec::new();
        let mut send = |event| {
            let _ = menu.update(
                &[event],
                mouse::Cursor::Available(iced::Point::new(390.0, 390.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut chosen,
            );
            chosen.len()
        };
        let key = |press: KeyPress| iced::Event::Keyboard(press.event());
        send(key(KeyPress::named(Named::ContextMenu)));
        send(iced::Event::Window(window::Event::RedrawRequested(
            std::time::Instant::now(),
        )));
        send(key(KeyPress::named(Named::ArrowDown)));
        assert_eq!(send(key(KeyPress::character(" "))), 1, "Rename is chosen");

        open_rename(&mut app);
        show_overlay(&mut app);
        let title = app.chrome_ui.rename_draft().map(str::to_owned);
        assert!(title.as_ref().is_some_and(|title| !title.is_empty()));
        assert_eq!(send(key(KeyPress::character(" ").repeat(true))), 1);
        assert!(app.window_overlay_type_ahead(&typed(" ")).is_none());
        assert_eq!(app.chrome_ui.rename_draft(), title.as_deref());

        send(iced::Event::Keyboard(keyboard::Event::KeyReleased {
            key: keyboard::Key::Character(" ".into()),
            modified_key: keyboard::Key::Character(" ".into()),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        }));
        assert!(app.window_overlay_type_ahead(&typed(" ")).is_some());
        assert_eq!(app.chrome_ui.rename_draft(), Some(" "));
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

    /// A window sized as the window system sized it, at 1600x1000.
    fn sized_app() -> Cagents {
        let mut app = surface_app();
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        app
    }

    fn open_dialog(app: &mut Cagents, open: bool) {
        app.settings_ui.reset_confirm = open;
        drop(app.reconcile_chrome_popup(Task::none()));
    }

    /// Whether `task` hands the window's keys to a popup surface.
    fn takes_keyboard(task: Task<Message>) -> bool {
        use cosmic::iced::futures::{StreamExt, executor::block_on};
        use cosmic::iced::runtime::Action as Runtime;
        let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
            return false;
        };
        let mut took = false;
        while let Some(action) = block_on(stream.next()) {
            took |= matches!(
                action,
                Runtime::PlatformSpecific(platform_specific::Action::Wayland(
                    wayland_platform::Action::Popup(wayland_popup::Action::TakeKeyboard { .. }),
                ))
            );
        }
        took
    }

    /// The window draws the held switcher, whose surface is then asked for.
    fn switcher_drawn(app: &mut Cagents) {
        assert!(
            app.chrome_popup.shown.is_none(),
            "the surface waits for the window's frame"
        );
        assert_eq!(app.chrome_popup.switcher_frame, SwitcherFrame::Awaited);
        drop(app.update_chrome_popup(Action::SwitcherDrawn));
        drop(app.reconcile_chrome_popup(Task::none()));
    }

    fn shown_surface(app: &Cagents) -> Option<(Shows, window::Id)> {
        app.chrome_popup
            .shown
            .as_ref()
            .map(|shown| (shown.shows, shown.surface))
    }

    /// A dialog is a surface over the whole window, in its surface pixels,
    /// which leaves the pages under it in view. The window keeps its copy
    /// in place until the surface has opened and taken the focus, follows
    /// the window's size, and takes the surface down once it closes.
    #[test]
    fn a_dialog_is_a_surface_over_the_whole_window() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        app.settings.ui_scale = 1.25;
        let card = app.workspace.focused().unwrap();
        open_dialog(&mut app, true);
        let shown = app
            .chrome_popup
            .shown
            .as_ref()
            .expect("the dialog's surface");
        assert_eq!((shown.shows, shown.size), (Shows::Modal, (2000, 1250)));
        let surface = shown.surface;
        assert!(!app.pane_page_covered(card), "the page stays in view");
        assert!(app.pane_content_inputs_blocked(card), "but takes no input");

        drop(app.chrome_popup_surface_opened(surface));
        assert!(!app.chrome_popup.shown.as_ref().unwrap().focus_moved);
        drop(app.update_chrome_popup(Action::ModalFocused(
            surface,
            Some(widget::Id::new("settings.reset.cancel")),
        )));
        assert!(app.chrome_popup.shown.as_ref().unwrap().focus_moved);

        app.window_geometry.width = 1200.0;
        drop(app.reconcile_chrome_popup(Task::none()));
        let shown = app.chrome_popup.shown.as_ref().unwrap();
        assert_eq!((shown.surface, shown.size), (surface, (1500, 1250)));

        open_dialog(&mut app, false);
        assert!(app.chrome_popup.shown.is_none());
    }

    /// Until the held switcher shows, the window is as it was: no surface,
    /// no frame watched for one, and the page in view and taking input.
    #[test]
    fn an_unshown_switcher_changes_nothing_over_a_page() {
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        let card = app.workspace.focused().expect("a pane");
        app.cycle_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(!app.window_layer_open());
        assert_eq!(app.switcher_in_window(), None);
        assert!(!app.pane_page_covered(card));
        assert!(!app.pane_content_inputs_blocked(card));
        assert_eq!(app.chrome_popup.switcher_frame, SwitcherFrame::Unseen);
        assert!(shown_surface(&app).is_none());

        app.wait_for_switcher();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        assert!(shown_surface(&app).is_some());
    }

    /// Over a page, the workspace switcher is a surface over the window, as
    /// a dialog is, which leaves the pages in view, and goes once the hold
    /// ends. Until that surface is up, the window draws it in full and
    /// hides the pages, which would draw over it.
    #[test]
    fn the_workspace_switcher_is_a_surface_over_the_window() {
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        let card = app.workspace.focused().expect("a pane");
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        let (shows, surface) = shown_surface(&app).expect("the switcher's surface");
        assert_eq!(shows, Shows::Modal);
        assert!(app.window_layer_open() && !app.modal_is_open());
        assert_eq!(
            app.switcher_in_window(),
            Some(SwitcherInWindow::Kept),
            "the window draws it until the surface is up"
        );
        // A hidden page takes no input either.
        assert!(app.pane_page_covered(card), "over the pages, which hide");
        drop(app.chrome_popup_surface_opened(surface));
        assert!(!app.pane_page_covered(card), "the page is back in view");
        drop(app.update_chrome_popup(Action::ModalFocused(surface, None)));
        assert!(app.chrome_popup.shown.as_ref().unwrap().focus_moved);
        assert_eq!(
            app.switcher_in_window(),
            Some(SwitcherInWindow::Covered),
            "then keeps only what takes the keys and presses, laying it out once"
        );
        assert!(app.window_switcher().is_some());
        app.cancel_workspace_preview();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.chrome_popup.shown.is_none());
        assert_eq!(app.switcher_in_window(), None);
    }

    /// Each hold over a page asks for the switcher's surface only once the
    /// window has drawn the switcher, hiding the pages: a frame drawn
    /// before the hold, or during the one before, doesn't count.
    #[test]
    fn each_holds_surface_waits_for_the_window_to_draw_the_switcher() {
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        drop(app.update_chrome_popup(Action::SwitcherDrawn));
        let frames = |app: &Cagents| {
            cosmic::iced::advanced::subscription::into_recipes(app.chrome_popup_subscription())
                .len()
        };
        for _ in 0..2 {
            assert_eq!(frames(&app), 0, "no frames are watched between holds");
            app.show_switcher_right();
            drop(app.reconcile_chrome_popup(Task::none()));
            assert_eq!(app.switcher_in_window(), Some(SwitcherInWindow::Kept));
            assert!(
                app.switcher_awaits_surface(),
                "the window draws it meanwhile"
            );
            assert_eq!(frames(&app), 1, "the window's next frame is watched");
            switcher_drawn(&mut app);
            assert_eq!(frames(&app), 0, "and no more once it is drawn");
            assert_eq!(
                shown_surface(&app).map(|(shows, _)| shows),
                Some(Shows::Modal)
            );
            app.cancel_workspace_preview();
            drop(app.reconcile_chrome_popup(Task::none()));
            assert!(app.chrome_popup.shown.is_none());
            assert_eq!(app.chrome_popup.switcher_frame, SwitcherFrame::Unseen);
        }
    }

    /// A popup shown when the switcher opens goes at once, rather than
    /// staying over the switcher the window draws until its surface comes.
    #[test]
    fn a_popup_goes_while_the_switcher_waits_for_its_frame() {
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        app.settings.show_status_bar = true;
        assert!(app.open_chrome_popup_by_itself(Popup::Phone));
        let opener = shown().anchor;
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::Phone), opener)));
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Popup(Popup::Phone))
        );
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal)
        );
    }

    /// With no browser page in view, the switcher has nothing to keep in
    /// view under it, so the window draws it from the hold's first frame,
    /// as it always did, with no surface to wait for. The next hold over a
    /// page has a surface again.
    #[test]
    fn with_no_page_in_view_the_window_draws_the_switcher_at_once() {
        let _surfaces = WithSurfaces::on();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        assert!(!app.workspace_switcher_takes_surface());
        app.show_switcher_right();
        assert!(app.window_layer_open());
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(shown_surface(&app).is_none(), "no surface");
        assert!(!app.modal_is_surface());
        assert_eq!(app.switcher_in_window(), Some(SwitcherInWindow::Kept));
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(
            shown_surface(&app).is_none(),
            "none for the rest of the hold"
        );

        app.cancel_workspace_preview();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.modal_is_surface());
        PAGE_IN_VIEW.set(true);
        assert!(app.workspace_switcher_takes_surface());
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal)
        );
    }

    /// A dialog opening over a switcher the window draws still gets its
    /// own surface, and outlasting the hold leaves it as it is.
    #[test]
    fn a_dialog_over_a_switcher_in_the_window_is_a_surface() {
        let _surfaces = WithSurfaces::on();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(shown_surface(&app).is_none());
        open_dialog(&mut app, true);
        let (shows, dialog) = shown_surface(&app).expect("the dialog's surface");
        assert_eq!(shows, Shows::Modal);
        assert!(app.modal_is_surface());
        app.cancel_workspace_preview();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert_eq!(shown_surface(&app), Some((Shows::Modal, dialog)));
        assert!(app.modal_is_surface());
    }

    /// A switcher whose surface the compositor closes after it opened is
    /// drawn in the window again for the rest of the hold, over the pages,
    /// which hide.
    #[test]
    fn a_switcher_whose_surface_closes_is_drawn_in_the_window_again() {
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(20);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        let (_, surface) = shown_surface(&app).expect("the switcher's surface");
        drop(app.chrome_popup_surface_opened(surface));
        assert_eq!(app.switcher_in_window(), Some(SwitcherInWindow::Covered));
        drop(app.chrome_popup_surface_closed(surface));
        assert!(shown_surface(&app).is_none());
        assert_eq!(app.switcher_in_window(), Some(SwitcherInWindow::Kept));
        assert!(app.workspace_switcher_held(), "the hold goes on");
        assert!(!app.modal_is_surface());
        assert!(app.pane_page_covered(app.workspace.focused().expect("a pane")));
    }

    /// Letting go of Alt while the switcher's surface is up opens the
    /// selection, and the surface goes with the switcher.
    #[test]
    fn the_switchers_surface_goes_once_a_release_opens_its_choice() {
        let _surfaces = WithSurfaces::over_a_page();
        let (mut app, _) = crate::app::tests::alt_tab_test_app();
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        let destinations = sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state);
        for destination in &destinations {
            drop(app.update(Message::Sidebar(destination.clone())));
        }
        let previous = app.active_workspace_destination();
        app.show_switcher_right();
        let selected = app.workspace_switcher_selection();
        assert_ne!(selected, previous);
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        let (_, surface) = shown_surface(&app).expect("the switcher's surface");
        drop(app.chrome_popup_surface_opened(surface));
        drop(app.update_chrome_popup(Action::ModalFocused(surface, None)));
        let since = app.chrome_ui.workspace_preview_since.unwrap();
        drop(app.update(Message::KeyEvent {
            event: keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty()),
            captured: false,
        }));
        drop(app.update(Message::WorkspaceSwitcherReleased(since)));
        assert_eq!(app.active_workspace_destination(), selected);
        assert!(!app.workspace_switcher_held());
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(
            app.chrome_popup.shown.is_none(),
            "the surface is taken down"
        );
    }

    /// A switcher whose surface doesn't open in time is drawn in the
    /// window, over the pages, for the rest of the hold; the next hold
    /// tries a surface again.
    #[test]
    fn a_switcher_slow_to_open_is_drawn_in_the_window_for_the_hold() {
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.window_geometry.width = 1600.0;
        app.window_geometry.height = 1000.0;
        let card = app.workspace.focused().expect("a pane");
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        let (_, surface) = shown_surface(&app).expect("the switcher's surface");
        drop(app.update_chrome_popup(Action::Due(surface)));
        assert!(app.chrome_popup.shown.is_none());
        assert!(!app.modal_is_surface());
        assert!(app.window_switcher().is_some(), "the window draws it");
        assert!(app.pane_page_covered(card), "over the pages, which hide");
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(
            app.chrome_popup.shown.is_none(),
            "not tried again during the hold"
        );
        app.cancel_workspace_preview();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.modal_is_surface());
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal)
        );
    }

    /// Without popups, the window draws the switcher, and pages hide while
    /// it is held, as they do for a dialog drawn in the window.
    #[test]
    fn without_popups_pages_hide_while_the_switcher_is_held() {
        let mut app = crate::app::tests::workspace_switcher_test_app_with_pane(3);
        app.core.set_main_window_id(Some(window::Id::unique()));
        let card = app.workspace.focused().expect("a pane");
        assert!(!app.pane_page_covered(card));
        app.show_switcher_right();
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.chrome_popup.shown.is_none(), "no surface");
        assert!(app.window_switcher().is_some());
        assert!(app.pane_page_covered(card));
        app.cancel_workspace_preview();
        assert!(!app.pane_page_covered(card));
    }

    /// A pointer resting where the switcher's surface comes up chooses nothing, even when
    /// it is reported there more than once, as a surface opening under it is;
    /// once it moves, the row it is in is chosen, and each row it enters after.
    #[test]
    fn a_resting_pointer_leaves_the_switchers_selection_to_the_keys() {
        use crate::app::workspace_switcher::Pointer;
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app(5);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.show_switcher_right();
        let since = app.chrome_ui.workspace_preview_since.unwrap();
        let selected = app.workspace_history.cycle_index();
        let pointed = |x| Message::WorkspaceSwitcherPointed {
            since,
            at: iced::Point::new(x, 12.0),
        };
        let entered = |index| Message::WorkspaceSwitcherSelected { since, index };

        // The switcher comes up under the pointer, in row 3.
        drop(app.update(entered(3)));
        drop(app.update(pointed(40.0)));
        drop(app.update(pointed(40.0)));
        assert_eq!(app.workspace_history.cycle_index(), selected);
        assert_eq!(
            app.chrome_ui.workspace_switcher_pointer,
            Pointer::Rests(iced::Point::new(40.0, 12.0))
        );

        // It moves within that row.
        drop(app.update(pointed(44.0)));
        assert_eq!(app.workspace_history.cycle_index(), Some(3));
        assert_eq!(app.chrome_ui.workspace_switcher_pointer, Pointer::Moved);
        drop(app.update(entered(4)));
        assert_eq!(app.workspace_history.cycle_index(), Some(4));

        // The next hold starts again from a pointer at rest, which a first step
        // into another row moves.
        app.cancel_workspace_preview();
        assert_eq!(app.chrome_ui.workspace_switcher_pointer, Pointer::Unseen);
        app.show_switcher_right();
        let since = app.chrome_ui.workspace_preview_since.unwrap();
        let selected = app.workspace_history.cycle_index();
        let at = |x| Message::WorkspaceSwitcherPointed {
            since,
            at: iced::Point::new(x, 12.0),
        };
        drop(app.update(Message::WorkspaceSwitcherSelected { since, index: 1 }));
        drop(app.update(at(40.0)));
        assert_eq!(app.workspace_history.cycle_index(), selected);
        drop(app.update(Message::WorkspaceSwitcherLeft { since, index: 1 }));
        drop(app.update(Message::WorkspaceSwitcherSelected { since, index: 2 }));
        assert_eq!(app.workspace_history.cycle_index(), selected);
        drop(app.update(at(41.0)));
        assert_eq!(app.workspace_history.cycle_index(), Some(2));
    }

    /// The switcher's surface opens on its selection, even when the list's
    /// first frame there drew its top, and said so, before the opening was
    /// handled.
    #[test]
    fn the_workspace_switchers_surface_opens_on_its_selection() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, mouse};
        let _surfaces = WithSurfaces::over_a_page();
        let mut app = crate::app::tests::workspace_switcher_test_app(20);
        app.core.set_main_window_id(Some(window::Id::unique()));
        app.show_switcher_right();
        drop(app.select_workspace_preview(19));
        assert!(app.chrome_ui.workspace_switcher_scroll.current() > 0.0);
        drop(app.reconcile_chrome_popup(Task::none()));
        switcher_drawn(&mut app);
        let (_, surface) = shown_surface(&app).expect("the switcher's surface");
        let mut renderer = crate::app::tests::headless_renderer();
        let mut published = Vec::new();
        UserInterface::build(
            app.chrome_popup_view(surface),
            iced::Size::new(app.window_geometry.width, app.window_geometry.height),
            Cache::new(),
            &mut renderer,
        )
        .update(
            &[Event::Window(window::Event::RedrawRequested(
                iced::time::Instant::now(),
            ))],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut published,
        );
        for message in published {
            drop(app.update(message));
        }
        assert_eq!(
            app.chrome_ui.workspace_switcher_scroll.current(),
            0.0,
            "the surface's list is mounted at its top"
        );
        drop(app.chrome_popup_surface_opened(surface));
        assert!(app.workspace_switcher_row_clear_of_fades(19));
    }

    /// A dialog whose surface hasn't opened within the deadline is drawn in
    /// the window, hiding the pages as it did, until no dialog is open; the
    /// next tries a surface again.
    #[test]
    fn a_dialog_slow_to_open_is_drawn_in_the_window_until_it_closes() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        let card = app.workspace.focused().unwrap();
        open_dialog(&mut app, true);
        let (_, surface) = shown_surface(&app).unwrap();
        drop(app.update_chrome_popup(Action::Due(surface)));
        assert!(app.chrome_popup.shown.is_none());
        assert!(!app.modal_is_surface());
        assert!(app.pane_page_covered(card));
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(
            app.chrome_popup.shown.is_none(),
            "not tried again while open"
        );

        open_dialog(&mut app, false);
        assert!(app.modal_is_surface());
        open_dialog(&mut app, true);
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal)
        );
    }

    /// A dialog the compositor closes goes on in the window.
    #[test]
    fn a_dialog_whose_surface_closes_goes_on_in_the_window() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        open_dialog(&mut app, true);
        let (_, surface) = shown_surface(&app).unwrap();
        drop(app.chrome_popup_surface_opened(surface));
        drop(app.chrome_popup_surface_closed(surface));
        assert!(app.chrome_popup.shown.is_none());
        assert!(app.settings_ui.reset_confirm, "the dialog stays open");
        assert!(!app.modal_is_surface());
    }

    /// The compositor closing a dialog's surface after the focus moved to
    /// it gives the focus back to that control in the window's copy, which
    /// is built afresh.
    #[test]
    fn a_dialog_whose_surface_closes_gives_the_window_its_focus() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        open_dialog(&mut app, true);
        let (_, surface) = shown_surface(&app).unwrap();
        drop(app.chrome_popup_surface_opened(surface));
        let confirm = widget::Id::new("dialog.reset-settings.confirm");
        drop(app.update_chrome_popup(Action::ModalFocused(surface, Some(confirm.clone()))));
        let closed = app.chrome_popup_surface_closed(surface);
        let dialog = app.window_dialog().expect("the dialog, in the window");
        assert_eq!(
            crate::app::tests::focused_element(dialog, closed),
            Some(confirm)
        );
    }

    /// A dialog's surface takes the window's keys only once the focus has
    /// moved to it: until then they reach the window's copy, where the
    /// dialog's opening put the focus.
    #[test]
    fn a_dialog_takes_the_windows_keys_once_its_focus_has_moved() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        open_dialog(&mut app, true);
        let (_, surface) = shown_surface(&app).unwrap();
        assert!(!takes_keyboard(app.chrome_popup_surface_opened(surface)));
        let focused = app.update_chrome_popup(Action::ModalFocused(
            surface,
            Some(widget::Id::new("dialog.reset-settings.cancel")),
        ));
        assert!(takes_keyboard(focused));
    }

    /// What one of the application's surfaces keeps between the views it is
    /// given.
    struct Kept {
        tree: Tree,
        node: layout::Node,
        renderer: cosmic::Renderer,
    }

    impl Kept {
        fn new() -> Self {
            Self {
                tree: Tree::empty(),
                node: layout::Node::default(),
                renderer: crate::app::tests::headless_renderer(),
            }
        }

        /// Runs `walk` over `view`, built afresh as after an update.
        fn operate(&mut self, mut view: Element<'_, Message>, walk: &mut dyn Operation) {
            self.tree.diff(view.as_widget_mut());
            self.node = view.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1600.0, 1000.0)),
            );
            view.as_widget_mut().operate(
                &mut self.tree,
                Layout::new(&self.node),
                &self.renderer,
                walk,
            );
        }

        fn focused(&mut self, view: Element<'_, Message>) -> Vec<widget::Id> {
            struct Focused(Vec<widget::Id>);
            impl Operation for Focused {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn focusable(
                    &mut self,
                    id: Option<&widget::Id>,
                    _bounds: iced::Rectangle,
                    state: &mut dyn operation::Focusable,
                ) {
                    if state.is_focused() {
                        self.0.extend(id.cloned());
                    }
                }
            }
            let mut focused = Focused(Vec::new());
            self.operate(view, &mut focused);
            focused.0
        }
    }

    /// Runs what `task` asks of the widgets over the window's copy of the
    /// open dialog and over `surface`'s, in either order, as the runtime does.
    fn run_over_both(
        app: &Cagents,
        window: &mut Kept,
        (id, surface): (window::Id, &mut Kept),
        surface_first: bool,
        task: Task<Message>,
    ) {
        use cosmic::iced::futures::{StreamExt, executor::block_on};
        let Some(mut actions) = cosmic::iced::runtime::task::into_stream(task) else {
            return;
        };
        while let Some(action) = block_on(actions.next()) {
            let cosmic::iced::runtime::Action::Widget(mut walk) = action else {
                continue;
            };
            loop {
                for surfaces_turn in [surface_first, !surface_first] {
                    if surfaces_turn {
                        surface.operate(app.chrome_popup_view(id), walk.as_mut());
                    } else {
                        window.operate(app.window_dialog().expect("a dialog"), walk.as_mut());
                    }
                }
                match walk.finish() {
                    operation::Outcome::Chain(next) => walk = next,
                    _ => break,
                }
            }
        }
    }

    /// Resume conversation opens with the keyboard in its search field, in
    /// the surface that shows it, whichever of the window's copy and the
    /// surface's is asked first; and so it is after the field is focused
    /// again, as choosing where to look does.
    #[test]
    fn a_dialogs_field_has_the_keyboard_in_its_surface() {
        let _surfaces = WithSurfaces::on();
        for surface_first in [false, true] {
            let mut app = sized_app();
            app.resume_ui.open = true;
            drop(app.reconcile_chrome_popup(Task::none()));
            let field = crate::app::resume_ui::focus_id();
            let focus = || iced::widget::operation::focus::<cosmic::Action<Message>>(field.clone());
            let (_, surface) = shown_surface(&app).expect("the picker's surface");
            let (mut window, mut popup) = (Kept::new(), Kept::new());

            // The window's copy has it while the surface opens.
            window.operate(
                app.window_dialog().expect("a dialog"),
                &mut operation::focusable::focus::<()>(field.clone()),
            );
            drop(app.chrome_popup_surface_opened(surface));
            let moved = app.update_chrome_popup(Action::ModalFocused(surface, Some(field.clone())));
            for (when, task) in [("opened", moved), ("focused again", focus())] {
                run_over_both(
                    &app,
                    &mut window,
                    (surface, &mut popup),
                    surface_first,
                    task,
                );
                assert_eq!(
                    popup.focused(app.chrome_popup_view(surface)),
                    [field.clone()],
                    "{when}, the surface first: {surface_first}"
                );
            }
        }
    }

    /// Every open dialog has something to show, so its surface is never an
    /// invisible one over the window, taking its presses. A screen reader is
    /// told it is a dialog, which gives its surface the reader's focus from
    /// its first frame, before the keyboard moves into it.
    #[test]
    fn an_open_dialog_has_a_view() {
        let opens: [(&str, fn(&mut Cagents)); 4] = [
            ("settings reset", |app| app.settings_ui.reset_confirm = true),
            ("device", |app| app.device_ui.open = true),
            ("daemon health", |app| {
                app.daemon_health_ui.confirmation = true
            }),
            ("transient work close", |app| {
                app.dialogs.transient_work_close = Some(window::Id::unique());
            }),
        ];
        let app = sized_app();
        assert!(!app.modal_is_open() && app.modal_view().is_none());
        for (name, open) in opens {
            let mut app = sized_app();
            open(&mut app);
            assert!(app.modal_is_open(), "{name} opens a dialog");
            let mut view = app
                .modal_view()
                .unwrap_or_else(|| panic!("the {name} dialog has a view"));
            let modals = crate::app::tests::accessible_nodes(
                &mut view,
                &crate::app::tests::headless_renderer(),
                iced::Size::new(1600.0, 1000.0),
            )
            .iter()
            .filter(|node| node.node().is_modal())
            .count();
            assert_eq!(modals, 1, "the {name} dialog says it is one");
        }
    }

    /// A new interface scale keeps a dialog's surface, whose size in the
    /// window's surface pixels it leaves as it was.
    #[test]
    fn a_dialog_keeps_its_surface_at_a_new_interface_scale() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        open_dialog(&mut app, true);
        let (_, surface) = shown_surface(&app).unwrap();
        // As `synchronize_appearance` adjusts it, in the window's own
        // coordinates.
        app.settings.ui_scale = 1.25;
        app.window_geometry.width /= 1.25;
        app.window_geometry.height /= 1.25;
        drop(app.reconcile_chrome_popup(Task::none()));
        let shown = app.chrome_popup.shown.as_ref().unwrap();
        assert_eq!(
            (shown.surface, shown.size, shown.ui_scale),
            (surface, (1600, 1000), 1.25)
        );
    }

    /// A title-bar popup slow to open closes rather than wait.
    #[test]
    fn a_popup_slow_to_open_closes() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        drop(app.update_chrome(chrome_ui::Action::ToggleNewTab));
        assert_eq!(app.chrome_ui.open_popup(), Some(Popup::NewTab));
        let opener = shown().anchor;
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::NewTab), opener)));
        let (_, surface) = shown_surface(&app).expect("the popup's surface");
        drop(app.update_chrome_popup(Action::Due(surface)));
        assert_eq!(app.chrome_ui.open_popup(), None);
        assert!(app.chrome_popup.shown.is_none());
    }

    /// A dialog opening over the palette takes its surface; once it closes,
    /// the palette's place is laid out again and its surface opens there,
    /// with the keyboard back in its field.
    #[test]
    fn the_palette_is_shown_again_after_a_dialog_over_it() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        drop(app.update_palette(PaletteAction::Open));
        let palette = show_overlay(&mut app);
        drop(app.chrome_popup_surface_opened(palette));
        open_dialog(&mut app, true);
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal)
        );
        drop(app.update_chrome_popup(Action::Placed(Shows::Overlay, place())));
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal),
            "the palette isn't placed while the dialog is open"
        );
        assert!(app.palette.is_open());

        open_dialog(&mut app, false);
        assert!(app.chrome_popup.shown.is_none());
        let again = show_overlay(&mut app);
        assert_ne!(again, palette);
        assert!(app.window_overlay_type_ahead(&typed("t")).is_some());
        drop(app.chrome_popup_surface_opened(again));
        assert!(app.chrome_popup.shown.as_ref().unwrap().opened);
    }

    /// A title-bar popup open when a dialog opens is shown again after it.
    #[test]
    fn a_popup_is_shown_again_after_a_dialog_over_it() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        drop(app.update_chrome(chrome_ui::Action::ToggleNewTab));
        let opener = shown().anchor;
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::NewTab), opener)));
        open_dialog(&mut app, true);
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Modal)
        );
        open_dialog(&mut app, false);
        assert_eq!(app.chrome_ui.open_popup(), Some(Popup::NewTab));
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::NewTab), opener)));
        assert_eq!(
            shown_surface(&app).map(|(shows, _)| shows),
            Some(Shows::Popup(Popup::NewTab))
        );
    }

    /// The palette's key filter, its shortcut recorder, keeps the surface.
    #[test]
    fn the_shortcut_recorder_keeps_the_palettes_surface() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        drop(app.chrome_popup_surface_opened(surface));
        drop(app.update_palette(PaletteAction::FilterKey));
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.palette_records_keys());
        assert_eq!(shown_surface(&app), Some((Shows::Overlay, surface)));
        assert!(
            app.window_overlay_type_ahead(&typed("k")).is_none(),
            "the recorder reads its keys itself"
        );
    }

    /// A new interface scale takes the overlay's surface down, and it opens
    /// again at its place laid out at that scale.
    #[test]
    fn the_overlay_opens_again_at_a_new_interface_scale() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        drop(app.update_palette(PaletteAction::Open));
        let surface = show_overlay(&mut app);
        drop(app.chrome_popup_surface_opened(surface));
        app.settings.ui_scale = 1.25;
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(app.chrome_popup.shown.is_none());
        assert!(app.window_overlay_is_surface(), "still a surface");
        let again = show_overlay(&mut app);
        assert_ne!(again, surface);
        assert_eq!(app.chrome_popup.shown.as_ref().unwrap().ui_scale, 1.25);
    }

    fn shown() -> Shown {
        Shown {
            shows: Shows::Popup(Popup::NewTab),
            surface: window::Id::unique(),
            anchor: iced::Rectangle::new(iced::Point::new(10.0, 4.0), iced::Size::new(32.0, 32.0)),
            ui_scale: 1.0,
            opened: true,
            size: (0, 0),
            focus_moved: false,
            focused: None,
            keyboard: None,
            handoff: std::time::Instant::now(),
        }
    }

    /// The status bar's popovers open above their controls, flipping below
    /// only where there is no room.
    #[test]
    fn a_status_bar_popover_opens_above_its_control() {
        let control =
            iced::Rectangle::new(iced::Point::new(1500.0, 978.0), iced::Size::new(60.0, 20.0));
        for popup in [
            Popup::Device,
            Popup::Phone,
            Popup::Accounts(crate::app::account_ui::PopupScope::All),
            Popup::Accounts(crate::app::account_ui::PopupScope::Provider(
                crate::agent::Provider::Codex,
            )),
        ] {
            let positioner = positioner(Shows::Popup(popup), control, 1.0, Some((320, 240)));
            assert_eq!(positioner.anchor, Anchor::Top, "{popup:?}");
            assert_eq!(positioner.gravity, Gravity::Top, "{popup:?}");
            assert_eq!(
                positioner.constraint_adjustment,
                SLIDE_X | SLIDE_Y | FLIP_Y,
                "{popup:?}"
            );
        }
    }

    /// The device chooser is a chrome popup like the title bar's: it takes
    /// the one popup surface from the one open before it, and once its
    /// surface opens, the keyboard goes to its first control there.
    #[test]
    fn the_device_chooser_takes_the_popup_surface() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        app.settings.show_status_bar = true;
        drop(app.update_chrome(chrome_ui::Action::ToggleNewTab));
        let opener = shown().anchor;
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::NewTab), opener)));
        drop(app.update_device(super::super::device_ui::Action::Menu(true)));
        assert_eq!(app.chrome_ui.open_popup(), Some(Popup::Device));
        drop(app.reconcile_chrome_popup(Task::none()));
        assert!(
            app.chrome_popup.shown.is_none(),
            "the title bar's surface went"
        );
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::Device), opener)));
        let (shows, surface) = shown_surface(&app).expect("the chooser's surface");
        assert_eq!(shows, Shows::Popup(Popup::Device));
        assert!(app.chrome_ui.is_open(), "it holds the keyboard");
        drop(app.chrome_popup_surface_opened(surface));
        assert!(
            app.chrome_popup
                .shown
                .as_ref()
                .is_some_and(|shown| shown.opened)
        );
    }

    /// The phone's popover, opened by itself for a pairing, never had the
    /// keyboard: its surface opening moves no focus, and its surface going
    /// gives none back to its control.
    #[test]
    fn a_popover_that_opened_itself_moves_no_focus() {
        let _surfaces = WithSurfaces::on();
        let mut app = sized_app();
        app.settings.show_status_bar = true;
        assert!(app.open_chrome_popup_by_itself(Popup::Phone));
        let opener = shown().anchor;
        drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::Phone), opener)));
        let (_, surface) = shown_surface(&app).expect("the popover's surface");
        let control = Popup::Phone.opener();
        let task = app.chrome_popup_surface_opened(surface);
        assert_eq!(
            crate::app::tests::task_focuses(task, &control),
            (false, true)
        );
        let task = app.chrome_popup_surface_closed(surface);
        assert_eq!(app.chrome_ui.open_popup(), None);
        assert_eq!(
            crate::app::tests::task_focuses(task, &control),
            (false, true)
        );
    }

    /// Pressing the control of a popover that opened by itself hands its
    /// surface the keyboard; one still opening is asked for again at once,
    /// with the keyboard, rather than left waiting for a placement that
    /// doesn't come while it stays open.
    #[test]
    fn adopting_a_popover_that_opened_itself_gives_its_surface_the_keyboard() {
        let _surfaces = WithSurfaces::on();
        for opened in [true, false] {
            let mut app = sized_app();
            app.settings.show_status_bar = true;
            assert!(app.open_chrome_popup_by_itself(Popup::Phone));
            let opener = shown().anchor;
            drop(app.update_chrome_popup(Action::Placed(Shows::Popup(Popup::Phone), opener)));
            let (_, surface) = shown_surface(&app).expect("the popover's surface");
            if opened {
                drop(app.chrome_popup_surface_opened(surface));
            }
            let task = app.open_chrome_popup(Popup::Phone);
            assert!(app.chrome_ui.is_open(), "opened: {opened}");
            let (shows, now) = shown_surface(&app).expect("a surface stays shown");
            assert_eq!(shows, Shows::Popup(Popup::Phone));
            if opened {
                assert_eq!(now, surface);
                assert!(takes_keyboard(task));
            } else {
                assert_ne!(now, surface, "asked for afresh");
                assert!(app.chrome_popup.shown.as_ref().unwrap().anchor == opener);
            }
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
