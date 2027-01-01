//! The chrome's tooltips over browser pages, as surfaces of their own.
//!
//! A tooltip is drawn in the window, and a browser page, a native surface,
//! draws over everything the window draws: a tip opening from the title bar
//! or a browser's toolbar over a page was hidden under it. Where the window
//! system has popups, the tooltips of those two are shown as xdg popups
//! instead, over the window and its pages, through the kit's
//! [`crate::interaction::tip_host`]. The tooltip decides when it opens and
//! goes, as it does in the window; the popup takes neither the keyboard nor
//! the pointer, which stay where they were.
//!
//! The status bar's tooltips open upward, over the panes, so they are shown
//! that way too.
//!
//! There is one tip surface at a time. The window's popup surfaces form one
//! chain, from the window, and a popup asked for from the window closes the
//! others: while any other surface is open, or a chrome popup
//! ([`super::chrome_popup`]) or a page's menu ([`super::browser_menu`]) is
//! asked for, the chrome's tips are withheld, as a desktop's are while a
//! menu is open, and one shown is taken down; drawn in the window, a
//! toolbar's would be hidden under its page. A tip still open once that
//! surface closes is shown then. Other surfaces include libcosmic's own,
//! such as a text field's context menu, which only tell of opening and
//! closing.

use super::*;
use crate::interaction::{SurfaceTip, TipSide};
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

/// Which chrome a tooltip shown as a surface comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TipSource {
    TitleBar,
    /// Browser pane `0`'s toolbar.
    Toolbar(CardId),
    /// The bar along the bottom of the window.
    StatusBar,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// The tooltip open in `0`, if any, is now `1`.
    Shown(TipSource, Option<Box<SurfaceTip>>),
    /// Tip surface `0` should have opened by now.
    Due(window::Id),
}

/// How long a tip's surface may take to open before tips are drawn in the
/// window instead: the shell drops a popup it couldn't create without
/// saying so.
const OPEN_DEADLINE: Duration = Duration::from_secs(2);

/// Constraint adjustments: slide along the output's edge, and flip to the
/// control's other side where there is no room.
const SLIDE_X: u32 = 1;
const SLIDE_Y: u32 = 2;
const FLIP_X: u32 = 4;
const FLIP_Y: u32 = 8;

#[derive(Default)]
pub(super) struct State {
    shown: Option<Shown>,
    /// A tip's surface never opened, so for the rest of the session the
    /// chrome's tips are drawn in the window, as they were.
    in_window: bool,
    /// The surfaces other than tips' that have opened and not closed.
    others: HashSet<window::Id>,
    /// The tips' surfaces asked for last, of which one opening after it was
    /// taken down, as the shell may still create one it had pending, is
    /// taken down again rather than counted as another surface.
    asked: VecDeque<window::Id>,
    /// The tip open while another surface is, which its own would close:
    /// shown once none is, if it is still open.
    withheld: Option<(TipSource, SurfaceTip)>,
}

/// How many of the tips' surfaces asked for are remembered.
const ASKED: usize = 8;

struct Shown {
    source: TipSource,
    tip: SurfaceTip,
    surface: window::Id,
    ui_scale: f32,
    opened: bool,
}

/// Where the popup showing `tip` goes, in a window of logical size `window`
/// that the interface scale `scale` enlarges to its surface pixels.
fn positioner(tip: &SurfaceTip, window: iced::Size, scale: f32) -> SctkPositioner {
    let beside = tip.placed_beside(window);
    let px = |length: f32| (length * scale).round() as i32;
    let (x, y) = (px(beside.x), px(beside.y));
    let (anchor, gravity, constraint_adjustment) = match tip.side {
        TipSide::Below if tip.opens_above(window) => (Anchor::Top, Gravity::Top, SLIDE_X | FLIP_Y),
        TipSide::Below => (Anchor::Bottom, Gravity::Bottom, SLIDE_X | FLIP_Y),
        TipSide::Above => (Anchor::Top, Gravity::Top, SLIDE_X | FLIP_Y),
        TipSide::Leading => (Anchor::Left, Gravity::Left, SLIDE_Y | FLIP_X),
    };
    SctkPositioner {
        size: Some((
            (tip.size.width * scale).ceil().max(1.0) as u32,
            (tip.size.height * scale).ceil().max(1.0) as u32,
        )),
        anchor_rect: iced::Rectangle {
            x,
            y,
            width: (px(beside.x + beside.width) - x).max(1),
            height: (px(beside.y + beside.height) - y).max(1),
        },
        anchor,
        gravity,
        constraint_adjustment,
        offset: (0, 0),
        reactive: true,
        ..Default::default()
    }
}

