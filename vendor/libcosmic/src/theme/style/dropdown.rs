// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: MPL-2.0

use crate::Theme;
use crate::widget::dropdown;
use iced::{Background, Color};

impl dropdown::menu::StyleSheet for Theme {
    type Style = ();

    fn appearance(&self, _style: &Self::Style) -> dropdown::menu::Appearance {
        let cosmic = self.cosmic();

        dropdown::menu::Appearance {
            text_color: cosmic.on_bg_color().into(),
            background: Background::Color(
                cosmic.background(self.transparent).component.base.into(),
            ),
            border_width: 0.0,
            border_radius: cosmic.corner_radii.radius_m.into(),
            border_color: Color::TRANSPARENT,

            hovered_text_color: cosmic.on_bg_color().into(),
            // The highlighted row, where a click or Enter lands, is the
            // menu's hover state under the accent, as a menu row the pointer
            // or keyboard is on is (see `menu_row_tint` in `button.rs`), so it
            // differs from a neutral hover elsewhere in hue.
            hovered_background: Background::Color(super::button::menu_row_tint(
                self,
                cosmic.background(self.transparent).component.hover,
            )),

            selected_text_color: cosmic.accent_text_color().into(),
            // The current choice's fill: the single menu paints it only
            // while that row is highlighted, where its check and accent text
            // already mark it, and the multiple-choice menu paints it on
            // every chosen row, so it takes the `selected` state, a step past
            // hover, under the same accent, and a chosen row never reads as
            // the highlighted one.
            selected_background: Background::Color(super::button::menu_row_tint(
                self,
                cosmic.background(self.transparent).component.selected,
            )),

            description_color: cosmic
                .primary(self.transparent)
                .component
                .on_disabled
                .into(),
        }
    }
}
