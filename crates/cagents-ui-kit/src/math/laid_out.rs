//! Formulas among the spans of a paragraph: the box each is laid out as, and
//! drawing them over their boxes.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use cosmic::iced::advanced::graphics::text::cosmic_text::Buffer;
use cosmic::iced::widget::text::{LineHeight, Span};
use cosmic::iced::{Color, Pixels, Rectangle, Vector};

use super::Formula;

/// The line height of text beside no formula, relative to its size.
fn plain_line() -> f32 {
    match LineHeight::default() {
        LineHeight::Relative(line) => line,
        LineHeight::Absolute(_) => 1.3,
    }
}

impl Formula {
    /// The height of a line of ordinary text that holds this formula.
    pub fn line(&self) -> LineHeight {
        LineHeight::Relative(self.line_height(plain_line()))
    }

    /// `span`, laid out as this formula's box, scaled as the formula is to
    /// fit `room`; `None` when it fits as it is.
    pub fn fitted<Link: Clone>(
        &self,
        span: &Span<'static, Link>,
        room: f32,
        size: Pixels,
    ) -> Option<Span<'static, Link>> {
        let fit = self.fit_scale(room, span.size.unwrap_or(size).0);
        ((fit - 1.0).abs() >= f32::EPSILON).then(|| {
            span.clone()
                .inline_box(self.advance() * fit)
                .line_height(LineHeight::Relative(
                    self.line_height_scaled(plain_line(), fit),
                ))
        })
    }
}

/// `ranges` widened to the whole of each formula they touch: a formula is
/// one box, washed whole or not at all, as it copies whole.
pub fn whole<'a>(ranges: &'a [Range<usize>], formulas: &[Range<usize>]) -> Cow<'a, [Range<usize>]> {
    let touched = |range: &Range<usize>| {
        let first = formulas.partition_point(|formula| formula.end <= range.start);
        formulas[first..]
            .iter()
            .take_while(|formula| formula.start < range.end)
            .fold(None, |whole: Option<Range<usize>>, formula| {
                Some(whole.map_or(formula.clone(), |whole| whole.start..formula.end))
            })
            .filter(|_| !range.is_empty())
    };
    if !ranges.iter().any(|range| touched(range).is_some()) {
        return Cow::Borrowed(ranges);
    }
    let mut widened: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        let range = match touched(range) {
            Some(whole) => range.start.min(whole.start)..range.end.max(whole.end),
            None => range.clone(),
        };
        match widened.last_mut() {
            Some(last) if range.start < last.end => {
                last.end = last.end.max(range.end);
            }
            _ => widened.push(range),
        }
    }
    Cow::Owned(widened)
}

/// Draws `formulas`, each with the index of its span among the `spans` laid
/// out in `buffer`, in order. The buffer's origin is at `origin`. Each is
/// drawn over its box where it starts, on its line's baseline, scaled to fit
/// `room` when it is wider, for `scale` device pixels to a logical one.
pub fn draw_all<Link>(
    renderer: &mut cosmic::Renderer,
    buffer: &Buffer,
    spans: &[Span<'_, Link>],
    formulas: &[(usize, Arc<Formula>)],
    origin: Vector,
    room: f32,
    size: Pixels,
    text_color: Color,
    clip: Rectangle,
    scale: f64,
) {
    if formulas.is_empty() {
        return;
    }
    let mut drawn = vec![false; formulas.len()];
    for run in buffer.layout_runs() {
        if run.line_top + run.line_height + origin.y < clip.y
            || run.line_top + origin.y > clip.y + clip.height
        {
            continue;
        }
        for glyph in run.glyphs {
            let Ok(found) = formulas.binary_search_by_key(&glyph.metadata, |(span, _)| *span)
            else {
                continue;
            };
            // The box is the formula's first glyph; the rest take no room.
            if std::mem::replace(&mut drawn[found], true) {
                continue;
            }
            let span = spans.get(glyph.metadata);
            super::draw(
                renderer,
                &formulas[found].1,
                origin.x + glyph.x.min(glyph.x + glyph.w),
                origin.y + run.line_y,
                room,
                span.and_then(|span| span.size).unwrap_or(size).0,
                super::ink(span.and_then(|span| span.color), text_color),
                clip,
                scale as f32,
            );
        }
    }
}
