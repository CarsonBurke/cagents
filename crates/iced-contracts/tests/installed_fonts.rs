use iced_graphics::text::{cosmic_text::fontdb::Source, font_system, load_installed_fonts_with};

/// An application that knows what is installed has no font file opened.
#[test]
fn an_application_loads_the_installed_fonts_itself() {
    load_installed_fonts_with(|database| {
        let font = include_bytes!("../../../vendor/cosmic-text/fonts/FiraMono-Medium.ttf");
        database.load_font_data(font.to_vec());
    });

    let fonts = font_system().read().unwrap();
    let faces = || fonts.db().faces();
    assert!(faces().any(|face| face.post_script_name == "FiraMono-Medium"));
    assert!(faces().all(|face| matches!(face.source, Source::Binary(_))));
}
