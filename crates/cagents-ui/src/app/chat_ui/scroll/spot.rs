//! A reader's place in a transcript, in a form that the window's next process
//! can bring them back to.
//!
//! Moving through a transcript sends no message, so nothing in the model hears
//! of it. What draws the transcript hands the place over instead, so that it
//! is always the one that was last on screen.
use super::*;
use serde::{Deserialize, Serialize};

/// How many subagents' transcripts have their place kept, beside the
/// conversation's own.
const AGENTS: usize = 4;

/// Where a reader is in one transcript.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Spot {
    /// The subagent whose transcript it is, or none for the conversation's.
    agent: Option<String>,
    /// They are at the end and follow it. Of the rest only the size and the
    /// last row are known then: all else moves with whatever arrives.
    at_end: bool,
    /// How far down the transcript they are.
    top: f32,
    width: f32,
    height: f32,
    /// How much comes after what they see, counted up to another screenful,
    /// so that it stays the same while the transcript grows out of sight.
    below: f32,
    /// Space for unloaded history stood around what was loaded.
    spaced: bool,
    /// How much of the pane's top was covered.
    covered: f32,
    /// The rows they see, or the one nearest to them.
    rows: Vec<SpotRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SpotRow {
    id: String,
    /// How far below the viewport's top it begins.
    at: f32,
    height: f32,
    /// It was never drawn there, so this is an estimate.
    estimated: bool,
}

impl Spot {
    fn of(reading: &Reading) -> Self {
        let Size { width, height } = reading.geometry.viewport;
        if reading.at_end {
            let last = reading.rows.iter().rev().find(|row| row.names_item());
            return Self {
                agent: reading.subagent.clone(),
                at_end: true,
                width,
                height,
                rows: last
                    .map(|row| SpotRow {
                        id: row.id.clone(),
                        ..SpotRow::default()
                    })
                    .into_iter()
                    .collect(),
                ..Self::default()
            };
        }
        Self {
            agent: reading.subagent.clone(),
            at_end: false,
            top: reading.top,
            width,
            height,
            below: below(reading.geometry, reading.top),
            spaced: reading.spaced,
            covered: reading.covered,
            rows: reading
                .rows
                .iter()
                .map(|row| SpotRow {
                    id: row.id.clone(),
                    at: row.bounds.y - reading.top,
                    height: row.bounds.height,
                    estimated: row.placeholder,
                })
                .collect(),
        }
    }

    pub(in crate::app::chat_ui) fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    pub(in crate::app::chat_ui) fn at_end(&self) -> bool {
        self.at_end
    }

    /// The items whose rows they see, those that were drawn first: another
    /// one may have been folded away.
    pub(in crate::app::chat_ui) fn rows(&self) -> impl Iterator<Item = &str> {
        let of = |estimated| (self.rows.iter()).filter(move |row| row.estimated == estimated);
        of(false).chain(of(true)).map(|row| row.id.as_str())
    }

    /// Whether this is where the transcript opens by itself, as a subagent's
    /// does at its start. Where the conversation's opens depends on what the
    /// agent said last.
    fn is_where_it_opens(&self) -> bool {
        self.agent.is_some() && !self.at_end && self.top <= 0.5
    }

    /// The same as this process measures it, unless what was read makes no
    /// sense.
    fn reading(self) -> Option<Reading> {
        let lengths = [self.top, self.width, self.height, self.below, self.covered];
        let sound = lengths
            .into_iter()
            .all(|length| length.is_finite() && length >= 0.0)
            && self.height > 0.0;
        let top = self.top;
        let rows: Vec<_> = self
            .rows
            .into_iter()
            .filter(|row| row.at.is_finite() && row.height.is_finite())
            .map(|row| Row {
                id: row.id,
                bounds: Rectangle::new(
                    iced::Point::new(0.0, top + row.at),
                    Size::new(self.width, row.height),
                ),
                placeholder: row.estimated,
            })
            .collect();
        Some(Reading {
            subagent: self.agent,
            geometry: Geometry {
                viewport: Size::new(self.width, self.height),
                content: Size::new(self.width, top + self.height + self.below),
            },
            top,
            rows,
            spaced: self.spaced,
            covered: self.covered,
            at_end: self.at_end,
            item: None,
            awaits: None,
        })
        .filter(|reading| sound && reading.is_known())
    }
}

