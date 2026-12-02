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
//! There is one tip surface at a time, beside the one chrome popup surface
//! ([`super::chrome_popup`]): a tip can show while a popup is open.

use super::*;
use crate::interaction::{SurfaceTip, TipSide};
use cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::{
    Anchor, Gravity,
};
use cosmic::iced::runtime::platform_specific::wayland::popup::{SctkPopupSettings, SctkPositioner};

/// Which chrome a tooltip shown as a surface comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TipSource {
    TitleBar,
    /// Browser pane `0`'s toolbar.
    Toolbar(CardId),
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
}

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
        if !super::chrome_popup::surfaces() || self.chrome_tip.in_window {
            return content;
        }
        crate::interaction::tip_host(content, move |tip| {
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
                match tip {
                    // Another source's tip may have opened since.
                    None if !shown_here => Task::none(),
                    None => self.destroy_chrome_tip(),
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
        if !self.chrome_tip_source_shown(source) {
            return Task::none();
        }
        let Some(parent) = self.core.main_window_id() else {
            return Task::none();
        };
        let ui_scale = self.settings.ui_scale;
        let window_size = iced::Size::new(self.window_width, self.window_height);
        let surface = window::Id::unique();
        let positioner = positioner(&tip, window_size, ui_scale);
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

    /// Whether the chrome `source` names is in the window's view, whose
    /// tips it would tell of: a host the view stops building tells of none.
    fn chrome_tip_source_shown(&self, source: TipSource) -> bool {
        if self.window_layer_open() {
            return false;
        }
        match source {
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

    /// After an update, takes the tip's surface down once its chrome has
    /// left the view, a dialog or the switcher covers the window, or the
    /// interface scale has changed under it.
    pub(super) fn reconcile_chrome_tip(&mut self, task: Task<Message>) -> Task<Message> {
        let Some(shown) = &self.chrome_tip.shown else {
            return task;
        };
        if self.chrome_tip_source_shown(shown.source) && shown.ui_scale == self.settings.ui_scale {
            return task;
        }
        Task::batch([task, self.destroy_chrome_tip()])
    }

    /// Whether `window` is the tip's surface, which has now opened.
    pub(super) fn chrome_tip_surface_opened(&mut self, window: window::Id) -> bool {
        match self.chrome_tip.shown.as_mut() {
            Some(shown) if shown.surface == window => {
                shown.opened = true;
                true
            }
            _ => false,
        }
    }

    /// Whether `window` was the tip's surface, which the compositor has
    /// closed. The tip shows again the next time its control is rested on.
    pub(super) fn chrome_tip_surface_closed(&mut self, window: window::Id) -> bool {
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
}
