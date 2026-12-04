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
            // The row states come from the container the menu is drawn on,
            // as a context menu's do: the primary container's hover was made
            // for a different fill, so it was too strong on a light menu and
            // barely showed on a dark one.
            hovered_background: Background::Color(
                cosmic.background(self.transparent).component.hover.into(),
            ),

            selected_text_color: cosmic.accent_text_color().into(),
            // A step past hover, so the item under the pointer never reads
            // as the chosen one.
            selected_background: Background::Color(
                cosmic.background(self.transparent).component.selected.into(),
            ),

            description_color: cosmic
                .primary(self.transparent)
                .component
                .on_disabled
                .into(),
        }
    }
}