fn below(geometry: Geometry, top: f32) -> f32 {
    (geometry.travel() - top).clamp(0.0, geometry.viewport.height.max(0.0))
}

/// Everything a reader's places depend on, to tell cheaply whether any moved.
#[derive(Clone, Copy, PartialEq)]
struct Sight {
    active: Option<usize>,
    revision: u64,
    moved: u64,
    top: Option<f32>,
    viewport: Option<Size>,
    below: f32,
    at_end: bool,
}

/// Who is told the reader's places as they are drawn.
pub(super) struct Watch {
    tell: Box<dyn Fn(Vec<Spot>)>,
    told: Option<Sight>,
}

impl Memory {
    /// Has `tell` take the reader's places now and whenever one is drawn that
    /// has moved.
    pub(in crate::app::chat_ui) fn watch(&self, tell: impl Fn(Vec<Spot>) + 'static) {
        *self.3.borrow_mut() = Some(Watch {
            tell: Box::new(tell),
            told: None,
        });
    }

    /// The transcript was drawn as it is remembered here.
    pub(in crate::app::chat_ui) fn drawn(&self) {
        let mut watch = self.3.borrow_mut();
        let Some(watch) = watch.as_mut() else {
            return;
        };
        let sight = self.0.borrow().sight();
        if watch.told.replace(sight) != Some(sight) {
            (watch.tell)(self.spots());
        }
    }

    /// Where the reader is in each transcript that may not open there.
    pub(in crate::app::chat_ui) fn spots(&self) -> Vec<Spot> {
        let mut agents: Vec<_> = (self.0.borrow().contexts.iter())
            .filter(|context| context.read || context.edge.is_some())
            .filter_map(|context| Some((context.used, context.subagent.clone()?)))
            .collect();
        agents.sort_unstable_by_key(|(used, _)| std::cmp::Reverse(*used));
        agents.truncate(AGENTS);
        std::iter::once(None)
            .chain(agents.iter().map(|(_, agent)| Some(agent.as_str())))
            .filter_map(|agent| self.reading(agent))
            .filter(Reading::is_known)
            .map(|reading| Spot::of(&reading))
            .filter(|spot| !spot.is_where_it_opens())
            .collect()
    }

    /// Brings the reader back to `spot`, which another process drew, in the
    /// transcript that is `shown` or once theirs is.
    pub(in crate::app::chat_ui) fn take_up(&self, spot: Spot, shown: bool) {
        let Some(reading) = spot.reading() else {
            return;
        };
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        let index = anchor.context_index(reading.subagent());
        // One on screen says itself where it is, unless it was still empty.
        // What it says from now on is no longer about this place, and neither
        // is the conversation's own once a subagent's takes the pane.
        let empty = !anchor.contexts[index].read;
        if empty || !shown && reading.subagent.is_none() {
            anchor.active.take_if(|active| *active == index);
        }
        if anchor.active != Some(index) {
            anchor.clock += 1;
            anchor.contexts[index] = Context {
                subagent: reading.subagent.clone(),
                geometry: Some(reading.geometry),
                top: Some(reading.top),
                rows: reading.rows.clone(),
                spaced: reading.spaced,
                covered: reading.covered,
                follow_end: reading.at_end,
                edge: reading.at_end.then_some(Edge::End),
                used: anchor.clock,
                // What fills the pane at the end is prepared before it shows,
                // as in any chat that opens.
                read: !reading.at_end,
                ..Context::default()
            };
        }
        drop(anchor);
        if shown && reading.at_end {
            self.request_edge(reading.subagent(), Edge::End);
        } else if shown {
            // It holds until any of the rows is loaded.
            self.go_back(reading);
        }
    }
}

