//! What a person chose for every window, and widgets are built from.

use cosmic::{font::Font, theme::ThemeType};

/// The text settings, the desktop's theme with its density, its font and its
/// icon theme. A widget reads them as it is built, so what keeps a built one
/// compares this to know when to build it again.
#[derive(Clone, Debug)]
pub struct Look {
    typography: u64,
    font: Font,
    theme: ThemeType,
    icons: String,
}

impl Look {
    /// What a widget built now is built from.
    pub fn current() -> Self {
        Self {
            typography: super::typography_epoch(),
            font: super::interface_font(),
            theme: cosmic::theme::active_type(),
            icons: cosmic::icon_theme::default(),
        }
    }
}

impl PartialEq for Look {
    fn eq(&self, other: &Self) -> bool {
        // Themes by address: each one applied is new, and one is some hundreds
        // of numbers, to be compared in every frame.
        let same_theme = match (&self.theme, &other.theme) {
            (ThemeType::System { theme, .. }, ThemeType::System { theme: other, .. })
            | (ThemeType::Custom(theme), ThemeType::Custom(other)) => {
                std::sync::Arc::ptr_eq(theme, other)
            }
            (theme, other) => std::mem::discriminant(theme) == std::mem::discriminant(other),
        };
        same_theme
            && self.typography == other.typography
            && self.font == other.font
            && self.icons == other.icons
    }
}
