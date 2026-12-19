//! Regression for cagents #7918: a glyph's physical vertical position
//! follows one pixel grid on both sides of the text area's origin.
use cosmic_text::{
    Attrs, AttrsList, Ellipsize, Family, FontSystem, Hinting, LayoutGlyph, ShapeBuffer, ShapeLine,
    Shaping, Wrap, fontdb,
};

fn glyph() -> LayoutGlyph {
    let mut db = fontdb::Database::new();
    db.load_font_data(
        include_bytes!("../../libcosmic/res/open-sans/OpenSans-Regular.ttf").to_vec(),
    );
    let mut fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
    let attrs = Attrs::new().family(Family::Name("Open Sans"));
    let shaped = ShapeLine::new(
        &mut fonts,
        "H",
        &AttrsList::new(&attrs),
        Shaping::Advanced,
        8,
    );
    let mut lines = Vec::new();
    shaped.layout_to_buffer(
        &mut ShapeBuffer::default(),
        14.0,
        None,
        Wrap::None,
        Ellipsize::None,
        None,
        &mut lines,
        None,
        Hinting::Disabled,
    );
    lines[0].glyphs[0].clone()
}

#[test]
fn vertical_position_floors_on_both_sides_of_the_origin() {
    let glyph = glyph();
    for scale in [1.0, 2.0] {
        for tenths in -40..=40 {
            let top = tenths as f32 / 10.0;
            let y = glyph.physical((0.0, top), scale).y;
            let y_offset = glyph.font_size * glyph.y_offset;
            let expected = (glyph.y - y_offset).mul_add(scale, top).floor() as i32;
            assert_eq!(y, expected, "scale {scale}, top {top}");
            // One pixel higher draws exactly one pixel higher, including
            // across the origin.
            assert_eq!(
                glyph.physical((0.0, top - 1.0), scale).y,
                y - 1,
                "scale {scale}, top {top}"
            );
        }
    }
}
