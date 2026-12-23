//! How wide a pane's inspector is, and what dragging its edge changes.
//!
//! An inspector is beside its pane's work, so it takes a part of the pane,
//! between a narrowest that its rows need and the widest anyone wants one.
//! What the person drags wins over that in panes of about the same width: the
//! width is worked out at a few pane widths, [`KNOTS`], where it is what was
//! last chosen there, and runs evenly between them. A drag sets the ones on
//! either side of its pane and leaves the rest, so one in a narrow split
//! changes no wide pane, and one in a wide pane changes no narrow split.

use super::{PANE_CONTENT_MIN_WIDTH, design};
use crate::{
    layout_metrics,
    settings::{AppSettings, InspectorFit},
};

/// How much of the pane stays uncovered beside an inspector floating over it,
/// to press to put the inspector away.
const FLOATING_CLEARANCE: f32 = 40.0;

/// How much wider than the narrowest pane that docks an inspector a pane
/// becomes before it takes back one it gave up.
const REDOCK_ROOM: f32 = 24.0;

/// The narrowest pane that docks its inspector.
pub(in crate::app) const DOCK_WIDTH: f32 =
    layout_metrics::INSPECTOR_NARROW_WIDTH + PANE_CONTENT_MIN_WIDTH;

/// Whether a pane this wide has no room to dock its inspector. One that
/// already gave its docked inspector up, `held`, takes it back only with some
/// room to spare, so an inspector doesn't come and go as its pane is resized
/// about the limit.
pub(in crate::app) fn too_narrow_to_dock(pane: f32, held: bool) -> bool {
    pane < DOCK_WIDTH + if held { REDOCK_ROOM } else { 0.0 }
}

/// The pane widths an inspector's width is worked out at: up to the first it
/// stays as narrow as there, and from the last as wide. Automatic widths have
/// their corners at three of them, where the pane's part passes the narrowest,
/// the default widest and the widest of all; the others keep drags apart that
/// are far apart.
const KNOTS: [f32; 5] = [800.0, 1000.0, 1267.0, 1600.0, 1900.0];

/// Where an inspector is drawn in its pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Place {
    Docked,
    Floating,
}

/// The widths every inspector in the window is drawn from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::app) struct InspectorWidths {
    /// The widest an inspector gets.
    pub(in crate::app) widest: f32,
    pub(in crate::app) fit: InspectorFit,
}

impl InspectorWidths {
    pub(in crate::app) fn of(settings: &AppSettings) -> Self {
        Self {
            widest: settings.inspector_width,
            fit: settings.inspector_fit,
        }
    }

    pub(in crate::app) fn store(self, settings: &mut AppSettings) {
        settings.inspector_width = self.widest;
        settings.inspector_fit = self.fit;
    }

    /// The width at each of [`KNOTS`]: the one chosen there, or a part of the
    /// pane.
    fn at_knots(self) -> [f32; KNOTS.len()] {
        let part = |pane: f32| {
            (pane * layout_metrics::INSPECTOR_SHARE)
                .max(layout_metrics::INSPECTOR_NARROW_WIDTH)
                .min(self.widest)
        };
        [
            self.fit.narrow_width.unwrap_or_else(|| part(KNOTS[0])),
            self.fit.medium_width.unwrap_or_else(|| part(KNOTS[1])),
            self.fit.wide_width.unwrap_or_else(|| part(KNOTS[2])),
            self.fit.wider_width.unwrap_or_else(|| part(KNOTS[3])),
            self.widest,
        ]
    }

    /// The inspector's width in whole pixels at `place` in a pane `pane` wide.
    pub(in crate::app) fn width(self, pane: f32, place: Place) -> f32 {
        let wanted = match place {
            Place::Docked => {
                let widths = self.at_knots();
                let (below, above) = beside(pane);
                let along = (pane - KNOTS[below]) / (KNOTS[above] - KNOTS[below]).max(1.0);
                widths[below] + (widths[above] - widths[below]) * along.clamp(0.0, 1.0)
            }
            Place::Floating => self
                .fit
                .floating_width
                .unwrap_or(layout_metrics::INSPECTOR_FLOATING_WIDTH.min(self.widest)),
        };
        wanted
            .min(Self::most(pane, place))
            .max(design::INSPECTOR_MIN_WIDTH)
            .min(pane)
            .round()
    }

    /// The widest a drag at `place` makes the inspector of a pane `pane`
    /// wide.
    pub(in crate::app) fn most(pane: f32, place: Place) -> f32 {
        let left = match place {
            Place::Docked => PANE_CONTENT_MIN_WIDTH,
            Place::Floating => FLOATING_CLEARANCE,
        };
        (pane - left).clamp(design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_MAX_WIDTH)
    }

