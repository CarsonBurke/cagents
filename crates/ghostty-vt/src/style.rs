//! Cell styles and colors.

use crate::ffi;

/// A cell's colors and text attributes.
#[expect(
    clippy::struct_excessive_bools,
    reason = "SGR attributes are independent switches"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    /// The text color.
    pub fg_color: StyleColor,
    /// The background color.
    pub bg_color: StyleColor,
    /// The underline color.
    pub underline_color: StyleColor,
    /// SGR 1.
    pub bold: bool,
    /// SGR 3.
    pub italic: bool,
    /// SGR 2.
    pub faint: bool,
    /// SGR 5.
    pub blink: bool,
    /// SGR 7: the text and background colors swap.
    pub inverse: bool,
    /// SGR 8.
    pub invisible: bool,
    /// SGR 9.
    pub strikethrough: bool,
    /// SGR 53.
    pub overline: bool,
    /// SGR 4 and its variants.
    pub underline: Underline,
}

/// A style's choice of color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StyleColor {
    /// The terminal's default color for the slot.
    None,
    /// An entry of the terminal's palette.
    Palette(PaletteIndex),
    /// A direct color.
    Rgb(RgbColor),
}

/// A 24-bit color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct RgbColor {
    #[expect(missing_docs, reason = "a color channel")]
    pub r: u8,
    #[expect(missing_docs, reason = "a color channel")]
    pub g: u8,
    #[expect(missing_docs, reason = "a color channel")]
    pub b: u8,
}

/// An index into the 256-color palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaletteIndex(pub u8);

impl PaletteIndex {
    #![expect(missing_docs, reason = "the ANSI color names")]
    pub const BLACK: Self = Self(0);
    pub const RED: Self = Self(1);
    pub const GREEN: Self = Self(2);
    pub const YELLOW: Self = Self(3);
    pub const BLUE: Self = Self(4);
    pub const MAGENTA: Self = Self(5);
    pub const CYAN: Self = Self(6);
    pub const WHITE: Self = Self(7);
    pub const BRIGHT_BLACK: Self = Self(8);
    pub const BRIGHT_RED: Self = Self(9);
    pub const BRIGHT_GREEN: Self = Self(10);
    pub const BRIGHT_YELLOW: Self = Self(11);
    pub const BRIGHT_BLUE: Self = Self(12);
    pub const BRIGHT_MAGENTA: Self = Self(13);
    pub const BRIGHT_CYAN: Self = Self(14);
    pub const BRIGHT_WHITE: Self = Self(15);
}

/// An underline's shape.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[expect(missing_docs, reason = "the SGR 4 variants")]
pub enum Underline {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl Underline {
    fn from_raw(value: u32) -> Self {
        match value {
            ffi::SgrUnderline::SINGLE => Self::Single,
            ffi::SgrUnderline::DOUBLE => Self::Double,
            ffi::SgrUnderline::CURLY => Self::Curly,
            ffi::SgrUnderline::DOTTED => Self::Dotted,
            ffi::SgrUnderline::DASHED => Self::Dashed,
            _ => Self::None,
        }
    }
}

/// The 256-color palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette(pub [RgbColor; 256]);

pub(crate) type RawPalette = [ffi::ColorRgb; 256];

impl Palette {
    /// The color at `index`.
    #[must_use]
    pub fn get(&self, index: PaletteIndex) -> RgbColor {
        self.0[usize::from(index.0)]
    }

    /// Replaces the color at `index`.
    pub fn set(&mut self, index: PaletteIndex, color: RgbColor) {
        self.0[usize::from(index.0)] = color;
    }
}

impl From<RawPalette> for Palette {
    fn from(value: RawPalette) -> Self {
        Self(value.map(RgbColor::from))
    }
}

impl From<Palette> for RawPalette {
    fn from(value: Palette) -> Self {
        value.0.map(ffi::ColorRgb::from)
    }
}

impl From<ffi::Style> for Style {
    fn from(value: ffi::Style) -> Self {
        let flag = |mask: u32| u32::from(value.flags) & mask != 0;
        let underline =
            (u32::from(value.flags) & ffi::STYLE_UNDERLINE_MASK) >> ffi::STYLE_UNDERLINE_SHIFT;
        Self {
            fg_color: value.fg_color.into(),
            bg_color: value.bg_color.into(),
            underline_color: value.underline_color.into(),
            bold: flag(ffi::STYLE_FLAG_BOLD),
            italic: flag(ffi::STYLE_FLAG_ITALIC),
            faint: flag(ffi::STYLE_FLAG_FAINT),
            blink: flag(ffi::STYLE_FLAG_BLINK),
            inverse: flag(ffi::STYLE_FLAG_INVERSE),
            invisible: flag(ffi::STYLE_FLAG_INVISIBLE),
            strikethrough: flag(ffi::STYLE_FLAG_STRIKETHROUGH),
            overline: flag(ffi::STYLE_FLAG_OVERLINE),
            underline: Underline::from_raw(underline),
        }
    }
}

impl From<ffi::StyleColor> for StyleColor {
    fn from(value: ffi::StyleColor) -> Self {
        // SAFETY: the tag names the union's valid field.
        match u32::from(value.tag) {
            ffi::StyleColorTag::PALETTE => {
                Self::Palette(PaletteIndex(unsafe { value.value.palette }))
            }
            ffi::StyleColorTag::RGB => Self::Rgb(unsafe { value.value.rgb }.into()),
            _ => Self::None,
        }
    }
}

impl From<ffi::ColorRgb> for RgbColor {
    fn from(value: ffi::ColorRgb) -> Self {
        let ffi::ColorRgb { r, g, b } = value;
        Self { r, g, b }
    }
}

impl From<RgbColor> for ffi::ColorRgb {
    fn from(value: RgbColor) -> Self {
        let RgbColor { r, g, b } = value;
        Self { r, g, b }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_and_underline_decode() {
        let flags = ffi::STYLE_FLAG_BOLD
            | ffi::STYLE_FLAG_INVERSE
            | (ffi::SgrUnderline::CURLY << ffi::STYLE_UNDERLINE_SHIFT);
        let raw = ffi::Style {
            flags: u16::try_from(flags).unwrap(),
            ..Default::default()
        };
        let style = Style::from(raw);
        assert!(style.bold && style.inverse);
        assert!(!style.italic && !style.overline);
        assert_eq!(style.underline, Underline::Curly);
        assert_eq!(style.fg_color, StyleColor::None);
    }
}
