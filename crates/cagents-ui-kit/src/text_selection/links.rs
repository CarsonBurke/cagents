//! Links in shaped text as stops for the keyboard.
//!
//! Text is one widget whatever it holds, so it offers each of its links to Tab
//! itself. The kit's [`rich`](super::rich) text and the chat's own prose (in
//! the application) keep the same stops, find them on screen the same way and
//! outline the one with the keyboard alike.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::ops::Range;

use cosmic::iced::advanced::widget::{Id, Operation, operation};
use cosmic::iced::advanced::{Renderer as _, renderer};
use cosmic::iced::{Border, Color, Point, Rectangle, Size, Vector};
use cosmic::{Renderer, Theme};

use super::Paragraph;
use crate::design;

/// One link among a text, however many spans and lines it takes.
#[derive(Clone, Debug)]
pub struct LinkStop<Link, Tip = ()> {
    /// The link's identity, for the keyboard and for assistive technology.
    pub id: Id,
    pub spans: Range<usize>,
    /// Its text, among that of all the spans laid end to end.
    pub bytes: Range<usize>,
    pub link: Link,
    /// What else the text has to say of the link.
    pub tip: Tip,
}

/// Gives each of `stops` the identity it had among `old`, and with it the
/// keyboard: that of the same link where it was, or else of the next one to
/// the same address, as closing `**bold**` moves all the text after it. Both
/// are in reading order.
pub fn keep_ids<Link: Eq + Hash, Tip>(
    old: &[LinkStop<Link, Tip>],
    stops: &mut [LinkStop<Link, Tip>],
) {
    let mut kept = vec![false; stops.len()];
    let mut left: HashMap<&Link, VecDeque<&Id>> = HashMap::new();
    let mut unread = stops.iter_mut().zip(&mut kept).peekable();
    for old in old {
        while unread
            .next_if(|(stop, _)| stop.bytes.start < old.bytes.start)
            .is_some()
        {}
        let in_place = unread
            .next_if(|(stop, _)| stop.bytes.start == old.bytes.start && stop.link == old.link);
        if let Some((stop, kept)) = in_place {
            stop.id = old.id.clone();
            *kept = true;
        } else {
            left.entry(&old.link).or_default().push_back(&old.id);
        }
    }
    for (stop, _) in stops.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
        if let Some(id) = left.get_mut(&stop.link).and_then(VecDeque::pop_front) {
            stop.id = id.clone();
        }
    }
}

/// Where the link with the identity `id` is among `stops`.
pub fn position<Link, Tip>(stops: &[LinkStop<Link, Tip>], id: &Id) -> Option<usize> {
    stops.iter().position(|stop| stop.id == *id)
}

/// `stop` as `stops` now have it, or the link nearest before where it was, or
/// else the first.
pub fn near<Link, Tip>(stops: &[LinkStop<Link, Tip>], stop: &LinkStop<Link, Tip>) -> Option<usize> {
    position(stops, &stop.id).or_else(|| {
        let after = stops.partition_point(|other| other.bytes.start <= stop.bytes.start);
        (!stops.is_empty()).then(|| after.saturating_sub(1))
    })
}

/// The bounds of each of `stops` on every line of `paragraph` it is on.
pub fn shaped_lines<Link, Tip>(
    paragraph: &Paragraph,
    stops: &[LinkStop<Link, Tip>],
) -> Vec<Vec<Rectangle>> {
    let mut lines = vec![Vec::new(); stops.len()];
    for run in paragraph.buffer().layout_runs() {
        let mut row: Vec<(usize, f32, f32)> = Vec::new();
        for glyph in run.glyphs {
            let at = stops.partition_point(|stop| stop.spans.end <= glyph.metadata);
            if !stops
                .get(at)
                .is_some_and(|stop| stop.spans.contains(&glyph.metadata))
            {
                continue;
            }
            let left = glyph.x.min(glyph.x + glyph.w);
            let right = glyph.x.max(glyph.x + glyph.w);
            match row.iter_mut().find(|(stop, ..)| *stop == at) {
                Some((_, start, end)) => {
                    *start = start.min(left);
                    *end = end.max(right);
                }
                None => row.push((at, left, right)),
            }
        }
        for (at, left, right) in row {
            lines[at].push(Rectangle::new(
                Point::new(left, run.line_top),
                Size::new((right - left).max(1.0), run.line_height),
            ));
        }
    }
    lines
}

/// What holds all of `lines`.
pub fn enclosing(lines: &[Rectangle]) -> Option<Rectangle> {
    lines.iter().copied().reduce(|all, line| all.union(&line))
}

/// Highlights the link that has keyboard focus, on each of the `lines` it is
/// on, using the soft neutral focus fill (and a neutral edge in high contrast).
pub fn draw_focus(renderer: &mut Renderer, theme: &Theme, lines: &[Rectangle], origin: Vector) {
    if crate::interaction::pointer_pressed_last() {
        return;
    }
    let hc = theme.cosmic().is_high_contrast;
    for line in lines {
        renderer.fill_quad(
            renderer::Quad {
                bounds: (*line + origin).expand(design::BORDER_WIDTH),
                border: Border {
                    color: if hc {
                        design::focus_edge(theme)
                    } else {
                        Color::TRANSPARENT
                    },
                    width: if hc { design::BORDER_WIDTH } else { 0.0 },
                    radius: design::RADIUS_XS.into(),
                },
                ..Default::default()
            },
            design::focus_fill(theme),
        );
    }
}

/// Handed to an operation by the link that has the keyboard, under its
/// identity and right after it reports itself as a control.
pub(crate) struct FocusedLink;

/// Reports the link `id` to `operation` as a control in `bounds`.
pub fn operate(
    operation: &mut dyn Operation,
    id: &Id,
    bounds: Rectangle,
    mut focus: StopFocus<'_>,
) {
    operation.focusable(Some(id), bounds, &mut focus);
    if operation::Focusable::is_focused(&focus) {
        operation.custom(Some(id), bounds, &mut FocusedLink);
    }
}

/// One link's hold on the keyboard, among those of its text.
pub struct StopFocus<'a> {
    /// The link of the text that has the keyboard.
    pub focused: &'a mut Option<usize>,
    pub index: usize,
}

impl operation::Focusable for StopFocus<'_> {
    fn is_focused(&self) -> bool {
        *self.focused == Some(self.index)
    }

    fn focus(&mut self) {
        *self.focused = Some(self.index);
    }

    fn unfocus(&mut self) {
        if *self.focused == Some(self.index) {
            *self.focused = None;
        }
    }
}