    /// These widths with the ones deciding the inspector at `place` in a pane
    /// `pane` wide set to `width`, or without one to what they are until
    /// someone chooses.
    fn chosen(mut self, pane: f32, place: Place, width: Option<f32>) -> Self {
        let Place::Docked = place else {
            self.fit.floating_width = width;
            return self;
        };
        let (below, above) = beside(pane);
        for knot in [below, above] {
            match knot {
                0 => self.fit.narrow_width = width,
                1 => self.fit.medium_width = width,
                2 => self.fit.wide_width = width,
                3 => self.fit.wider_width = width,
                _ => self.widest = width.unwrap_or(design::INSPECTOR_DEFAULT_WIDTH),
            }
        }
        self
    }

    /// How wide the inspector at `place` in a pane `pane` wide is until
    /// someone drags one there. Dragged to it, the pane is again one nobody
    /// has.
    pub(in crate::app) fn default_width(self, pane: f32, place: Place) -> f32 {
        self.chosen(pane, place, None).width(pane, place)
    }

    /// These widths after dragging the inspector at `place` in a pane `pane`
    /// wide to `width`: the inspector is `width` wide there, and those of
    /// panes far from as wide are as they were.
    pub(in crate::app) fn dragged(self, pane: f32, place: Place, width: f32) -> Self {
        let width = width
            .round()
            .clamp(design::INSPECTOR_MIN_WIDTH, Self::most(pane, place).round());
        if width == self.width(pane, place) {
            self
        } else if width == self.default_width(pane, place) {
            self.chosen(pane, place, None)
        } else {
            self.chosen(pane, place, Some(width))
        }
    }
}

/// The places in [`KNOTS`] either side of a pane `pane` wide, the same one
/// twice for a pane past an end.
fn beside(pane: f32) -> (usize, usize) {
    let above = KNOTS.partition_point(|knot| *knot < pane);
    let last = KNOTS.len() - 1;
    if above > last {
        (last, last)
    } else if above == 0 || KNOTS[above] == pane {
        (above, above)
    } else {
        (above - 1, above)
    }
}

/// A drag of one pane's inspector: every step is worked out from the widths
/// it began with, so passing through a narrow width on the way to another
/// leaves nothing behind, and dragging back restores them all.
#[derive(Debug, Clone, Copy)]
pub(in crate::app) struct WidthDrag {
    pub(in crate::app) card: crate::model::CardId,
    from: InspectorWidths,
    to: InspectorWidths,
}