impl Anchor {
    fn sight(&self) -> Sight {
        let context = self.active.map(|index| &self.contexts[index]);
        let place = context.and_then(|context| context.geometry.zip(context.top));
        Sight {
            active: self.active,
            revision: self.revision,
            moved: context.map_or(0, |context| context.moved),
            top: place.map(|(_, top)| top),
            viewport: place.map(|(geometry, _)| geometry.viewport),
            below: place.map_or(0.0, |(geometry, top)| below(geometry, top)),
            at_end: context
                .zip(place)
                .is_some_and(|(context, (geometry, top))| context.at_end(geometry, top)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::test_support::operated;
    use std::cell::RefCell;

    const VIEW: Size = Size::new(720.0, 400.0);

    /// A transcript of `heights`, each a row under its letter.
    fn transcript(memory: &Memory, heights: &[(&'static str, f32)]) -> Element<'static, Message> {
        transcript_with(memory, heights, History::default())
    }

    fn transcript_with(
        memory: &Memory,
        heights: &[(&'static str, f32)],
        history: History<'static>,
    ) -> Element<'static, Message> {
        transcript_observed(
            widget::column::with_children(
                heights
                    .iter()
                    .map(|(id, height)| {
                        item(id, widget::Space::new().height(*height).width(Length::Fill))
                    })
                    .collect::<Vec<_>>(),
            ),
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
            vec![],
            true,
            heights.iter().map(|(id, _)| (item_id(id), *id)).collect(),
            Observations::default(),
            memory.clone(),
            false,
            HashSet::new(),
            None,
            history,
        )
    }

    struct Shown {
        element: Element<'static, Message>,
        tree: Tree,
        node: layout::Node,
        renderer: cosmic::Renderer,
    }

    impl Shown {
        fn new(memory: &Memory, heights: &[(&'static str, f32)]) -> Self {
            Self::of(transcript(memory, heights))
        }

        fn of(mut element: Element<'static, Message>) -> Self {
            let renderer = crate::app::tests::headless_renderer();
            let mut tree = Tree::new(&element);
            let limits = layout::Limits::new(Size::ZERO, VIEW);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            Self {
                element,
                tree,
                node,
                renderer,
            }
        }

        fn wheel(&mut self, by: f32) -> Vec<Message> {
            let mut messages = Vec::new();
            self.element.as_widget_mut().update(
                &mut self.tree,
                &Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels { x: 0.0, y: by },
                }),
                Layout::new(&self.node),
                mouse::Cursor::Available(iced::Point::new(100.0, 100.0)),
                &self.renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(VIEW),
            );
            messages
        }

        fn draw(&mut self) {
            self.element.as_widget().draw(
                &self.tree,
                &mut self.renderer,
                &cosmic::Theme::dark(),
                &renderer::Style::default(),
                Layout::new(&self.node),
                mouse::Cursor::Unavailable,
                &Rectangle::with_size(VIEW),
            );
        }

        fn top(&mut self) -> f32 {
            let Self {
                element,
                tree,
                node,
                renderer,
            } = self;
            operated(element, tree, node, renderer, ReadTop::default())
                .0
                .unwrap()
        }
    }

    type Told = Rc<RefCell<Vec<Vec<Spot>>>>;

    fn watched() -> (Memory, Told) {
        let (memory, told) = (Memory::default(), Told::default());
        let tells = told.clone();
        memory.watch(move |spots| tells.borrow_mut().push(spots));
        (memory, told)
    }

    /// What another process reads.
    fn read(spots: &[Spot]) -> Vec<Spot> {
        serde_json::from_str(&serde_json::to_string(spots).unwrap()).unwrap()
    }

    #[test]
    fn a_place_is_told_as_it_is_drawn_and_another_process_opens_there() {
        let (memory, told) = watched();
        let mut shown = Shown::new(&memory, &[("a", 600.0), ("b", 2000.0)]);
        shown.draw();
        assert!(told.borrow_mut().drain(..).all(|spots| spots[0].at_end()));
        shown.wheel(900.0);
        shown.wheel(20.0);
        assert!(shown.wheel(10.0).is_empty(), "nothing else tells of it");
        shown.draw();
        shown.draw();
        let spots = told.borrow_mut().drain(..).collect::<Vec<_>>();
        let [spots] = spots.as_slice() else {
            panic!("told once for a place, not {}", spots.len());
        };
        assert_eq!(shown.top(), 2200.0 - 930.0);

        // What comes before is measured otherwise there, and more came after.
        let memory = Memory::default();
        memory.take_up(read(spots).remove(0), true);
        let mut next = Shown::new(&memory, &[("a", 700.0), ("b", 2000.0), ("c", 300.0)]);
        assert_eq!(next.top(), 2200.0 - 930.0 + 100.0);
    }

    /// A transcript whose last row is a long answer opens at its first line.
    #[test]
    fn a_reader_at_the_end_of_a_long_answer_comes_back_to_the_end() {
        const LONG: &[(&str, f32)] = &[("a", 600.0), ("b", 2000.0)];
        let answered = |memory: &Memory| {
            Shown::of(transcript_with(
                memory,
                LONG,
                History {
                    answer: Some("b".into()),
                    ..History::default()
                },
            ))
        };
        let (memory, told) = watched();
        assert!(answered(&memory).top() < 2200.0);

        let mut shown = answered(&memory);
        shown.wheel(-2000.0);
        shown.draw();
        assert_eq!(shown.top(), 2200.0);
        let spots = told.borrow().last().unwrap().clone();
        assert_eq!(spots[0].rows().collect::<Vec<_>>(), ["b"]);

        // Even in a process that showed the chat before its messages came.
        for opened_empty in [false, true] {
            let memory = Memory::default();
            if opened_empty {
                Shown::new(&memory, &[]).draw();
            }
            memory.take_up(read(&spots).remove(0), true);
            assert!(memory.unread(None), "what fills the pane is waited for");
            assert_eq!(answered(&memory).top(), 2200.0);
        }
    }

    #[test]
    fn a_reader_at_the_end_stays_in_one_place_while_a_row_grows() {
        let place = |height| {
            let (memory, _) = watched();
            Shown::new(&memory, &[("a", 600.0), ("b", height)]).draw();
            memory.spots()
        };
        assert_eq!(place(900.0), place(1200.0));
    }

    /// As it is behind the transcript of a subagent.
    #[test]
    fn a_place_out_of_sight_is_kept_in_a_chat_that_was_shown_without_it() {
        const ROWS: &[(&str, f32)] = &[("a", 1000.0), ("b", 2000.0)];
        let (memory, _) = watched();
        let mut shown = Shown::new(&memory, ROWS);
        shown.wheel(1500.0);
        shown.draw();
        let spot = read(&memory.spots()).remove(0);

        let others: [&[(&str, f32)]; 2] = [&[], &[("c", 3000.0)]];
        for before in others {
            let memory = Memory::default();
            Shown::new(&memory, before).draw();
            memory.take_up(spot.clone(), false);
            assert_eq!(Shown::new(&memory, ROWS).top(), 1100.0, "{before:?}");
        }
    }

    #[test]
    fn a_place_in_rows_that_are_not_loaded_holds_until_they_are() {
        let (memory, _) = watched();
        let mut shown = Shown::new(&memory, &[("a", 1000.0), ("b", 2000.0)]);
        shown.wheel(1500.0);
        shown.draw();
        let spot = read(&memory.spots()).remove(0);

        let memory = Memory::default();
        memory.take_up(spot, true);
        Shown::new(&memory, &[]).draw();
        let mut loaded = Shown::new(&memory, &[("a", 1000.0), ("b", 2000.0)]);
        assert_eq!(loaded.top(), 1100.0);
    }

    #[test]
    fn a_length_that_is_none_leaves_the_transcript_where_it_opens() {
        for broken in [
            Spot {
                top: -1.0,
                ..Spot::default()
            },
            Spot {
                height: 0.0,
                at_end: true,
                ..Spot::default()
            },
            Spot {
                height: 400.0,
                ..Spot::default()
            },
        ] {
            assert!(broken.reading().is_none());
        }
    }
}
