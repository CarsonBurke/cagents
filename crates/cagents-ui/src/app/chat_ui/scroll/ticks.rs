//! Where Find's matches are in the whole conversation, as ticks beside the
//! transcript's scrollbar.
use super::*;
use std::cell::RefCell;

/// How tall a tick is, and the one of the match the reader is at, which is
/// as wide as the rail.
const HEIGHT: f32 = 2.0;
const CURRENT_HEIGHT: f32 = 4.0;
/// The others recede behind it.
const ALPHA: f32 = 0.55;
/// How finely the unloaded history on either side is told apart: more so
/// than any scrollbar is tall, so that what is kept of its matches is
/// bounded and no less is seen.
const PARTS: f32 = 4096.0;

/// Where a match is.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app::chat_ui) enum Place {
    /// This part of the way through the history before the loaded window.
    Before(f32),
    /// In this item of the window, or this part of the way through it where
    /// no row says where the item is.
    Loaded(String, f32),
    /// This part of the way through the history after the window.
    After(f32),
}
impl Place {
    /// Whether no scrollbar would show the two apart, wherever the rows are.
    fn meets(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Before(one), Self::Before(two)) | (Self::After(one), Self::After(two)) => {
                (one * PARTS) as u32 == (two * PARTS) as u32
            }
            _ => false,
        }
    }
}

/// What the ticks are made from, which says when they are to be made anew.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app::chat_ui) struct Source {
    /// Changes with the listed matches and their places.
    pub listing: u64,
    /// Which of them the reader is at.
    pub current: Option<usize>,
    /// The first item of the window, and the one after its last.
    pub window: (u64, u64),
    /// How many items there are before the window and after it.
    pub around: (u64, u64),
}

#[derive(Default)]
pub(super) struct Ticks {
    source: Source,
    current: Option<Place>,
    /// From the newest, without those that meet the one before.
    places: Vec<Place>,
}

impl Memory {
    /// Shows the matches of `source`, which are at `places` from the newest,
    /// and the one the reader is at, which is at `current`.
    pub(in crate::app::chat_ui) fn mark_ticks(
        &self,
        source: Source,
        current: impl FnOnce() -> Option<Place>,
        places: impl FnOnce() -> Vec<Place>,
    ) {
        let mut ticks = self.2.borrow_mut();
        let was = std::mem::replace(&mut ticks.source, source);
        if was == source {
            return;
        }
        ticks.current = current();
        let current = source.current;
        if (Source { current, ..was }) != source {
            ticks.places = places();
            ticks.places.dedup_by(|place, before| place.meets(before));
        }
    }
    /// How many matches have a tick, and which of them the reader is at.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn ticks(&self) -> (usize, Option<usize>) {
        let ticks = self.2.borrow();
        (ticks.places.len(), ticks.source.current)
    }
}

/// The ticks as last drawn: how far down the rail each is, and the current
/// one. Matches that come to the same place there share a tick.
#[derive(Default)]
pub(super) struct Drawn {
    of: Option<Of>,
    at: Vec<f32>,
    current: Option<f32>,
}
#[derive(Clone, Copy, PartialEq)]
struct Of {
    source: Source,
    /// The layout pass that last moved a row.
    moved: u64,
    content: f32,
    unloaded: view::Unloaded,
    rail: f32,
}

impl Drawn {
    fn new(of: Of, ticks: &Ticks, rows: &[Row]) -> Self {
        let mut tops: HashMap<&str, f32, foldhash::fast::RandomState> = HashMap::default();
        for row in rows {
            tops.entry(find_navigation::canonical(&row.id))
                .or_insert(row.bounds.y);
        }
        let content = of.content;
        let view::Unloaded { before, after } = of.unloaded;
        let loaded = (content - before - after).max(0.0);
        let down = |place: &Place| {
            let y = match place {
                Place::Before(through) => through * before,
                Place::Loaded(item, through) => tops
                    .get(item.as_str())
                    .copied()
                    .unwrap_or(before + through * loaded),
                Place::After(through) => content - after + through * after,
            };
            (y / content.max(1.0) * of.rail)
                .round()
                .clamp(0.0, (of.rail - HEIGHT).max(0.0))
        };
        let mut track = vec![false; of.rail.max(0.0) as usize + 1];
        for place in &ticks.places {
            if let Some(marked) = track.get_mut(down(place) as usize) {
                *marked = true;
            }
        }
        let marked = track.iter().enumerate().filter(|(_, marked)| **marked);
        Self {
            of: Some(of),
            at: marked.map(|(y, _)| y as f32).collect(),
            current: ticks.current.as_ref().map(down),
        }
    }
}

