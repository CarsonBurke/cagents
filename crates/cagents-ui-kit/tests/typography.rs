//! The font settings are the process's, so what changes them runs apart from the
//! tests that measure text.

use cagents::settings::AppSettings;
use cagents_ui_kit::design::{self, TypographyConfig};
use cosmic::iced::font::Family;

#[test]
fn the_interface_font_is_the_toolkits_too() {
    let desktop = cosmic::font::default();
    let epoch = design::typography_epoch();

    let chosen = TypographyConfig::from_settings(&AppSettings {
        interface_font_family: "Inter".into(),
        ..AppSettings::default()
    });
    design::set_typography(chosen);
    assert_eq!(cosmic::font::default().family, Family::Name("Inter"));
    assert_eq!(design::heading_font().family, Family::Name("Inter"));
    assert_eq!(design::chat_font().family, Family::Name("Inter"));
    assert_eq!(design::typography_epoch(), epoch + 1);

    // The desktop's settings changing leaves the chosen font in place.
    cosmic::config::COSMIC_TK
        .write()
        .unwrap()
        .interface_font
        .family = "Cantarell".into();
    assert_eq!(cosmic::font::default().family, Family::Name("Inter"));

    // Setting the same typography again builds nothing anew.
    design::set_typography(chosen);
    assert_eq!(design::typography_epoch(), epoch + 1);

    design::set_typography(TypographyConfig::DEFAULT);
    assert_eq!(cosmic::font::default().family, Family::Name("Cantarell"));
    assert_eq!(cosmic::font::default().weight, desktop.weight);
}
