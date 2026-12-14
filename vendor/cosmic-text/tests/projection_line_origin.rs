//! cagents: a projection's lines keep the positions they have in the whole
//! layout, so they round to the same device pixels whichever row it starts at.

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping};

fn shaped(fonts: &mut FontSystem, text: &str) -> Buffer {
    // A fractional line pitch, as prose's 1.4 line height at 14 px gives: its
    // rows sit at fractional tops, and a projection that measured its lines
    // from zero rounded them differently for every first row.
    let mut buffer = Buffer::new(fonts, Metrics::new(14.0, 19.6));
    buffer.set_size(Some(360.0), None);
    buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);
    buffer
}

#[test]
fn projected_lines_keep_their_full_layout_positions_bit_for_bit() {
    let mut fonts = FontSystem::new();
    let text = "a paragraph that wraps across many rows ".repeat(200);
    let full = shaped(&mut fonts, &text);
    let full_runs = full
        .layout_runs()
        .map(|run| (run.line_top.to_bits(), run.line_y.to_bits()))
        .collect::<Vec<_>>();
    let snapshot = shaped(&mut fonts, &text)
        .into_layout_snapshot()
        .expect("fully shaped fixture");
    let last = snapshot.visual_line_count();
    assert_eq!(full_runs.len(), last);
    assert!(last > 40);
    for range in (0..last - 5).step_by(3).map(|start| start..start + 5) {
        let projected = snapshot.project(range.clone()).expect("valid visual range");
        let top = snapshot.line_top(range.start).unwrap();
        assert_eq!(projected.top().to_bits(), top.to_bits());
        assert_eq!(projected.buffer().origin().to_bits(), top.to_bits());
        let runs = projected
            .buffer()
            .layout_runs()
            .map(|run| (run.line_top.to_bits(), run.line_y.to_bits()))
            .collect::<Vec<_>>();
        assert_eq!(runs, full_runs[range.clone()], "visual lines {range:?}");
        assert_eq!(projected.buffer().draw_runs().count(), range.len());

        // Hits take the same paragraph coordinates.
        let y = snapshot.line_top(range.start + 2).unwrap() + 1.0;
        assert_eq!(projected.buffer().hit(0.0, y).map(|hit| hit.line), Some(2));
    }
}

#[test]
fn an_ordinary_buffer_starts_its_lines_at_zero() {
    let mut fonts = FontSystem::new();
    let buffer = shaped(&mut fonts, "one line");
    assert_eq!(buffer.origin(), 0.0);
    assert_eq!(buffer.layout_runs().next().unwrap().line_top, 0.0);
}
