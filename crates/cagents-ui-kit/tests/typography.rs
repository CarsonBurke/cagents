//! The font settings are the process's, so what changes them runs apart from the
//! tests that measure text.

use std::{
    cell::Cell,
    rc::Rc,
    sync::{Mutex, MutexGuard, PoisonError},
};

use cagents::settings::AppSettings;
use cagents_ui_kit::{
    design::{self, TypographyConfig},
    retained_subtree, ui_controls,
};
use cosmic::{
    Element,
    iced::{
        Font, Pixels, Size,
        advanced::{layout, renderer::Headless, widget::Tree},
        font::Family,
    },
};

/// Holds the process's typography for one test at a time.
fn typography() -> MutexGuard<'static, ()> {
    static HELD: Mutex<()> = Mutex::new(());
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sized(interface_size: f32) -> TypographyConfig {
    TypographyConfig {
        interface_size,
        ..TypographyConfig::DEFAULT
    }
}

#[test]
fn a_kept_subtree_is_built_again_in_a_new_typography() {
    let _held = typography();
    design::set_typography(TypographyConfig::DEFAULT);
    let builds = Rc::new(Cell::new(0));
    let view = || -> Element<'_, ()> {
        let builds = Rc::clone(&builds);
        retained_subtree::view((), move || {
            builds.set(builds.get() + 1);
            design::body("Kept").into()
        })
    };
    let mut tree = Tree::new(view());
    tree.diff(view().as_widget_mut());
    assert_eq!(builds.get(), 1);

    design::set_typography(sized(16.0));
    tree.diff(view().as_widget_mut());
    tree.diff(view().as_widget_mut());
    assert_eq!(builds.get(), 2);
    design::set_typography(TypographyConfig::DEFAULT);
}

/// The toolkit's field shapes its value only as the words change, and places
/// the caret by that.
#[test]
fn a_field_shapes_its_value_again_in_a_new_typography() {
    let _held = typography();
    design::set_typography(TypographyConfig::DEFAULT);
    let renderer = cosmic::iced::futures::executor::block_on(<cosmic::Renderer as Headless>::new(
        Font::DEFAULT,
        Pixels(14.0),
        Some("tiny-skia"),
    ))
    .expect("create a headless renderer");
    let mut tree = None;
    let mut width = || {
        let mut field: Element<'_, ()> = ui_controls::field::text("Name", "the same words").into();
        let tree = tree.get_or_insert_with(|| Tree::new(&field));
        tree.diff(field.as_widget_mut());
        field.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
        );
        tree.children[0]
            .state
            .downcast_ref::<cosmic::widget::text_input::State>()
            .value
            .min_width()
    };
    let usual = width();
    design::set_typography(sized(16.0));
    let larger = width();
    assert!(usual > 0.0 && larger > usual, "{usual} then {larger}");
    design::set_typography(TypographyConfig::DEFAULT);
    assert_eq!(width(), usual);
}

#[test]
fn the_interface_font_is_the_toolkits_too() {
    let _held = typography();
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