impl Cagents {
    /// `content`, chrome from `source` that sits over browser pages, with
    /// its tooltips shown as surfaces where the window system has popups.
    pub(super) fn chrome_tips<'a>(
        &'a self,
        source: TipSource,
        content: Element<'a, Message>,
    ) -> Element<'a, Message> {
        // Always a host, so its content's state outlasts it starting and
        // stopping to host.
        crate::interaction::tip_host(content, self.chrome_tip_hosts(source), move |tip| {
            Message::ChromeTip(Action::Shown(source, tip.map(Box::new)))
        })
    }

    pub(super) fn update_chrome_tip(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Shown(source, tip) => {
                let shown_here = self
                    .chrome_tip
                    .shown
                    .as_ref()
                    .is_some_and(|shown| shown.source == source);
                if self.chrome_tip_withheld() {
                    self.chrome_tip.withheld = tip.map(|tip| (source, *tip)).or_else(|| {
                        self.chrome_tip
                            .withheld
                            .take()
                            .filter(|(withheld, _)| *withheld != source)
                    });
                    return self.destroy_chrome_tip();
                }
                if self
                    .chrome_tip
                    .withheld
                    .as_ref()
                    .is_some_and(|(withheld, _)| *withheld == source)
                {
                    self.chrome_tip.withheld = None;
                }
                match tip {
                    // Another source's tip may have opened since.
                    None if !shown_here => Task::none(),
                    None => self.destroy_chrome_tip(),
                    Some(tip) if shown_here => self.move_chrome_tip(*tip),
                    Some(tip) => {
                        let destroyed = self.destroy_chrome_tip();
                        destroyed.chain(self.show_chrome_tip(source, *tip))
                    }
                }
            }
            Action::Due(surface) => match &self.chrome_tip.shown {
                Some(shown) if shown.surface == surface && !shown.opened => {
                    tracing::debug!("a tooltip's surface never opened; drawing tips in the window");
                    self.chrome_tip.in_window = true;
                    self.destroy_chrome_tip()
                }
                _ => Task::none(),
            },
        }
    }

    fn show_chrome_tip(&mut self, source: TipSource, tip: SurfaceTip) -> Task<Message> {
        if !self.chrome_tip_hosts(source) || self.chrome_tip_withheld() {
            return Task::none();
        }
        let Some(parent) = self.core.main_window_id() else {
            return Task::none();
        };
        let ui_scale = self.settings.ui_scale;
        let window_size = self.window_geometry.size();
        let surface = window::Id::unique();
        let positioner = positioner(&tip, window_size, ui_scale);
        if self.chrome_tip.asked.len() == ASKED {
            self.chrome_tip.asked.pop_front();
        }
        self.chrome_tip.asked.push_back(surface);
        self.chrome_tip.shown = Some(Shown {
            source,
            tip,
            surface,
            ui_scale,
            opened: false,
        });
        let action = cosmic::surface::action::app_popup::<Cagents>(
            |_| Default::default(),
            move |_| SctkPopupSettings {
                parent,
                id: surface,
                positioner: positioner.clone(),
                parent_size: None,
                grab: false,
                // The keyboard stays where it is, and the pointer passes
                // through to the window beneath.
                takes_keyboard: false,
                close_with_children: true,
                input_zone: Some(Vec::new()),
            },
            Some(Box::new(move |app: &Cagents| {
                app.chrome_tip_view(surface).map(cosmic::Action::App)
            })),
        );
        Task::batch([
            cosmic::surface::surface_task(action),
            cosmic::task::future(async move {
                tokio::time::sleep(OPEN_DEADLINE).await;
                Message::ChromeTip(Action::Due(surface))
            }),
        ])
    }

    /// Shows `tip` in place of the tip its source shows: the same tip only
    /// moved, as its chrome slides with the camera, moves where it is,
    /// without fading in again, where the compositor can move a popup.
    fn move_chrome_tip(&mut self, tip: SurfaceTip) -> Task<Message> {
        let Some(shown) = self.chrome_tip.shown.as_mut() else {
            return Task::none();
        };
        let moved = shown.tip.body == tip.body
            && shown.tip.size == tip.size
            && shown.ui_scale == self.settings.ui_scale;
        if !moved || !shown.opened || !crate::window_system::popups_reposition() {
            let source = shown.source;
            let destroyed = self.destroy_chrome_tip();
            return destroyed.chain(self.show_chrome_tip(source, tip));
        }
        let window_size = self.window_geometry.size();
        let reposition = wayland_popup::Action::Reposition {
            id: shown.surface,
            positioner: positioner(&tip, window_size, shown.ui_scale),
        };
        shown.tip = tip;
        cosmic::iced::runtime::task::effect(cosmic::iced::runtime::Action::PlatformSpecific(
            platform_specific::Action::Wayland(wayland_platform::Action::Popup(reposition)),
        ))
    }

    fn destroy_chrome_tip(&mut self) -> Task<Message> {
        match self.chrome_tip.shown.take() {
            Some(shown) => {
                cosmic::surface::surface_task(cosmic::surface::action::destroy_popup(shown.surface))
            }
            None => Task::none(),
        }
    }

    fn chrome_tip_view(&self, surface: window::Id) -> Element<'_, Message> {
        match &self.chrome_tip.shown {
            Some(shown) if shown.surface == surface => {
                crate::interaction::tip_surface(&shown.tip, shown.ui_scale)
            }
            _ => iced::widget::Space::new().into(),
        }
    }

    /// Whether the chrome `source` names shows its tips on surfaces: the
    /// view hosts its tips by this, the update shows them by it, and takes
    /// one shown down once it no longer holds.
    ///
    /// A source must be in the window's view, since a host the view stops
    /// building tells of none, and a toolbar's page must be in; and no
    /// dialog or the switcher may be open over the window, which hides the
    /// pages. A hosted tip may still be withheld: see
    /// [`Self::chrome_tip_withheld`].
    fn chrome_tip_hosts(&self, source: TipSource) -> bool {
        if !super::chrome_popup::surfaces() || self.chrome_tip.in_window || self.window_layer_open()
        {
            return false;
        }
        match source {
            TipSource::StatusBar => self.settings.show_status_bar,
            TipSource::TitleBar => true,
            TipSource::Toolbar(card) => {
                matches!(self.cards.get(&card), Some(CardRuntime::Browser(_)))
                    && self
                        .workspace
                        .visibility(card)
                        .is_some_and(VisibilityClass::is_mounted)
            }
        }
    }

    /// Whether another surface is open, or asked for, that a tip's would
    /// close, so the chrome's tips aren't shown.
    fn chrome_tip_withheld(&self) -> bool {
        !self.chrome_tip.others.is_empty()
            || self.chrome_popup_surface_shown()
            || self.browser_menu_open()
    }

    /// After an update, takes the tip's surface down once its chrome no
    /// longer hosts its tips, or the interface scale has changed under it,
    /// keeping it to show again while another surface withholds it; and
    /// shows a withheld tip once nothing does.
    pub(super) fn reconcile_chrome_tip(&mut self, task: Task<Message>) -> Task<Message> {
        if let Some(shown) = &self.chrome_tip.shown {
            if !self.chrome_tip_hosts(shown.source) || shown.ui_scale != self.settings.ui_scale {
                return Task::batch([task, self.destroy_chrome_tip()]);
            }
            if self.chrome_tip_withheld() {
                let withheld = (shown.source, shown.tip.clone());
                let destroyed = self.destroy_chrome_tip();
                self.chrome_tip.withheld = Some(withheld);
                return Task::batch([task, destroyed]);
            }
            return task;
        }
        let Some((source, _)) = &self.chrome_tip.withheld else {
            return task;
        };
        // A host that stops hosting tells afresh when it starts again.
        if !self.chrome_tip_hosts(*source) {
            self.chrome_tip.withheld = None;
            return task;
        }
        if self.chrome_tip_withheld() {
            return task;
        }
        let Some((source, tip)) = self.chrome_tip.withheld.take() else {
            return task;
        };
        Task::batch([task, self.show_chrome_tip(source, tip)])
    }

    /// Notes that surface `window`, other than the window, has opened or
    /// resized: if it is a tip's, what becomes of it, and otherwise `None`.
    pub(super) fn chrome_tip_surface_opened(
        &mut self,
        window: window::Id,
    ) -> Option<Task<Message>> {
        match self.chrome_tip.shown.as_mut() {
            Some(shown) if shown.surface == window => {
                shown.opened = true;
                Some(Task::none())
            }
            _ if self.chrome_tip.asked.contains(&window) => Some(cosmic::surface::surface_task(
                cosmic::surface::action::destroy_popup(window),
            )),
            _ => {
                self.chrome_tip.others.insert(window);
                None
            }
        }
    }

    /// Notes that surface `window`, other than the window, has closed:
    /// whether it was the tip's, which the compositor has closed. The tip
    /// shows again the next time its control is rested on.
    pub(super) fn chrome_tip_surface_closed(&mut self, window: window::Id) -> bool {
        self.chrome_tip.others.remove(&window);
        let closed = self
            .chrome_tip
            .shown
            .as_ref()
            .is_some_and(|shown| shown.surface == window);
        if closed {
            self.chrome_tip.shown = None;
        }
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::TipBody;

    fn tip(side: TipSide, anchor: iced::Rectangle) -> SurfaceTip {
        SurfaceTip {
            anchor,
            side,
            body: TipBody::from("Back".to_string()),
            size: iced::Size::new(48.0, 28.0),
        }
    }

    /// A tip opens below its control, its gap kept by the rectangle it is
    /// placed beside, which stays within the window; at a larger interface
    /// scale, in the window's surface pixels.
    #[test]
    fn a_tip_is_placed_below_its_control_within_the_window() {
        let control =
            iced::Rectangle::new(iced::Point::new(10.0, 2.0), iced::Size::new(32.0, 32.0));
        let window = iced::Size::new(800.0, 600.0);
        let placed = positioner(&tip(TipSide::Below, control), window, 1.25);
        assert_eq!(placed.anchor, Anchor::Bottom);
        assert_eq!(placed.gravity, Gravity::Bottom);
        assert_eq!(placed.constraint_adjustment, SLIDE_X | FLIP_Y);
        // From the window's top, as there is no room above for the gap.
        let gap = crate::design::space::XS;
        assert_eq!(
            placed.anchor_rect,
            iced::Rectangle {
                x: 13,
                y: 0,
                width: 40,
                height: ((34.0 + gap) * 1.25_f32).round() as i32,
            }
        );
        assert_eq!(placed.size, Some((60, 35)));
    }

    /// The status bar is at the window's bottom edge, which a popup doesn't
    /// mind: its tips are placed above it, as they are in the window.
    #[test]
    fn a_status_bar_tip_is_placed_above_its_control() {
        let window = iced::Size::new(800.0, 600.0);
        let control =
            iced::Rectangle::new(iced::Point::new(10.0, 574.0), iced::Size::new(80.0, 24.0));
        let placed = positioner(&tip(TipSide::Below, control), window, 1.0);
        assert_eq!(placed.anchor, Anchor::Top);
        assert_eq!(placed.gravity, Gravity::Top);
        assert_eq!(placed.constraint_adjustment, SLIDE_X | FLIP_Y);
        let gap = crate::design::space::XS as i32;
        assert_eq!(placed.anchor_rect.y, 574 - gap);
    }

    /// A tip beside a tall control opens at its leading side, level with
    /// where the pointer rested, flipping to the trailing one.
    #[test]
    fn a_leading_tip_is_placed_at_the_pointers_level() {
        let line = iced::Rectangle::new(iced::Point::new(700.0, 300.0), iced::Size::new(12.0, 0.0));
        let window = iced::Size::new(800.0, 600.0);
        let placed = positioner(&tip(TipSide::Leading, line), window, 1.0);
        assert_eq!(placed.anchor, Anchor::Left);
        assert_eq!(placed.gravity, Gravity::Left);
        assert_eq!(placed.constraint_adjustment, SLIDE_Y | FLIP_X);
        let gap = crate::design::space::XS as i32;
        assert_eq!(placed.anchor_rect.x, 700 - gap);
        assert_eq!(placed.anchor_rect.width, 12 + 2 * gap);
        assert_eq!((placed.anchor_rect.y, placed.anchor_rect.height), (300, 1));
    }

    fn a_tip() -> SurfaceTip {
        tip(
            TipSide::Below,
            iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(32.0, 32.0)),
        )
    }

    /// The view hosts a source's tips by what the update shows them by: a
    /// page's toolbar only once its page is in. While a page's menu is open,
    /// a tip shown is taken down and kept, and shown again once it closes.
    #[test]
    fn a_tip_is_withheld_while_a_pages_menu_is_open_and_a_toolbar_hosts_once_its_page_is_in() {
        let _surfaces = super::super::chrome_popup::tests::WithSurfaces::on();
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        let toolbar = TipSource::Toolbar(card);
        assert!(app.chrome_tip_hosts(TipSource::TitleBar));
        assert!(app.chrome_tip_hosts(toolbar));

        let page = app.cards.insert(card, CardRuntime::Loading);
        assert!(
            !app.chrome_tip_hosts(toolbar),
            "hosted before its page is in"
        );
        assert!(app.chrome_tip_hosts(TipSource::TitleBar));
        app.cards.insert(card, page.unwrap());

        drop(app.update_chrome_tip(Action::Shown(toolbar, Some(Box::new(a_tip())))));
        assert!(app.chrome_tip.shown.is_some());
        drop(app.open_browser_menu(card, super::super::browser_menu::tests::menu()));
        // Still hosted, so not drawn in the window under the page.
        assert!(app.chrome_tip_hosts(toolbar));
        drop(app.reconcile_chrome_tip(Task::none()));
        assert!(app.chrome_tip.shown.is_none());
        assert!(app.chrome_tip.withheld.is_some());

        // The menu's surface opens, then the shell closes it: the close
        // reaches both the menu and the tips.
        let popup = super::super::browser_menu::tests::menu_surface(&app);
        let size = iced::Size::new(120.0, 60.0);
        drop(app.update(Message::WindowResized {
            window: popup,
            size,
        }));
        drop(app.update(Message::WindowCloseRequested(popup)));
        assert!(!app.browser_menu_open());
        assert!(!app.chrome_tip_withheld());
        assert!(
            app.chrome_tip
                .shown
                .as_ref()
                .is_some_and(|shown| shown.source == toolbar)
        );
        assert!(app.chrome_tip.withheld.is_none());
    }

    /// A bar that isn't shown tells of no tip going, so none may be kept.
    #[test]
    fn the_status_bar_hosts_its_tips_only_while_it_shows() {
        let _surfaces = super::super::chrome_popup::tests::WithSurfaces::on();
        let (mut app, _) = super::super::browser_menu::tests::app_with_page();
        app.settings.show_status_bar = true;
        let tip = Some(Box::new(a_tip()));
        drop(app.update_chrome_tip(Action::Shown(TipSource::StatusBar, tip)));
        assert!(app.chrome_tip.shown.is_some());
        app.settings.show_status_bar = false;
        drop(app.reconcile_chrome_tip(Task::none()));
        assert!(app.chrome_tip.shown.is_none());
    }

    /// A withheld tip goes when its own source tells of none, as the
    /// pointer leaves its control, and stays when another source does.
    #[test]
    fn a_withheld_tip_goes_with_its_own_source() {
        let _surfaces = super::super::chrome_popup::tests::WithSurfaces::on();
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        let toolbar = TipSource::Toolbar(card);
        drop(app.open_browser_menu(card, super::super::browser_menu::tests::menu()));
        drop(app.update_chrome_tip(Action::Shown(toolbar, Some(Box::new(a_tip())))));
        drop(app.update_chrome_tip(Action::Shown(TipSource::TitleBar, None)));
        assert!(
            app.chrome_tip
                .withheld
                .as_ref()
                .is_some_and(|(source, _)| *source == toolbar)
        );
        drop(app.update_chrome_tip(Action::Shown(toolbar, None)));
        assert!(app.chrome_tip.withheld.is_none());
        let dismiss = app.browser_menu_close(card).unwrap();
        drop(app.update(dismiss));
        assert!(app.chrome_tip.shown.is_none());
    }

    /// Another surface open, such as a text field's own context menu, told
    /// of only by its opening and closing, withholds tips until it closes,
    /// even while an update is being prepared; a tip's surface opening after
    /// it was taken down is taken down again, and isn't counted as another.
    #[test]
    fn tips_are_withheld_while_another_surface_is_open() {
        let _surfaces = super::super::chrome_popup::tests::WithSurfaces::on();
        let (mut app, _) = super::super::browser_menu::tests::app_with_page();
        let size = iced::Size::new(120.0, 60.0);
        let menu = window::Id::unique();
        drop(app.update(Message::WindowResized { window: menu, size }));
        assert!(app.chrome_tip_withheld());
        let shown =
            app.update_chrome_tip(Action::Shown(TipSource::TitleBar, Some(Box::new(a_tip()))));
        drop(app.reconcile_chrome_tip(shown));
        assert!(app.chrome_tip.shown.is_none());
        assert!(app.chrome_tip.withheld.is_some());

        app.window_exit.update_prepared = true;
        drop(app.update(Message::WindowCloseRequested(menu)));
        app.window_exit.update_prepared = false;
        assert!(!app.chrome_tip_withheld());
        let surface = app
            .chrome_tip
            .shown
            .as_ref()
            .expect("the withheld tip is shown once the menu closes")
            .surface;

        drop(app.update_chrome_tip(Action::Shown(TipSource::TitleBar, None)));
        assert!(app.chrome_tip.shown.is_none());
        drop(app.update(Message::WindowResized {
            window: surface,
            size,
        }));
        assert!(!app.chrome_tip_withheld());
        assert!(app.chrome_tip.withheld.is_none());
    }
}