impl WidthDrag {
    /// The drag of `card`'s inspector to `width`, continuing `drag` while the
    /// widths are still the ones it left.
    pub(in crate::app) fn step(
        drag: Option<Self>,
        card: crate::model::CardId,
        now: InspectorWidths,
        pane: f32,
        place: Place,
        width: f32,
    ) -> (Self, InspectorWidths) {
        let from = drag
            .filter(|drag| drag.card == card && drag.to == now)
            .map_or(now, |drag| drag.from);
        let to = from.dragged(pane, place, width);
        (Self { card, from, to }, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widths(widest: f32) -> InspectorWidths {
        InspectorWidths {
            widest,
            fit: InspectorFit::default(),
        }
    }

    fn docked(widths: InspectorWidths, pane: f32) -> f32 {
        widths.width(pane, Place::Docked)
    }

    /// The panes of a 1280, 1440, 1920 and 2560 pixel window beside the
    /// sidebar, alone and two and three side by side, where one docks.
    #[test]
    fn an_inspector_takes_a_side_of_its_pane() {
        for (pane, expected) in [
            (1020.0, 306.0),
            (1180.0, 354.0),
            (1660.0, 380.0),
            (830.0, 249.0),
            (2300.0, 380.0),
            (1150.0, 345.0),
            (766.0, 240.0),
        ] {
            assert_eq!(docked(widths(380.0), pane), expected, "{pane}");
            assert!(expected / pane < 0.32, "{pane}");
        }
    }

    #[test]
    fn a_saved_width_is_still_what_a_wide_pane_gives_its_inspector() {
        for saved in [320.0, 380.0, 404.0, 480.0] {
            assert_eq!(docked(widths(saved), 1660.0), saved);
        }
    }

    #[test]
    fn resizing_a_pane_changes_the_width_smoothly_and_leaves_the_content_room() {
        for widths in [
            widths(380.0),
            widths(200.0),
            widths(480.0).dragged(700.0, Place::Docked, 300.0),
            widths(380.0).dragged(1020.0, Place::Docked, 200.0),
        ] {
            let mut last = docked(widths, DOCK_WIDTH);
            let mut pane = DOCK_WIDTH;
            while pane < 2600.0 {
                let width = docked(widths, pane);
                assert!((width - last).abs() <= 1.0, "{pane}: {last} {width}");
                assert_eq!(width, width.round());
                assert!(
                    pane - width >= PANE_CONTENT_MIN_WIDTH - 0.5,
                    "{pane}: {width}"
                );
                last = width;
                pane += 0.5;
            }
        }
    }

    const PANES: [f32; 10] = [
        660.0, 766.0, 800.0, 830.0, 1000.0, 1020.0, 1180.0, 1267.0, 1660.0, 2300.0,
    ];

    #[test]
    fn a_drag_in_any_pane_gives_exactly_the_width_it_asks_for() {
        for start in [widths(380.0), widths(200.0), widths(480.0)] {
            for pane in PANES {
                let most = InspectorWidths::most(pane, Place::Docked);
                for width in [200.0, 233.0, 240.0, 300.0, 380.0, 480.0] {
                    let to = start.dragged(pane, Place::Docked, width);
                    assert_eq!(docked(to, pane), width.min(most), "{pane} {width}");
                    assert!(to.fit.is_valid(), "{to:?}");
                }
            }
        }
    }

    /// Whatever was dragged there before, and however often.
    #[test]
    fn a_drag_leaves_panes_far_from_as_wide_alone() {
        for pane in [766.0, 830.0, 1020.0, 1180.0] {
            let mut to = widths(380.0);
            for width in [470.0, 200.0, 306.0, 430.0, 249.0] {
                to = to.dragged(pane, Place::Docked, width);
                assert_eq!(docked(to, 1660.0), 380.0, "{pane} {width}");
                assert_eq!(docked(to, 2300.0), 380.0, "{pane} {width}");
            }
        }
        for pane in [1300.0, 1420.0, 1590.0] {
            let mut to = widths(380.0);
            for width in [470.0, 200.0, 306.0] {
                to = to.dragged(pane, Place::Docked, width);
                assert_eq!(docked(to, 1920.0), 380.0, "{pane} {width}");
                assert_eq!(docked(to, 2300.0), 380.0, "{pane} {width}");
                assert_eq!(docked(to, 1000.0), 300.0, "{pane} {width}");
            }
        }
        for pane in [1020.0, 1180.0, 1660.0, 2300.0] {
            for width in [200.0, 460.0] {
                let to = widths(380.0).dragged(pane, Place::Docked, width);
                assert_eq!(
                    docked(to, 766.0),
                    240.0_f32.min(to.widest),
                    "{pane} {width}"
                );
            }
        }
    }

    /// As a double-click on the edge does.
    #[test]
    fn dragging_back_to_the_default_width_forgets_what_was_chosen() {
        for pane in PANES {
            for width in [200.0, 330.0, 480.0] {
                let to = widths(380.0).dragged(pane, Place::Docked, width);
                let default = to.default_width(pane, Place::Docked);
                assert_eq!(default, docked(widths(380.0), pane), "{pane} {width}");
                assert_eq!(
                    to.dragged(pane, Place::Docked, default),
                    widths(380.0),
                    "{pane} {width}"
                );
            }
        }
        let to = widths(380.0).dragged(553.0, Place::Floating, 240.0);
        let default = to.default_width(553.0, Place::Floating);
        assert_eq!(to.dragged(553.0, Place::Floating, default), widths(380.0));
    }

    #[test]
    fn a_chosen_width_still_leaves_a_much_smaller_pane_its_content() {
        let to = widths(380.0).dragged(830.0, Place::Docked, 420.0);
        assert_eq!(docked(to, 830.0), 420.0);
        assert_eq!(docked(to, 660.0), 260.0);
    }

    #[test]
    fn a_drag_starts_over_from_where_it_began() {
        let card = crate::model::CardId::new();
        let start = widths(400.0);
        let (drag, narrow) = WidthDrag::step(None, card, start, 1660.0, Place::Docked, 200.0);
        assert_ne!(narrow, start);
        let (drag, wide) = WidthDrag::step(Some(drag), card, narrow, 1660.0, Place::Docked, 470.0);
        assert_eq!(docked(wide, 1660.0), 470.0);
        let (_, back) = WidthDrag::step(Some(drag), card, wide, 1660.0, Place::Docked, 400.0);
        assert_eq!(back, start, "dragged back, nothing has changed");
        // Widths changed since, as by Settings, are what the next drag starts
        // from.
        let changed = widths(300.0);
        let (_, to) = WidthDrag::step(Some(drag), card, changed, 2300.0, Place::Docked, 280.0);
        assert_eq!(to.fit, changed.fit);
        assert_eq!(to.widest, 280.0);
    }

    #[test]
    fn a_floating_inspector_leaves_part_of_its_pane_in_view() {
        for (pane, expected) in [
            (590.0, 300.0),
            (340.0, 300.0),
            (300.0, 260.0),
            (180.0, 180.0),
        ] {
            assert_eq!(widths(380.0).width(pane, Place::Floating), expected);
        }
        let to = widths(380.0).dragged(553.0, Place::Floating, 240.0);
        assert_eq!(to.width(553.0, Place::Floating), 240.0);
        assert_eq!(docked(to, 1660.0), 380.0);
        assert_eq!(docked(to, 830.0), 249.0);
    }

    #[test]
    fn a_pane_given_back_its_inspector_has_room_to_spare() {
        assert!(!too_narrow_to_dock(DOCK_WIDTH, false));
        assert!(too_narrow_to_dock(DOCK_WIDTH - 1.0, false));
        assert!(too_narrow_to_dock(DOCK_WIDTH + 1.0, true));
        assert!(!too_narrow_to_dock(DOCK_WIDTH + REDOCK_ROOM, true));
    }
}