/// Draws the ticks over the rail at the right of the transcript, which is at
/// `bounds`.
pub(super) fn draw(
    memory: &Memory,
    drawn: &RefCell<Drawn>,
    subagent: Option<&str>,
    unloaded: view::Unloaded,
    renderer: &mut cosmic::Renderer,
    theme: &cosmic::Theme,
    bounds: Rectangle,
) {
    use iced::advanced::Renderer as _;
    let ticks = memory.2.borrow();
    if ticks.places.is_empty() {
        return;
    }
    let anchor = memory.0.borrow();
    let context = anchor
        .contexts
        .iter()
        .find(|context| context.subagent.as_deref() == subagent);
    let Some((context, geometry)) = context.and_then(|context| Some((context, context.geometry?)))
    else {
        return;
    };
    // Where everything is in view there is no scrollbar.
    if geometry.travel() <= 0.5 {
        return;
    }
    let of = Of {
        source: ticks.source,
        moved: context.moved,
        content: geometry.content.height,
        unloaded,
        rail: bounds.height,
    };
    let mut drawn = drawn.borrow_mut();
    if drawn.of != Some(of) {
        *drawn = Drawn::new(of, &ticks, &context.rows);
    }
    let accent = design::accent_color(theme);
    let tick = |renderer: &mut cosmic::Renderer, y: f32, size: Size, color: iced::Color| {
        let rail = bounds.x + bounds.width - design::SCROLLBAR_GUTTER;
        renderer.fill_quad(
            renderer::Quad {
                bounds: Rectangle::new(
                    iced::Point::new(
                        rail + (design::SCROLLBAR_GUTTER - size.width) / 2.0,
                        bounds.y + y,
                    ),
                    size,
                ),
                border: iced::Border {
                    radius: (size.height / 2.0).into(),
                    ..iced::Border::default()
                },
                ..renderer::Quad::default()
            },
            color,
        );
    };
    renderer.with_layer(bounds, |renderer| {
        let size = Size::new(design::SCROLLBAR_THUMB_WIDTH, HEIGHT);
        for y in &drawn.at {
            tick(renderer, *y, size, iced::Color { a: ALPHA, ..accent });
        }
        if let Some(y) = drawn.current {
            let y = (y - (CURRENT_HEIGHT - HEIGHT) / 2.0)
                .clamp(0.0, (bounds.height - CURRENT_HEIGHT).max(0.0));
            let size = Size::new(design::SCROLLBAR_GUTTER, CURRENT_HEIGHT);
            tick(renderer, y, size, accent);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tick is as far down the rail as its match is in the conversation,
    /// what isn't loaded included.
    #[test]
    fn ticks_stand_for_the_whole_conversation() {
        let row = |id: &str, y| Row {
            id: id.into(),
            bounds: Rectangle::new(iced::Point::new(0.0, y), Size::new(400.0, 100.0)),
            placeholder: false,
        };
        let of = Of {
            source: Source::default(),
            moved: 0,
            content: 10_000.0,
            unloaded: view::Unloaded {
                before: 4_000.0,
                after: 2_000.0,
            },
            rail: 500.0,
        };
        let places = [
            Place::After(0.5),
            Place::Loaded("undrawn".into(), 0.5),
            Place::Loaded("b".into(), 0.9),
            Place::Loaded("a".into(), 0.1),
            Place::Before(0.25),
            Place::Before(0.2501),
        ];
        let rows = [row("a", 4_100.0), row("b", 5_000.0)];
        let mut ticks = Ticks {
            source: of.source,
            current: Some(places[2].clone()),
            places: places.into(),
        };
        let drawn = Drawn::new(of, &ticks, &rows);
        assert_eq!(drawn.at, [50.0, 205.0, 250.0, 300.0, 450.0]);
        assert_eq!(drawn.current, Some(250.0));
        ticks.current = None;
        assert_eq!(Drawn::new(of, &ticks, &rows).current, None);
    }

    #[test]
    fn ticks_are_placed_again_only_when_a_match_moved() {
        let memory = Memory::default();
        let source = Source {
            listing: 1,
            current: Some(0),
            window: (0, 9),
            around: (0, 0),
        };
        let at = |place| move || Some(Place::Before(place));
        memory.mark_ticks(source, at(0.5), || {
            vec![Place::Before(0.5), Place::Before(0.2)]
        });
        assert_eq!(memory.ticks(), (2, Some(0)));
        let current = Some(1);
        memory.mark_ticks(Source { current, ..source }, at(0.2), || {
            unreachable!("only the reader moved")
        });
        assert_eq!(memory.ticks(), (2, Some(1)));
        memory.mark_ticks(Source::default(), || None, Vec::new);
        assert_eq!(memory.ticks(), (0, None));
    }

    /// However many matches there are, what is kept to draw them is bounded
    /// by how finely a scrollbar can show them.
    #[test]
    fn matches_nobody_could_tell_apart_share_a_tick() {
        let memory = Memory::default();
        let source = Source {
            listing: 1,
            ..Source::default()
        };
        let through = |at: u32| (at as f32 + 0.5) / 50_000.0;
        memory.mark_ticks(
            source,
            || None,
            || {
                let after = (0..50_000).rev().map(|at| Place::After(through(at)));
                let loaded = (0..3).map(|at| Place::Loaded(format!("item-{at}"), 0.5));
                let before = (0..50_000).rev().map(|at| Place::Before(through(at)));
                after.chain(loaded).chain(before).collect()
            },
        );
        assert_eq!(memory.ticks().0, 2 * PARTS as usize + 3);
    }
}
