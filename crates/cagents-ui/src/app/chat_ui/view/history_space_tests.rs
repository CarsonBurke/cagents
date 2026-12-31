//! The space standing for history that isn't loaded is only ever on screen
//! until its page arrives: it asks for the page itself, however the reader
//! came to it, and says so when the page can't be read.

use super::super::test_support::said;
use super::super::tests::settle;
use super::tests::NativeReader;
use super::*;

/// How many items the daemon's window holds.
const WINDOW: usize = 128;

fn ran_command(n: usize) -> chat::Item {
    chat::Item {
        id: format!("i{n}"),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cargo test".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1000),
            output: "ok".into(),
        },
        started_at: Some(n as u64 * 1000),
        at: Some(n as u64 * 1000 + 500),
    }
}

/// A conversation read through a daemon's window, which moves as the store's
/// does.
struct Conversation {
    items: Vec<chat::Item>,
    start: usize,
    reader: NativeReader,
    /// How often the window was asked to move.
    asks: usize,
    /// Whether the daemon holds it where it is as messages arrive.
    held: bool,
}

impl Conversation {
    /// A conversation of long answers with work between them.
    fn tall() -> Self {
        Self::new(400, |n| {
            if n % 3 == 1 {
                said(
                    &format!("i{n}"),
                    chat::Role::Assistant,
                    format!("Answer {n}: {}", "ordinary text ".repeat(60)),
                )
            } else {
                ran_command(n)
            }
        })
    }

    /// A conversation whose finished work is folded away, one exchange every
    /// `every` items.
    fn folded(every: usize) -> Self {
        Self::new(600, |n| match n % every {
            0 => said(&format!("i{n}"), chat::Role::User, format!("Question {n}")),
            m if m == every - 1 => said(
                &format!("i{n}"),
                chat::Role::Assistant,
                format!("Answer {n}"),
            ),
            _ => ran_command(n),
        })
    }

    fn new(total: usize, item: impl Fn(usize) -> chat::Item) -> Self {
        let items: Vec<_> = (0..total).map(item).collect();
        let start = total - WINDOW;
        let mut conversation = Self {
            reader: NativeReader::new(&items[start..]),
            items,
            start,
            asks: 0,
            held: false,
        };
        conversation.show();
        conversation.pump();
        conversation
    }

    /// The provider added earlier items to the cache without moving this window.
    fn read_ahead(&mut self) {
        let mut older: Vec<_> = (0..100)
            .map(|n| chat::Item {
                id: format!("older{n}"),
                ..ran_command(n)
            })
            .collect();
        older.append(&mut self.items);
        self.items = older;
        self.start += 100;
        self.show();
    }

    /// Publishes the window as it is.
    fn show(&mut self) {
        let (start, end) = (self.start, self.start + WINDOW);
        let after = self.items.len() - end;
        let items: Vec<_> = (self.items[start..end].iter().cloned())
            .map(Arc::new)
            .collect();
        self.reader.publish(|snapshot| {
            snapshot.generation += 1;
            snapshot.items = items;
            snapshot.has_earlier = start > 0;
            snapshot.has_later = after > 0;
            snapshot.history = chat::HistoryExtent {
                before: start as u64,
                after: after as u64,
                unfetched: Some(0),
            };
        });
    }

    /// Carries out the window move on its way, if any, as the store does.
    fn answer(&mut self) -> bool {
        let runtime = self.reader.runtime();
        let Some(pending) = runtime.commands.in_flight() else {
            return false;
        };
        let (page, sought) = (pending.page, pending.sought());
        let last = self.items.len() - WINDOW;
        let before = self.start;
        self.held = page != Some(Page::Latest);
        if let Some(index) = sought {
            let index = index as usize;
            // The newest window stays as it is for an item it holds.
            if index >= last {
                self.start = last;
            } else {
                self.start = index.saturating_sub(WINDOW / 4);
            }
        }
        match page {
            Some(Page::Earlier) => self.start = self.start.saturating_sub(WINDOW / 2),
            Some(Page::Newer) => self.start = (self.start + WINDOW / 2).min(last),
            Some(Page::Latest) => self.start = last,
            None => {}
        }
        let start = std::mem::replace(&mut self.start, before);
        // The answer comes first, and what the agent says meanwhile next.
        let card = self.reader.target.card;
        settle(&mut self.reader.app, card, Ok(()));
        if start != before {
            self.show();
            self.start = start;
            self.asks += 1;
            self.show();
        }
        true
    }

    /// Draws a frame and has the app take what it says.
    fn step(&mut self) -> bool {
        self.reader.drain();
        let messages = self.reader.frame().redraw();
        self.take(messages)
    }

    fn take(&mut self, messages: Vec<Message>) -> bool {
        let mut said = false;
        for message in messages {
            if let Message::ChatUi(Action::Scrolled(..) | Action::HistoryViewportChanged(_)) =
                &message
            {
                said = true;
                drop(self.reader.app.update(message));
            }
        }
        said
    }

    /// Goes on until nothing is asked for any more.
    fn pump(&mut self) {
        for _ in 0..40 {
            let said = self.step();
            if !self.answer() && !said {
                return;
            }
        }
        panic!("the window never settles: {} moves", self.asks);
    }

    /// How much of the space before and after the window is on screen.
    fn space(&mut self) -> (f32, f32) {
        self.reader.drain();
        let reading = self.reader.frame().read();
        let unloaded = self.reader.runtime().unloaded_history();
        let height = reading.viewport.height;
        let content = reading.travel + height;
        (
            (unloaded.before - reading.top).clamp(0.0, height),
            (reading.top + height - (content - unloaded.after)).clamp(0.0, height),
        )
    }

    /// Puts the reader where the space before the window takes `shown` of
    /// their screen, as a key would.
    fn place(&mut self, shown: f32) {
        self.reader.drain();
        let before = self.reader.runtime().unloaded_history().before;
        let mut frame = self.reader.frame();
        let travel = frame.read().travel;
        frame.scroll_to(travel - (before - shown));
    }

    /// Closes the chat where the space before the window takes `shown` of
    /// the screen, and opens it there again.
    fn open_at(&mut self, shown: f32) {
        self.place(shown);
        drop(self.reader.frame().redraw());
        let snapshot = (*self.reader.runtime().snapshot).clone();
        self.reader.runtime_mut().set_visible(false).unwrap();
        self.reader.runtime_mut().cool();
        preparation::retirement_barrier();
        self.reader.runtime_mut().set_visible(true).unwrap();
        drop(self.reader.fresh_frame());
        self.reader.handle.replace_snapshot_for_test(snapshot);
        self.reader.runtime_mut().refresh();
        self.reader.drain();
    }

    /// The first rows on screen, and where each is.
    fn places(&self) -> Vec<(String, f32, f32)> {
        self.reader.runtime().scroll_memory.places(None)
    }

    /// Asserts that what was on screen as `before` is where it was.
    fn assert_kept(&self, before: &[(String, f32, f32)]) {
        assert!(!before.is_empty());
        let now = self.places();
        for (id, at, _) in before {
            let (_, found, _) = now
                .iter()
                .find(|(row, ..)| row == id)
                .unwrap_or_else(|| panic!("{id} left the screen: {now:?}"));
            assert!((found - at).abs() <= 1.0, "{id} moved from {at} to {found}");
        }
    }
}

/// A chat opens where it was read. Its reader makes no gesture, and what is
/// above them loads all the same.
#[test]
fn a_chat_reopened_beside_unloaded_history_loads_it() {
    let mut chat = Conversation::tall();
    chat.open_at(250.0);
    let messages = chat.reader.frame().redraw();
    let before = chat.places();
    let (above, _) = chat.space();
    assert!(above > 200.0, "the reader is back where they were: {above}");
    chat.take(messages);
    chat.pump();
    assert_eq!(chat.space(), (0.0, 0.0));
    chat.assert_kept(&before);
}

/// A page under a held thumb would move what the thumb maps to, so it waits
/// until the reader lets go, and comes then.
#[test]
fn letting_go_of_the_thumb_beside_unloaded_history_loads_it() {
    use iced::mouse::{Button, Cursor, Event as Mouse};
    let mut chat = Conversation::tall();
    let viewport = chat.reader.frame().read().viewport;
    let at = |y: f32| Cursor::Available(iced::Point::new(viewport.x + viewport.width - 5.0, y));
    let foot = viewport.y + viewport.height - 6.0;
    let messages = (chat.reader.frame()).update(
        iced::Event::Mouse(Mouse::ButtonPressed(Button::Left)),
        at(foot),
    );
    chat.take(messages);
    let mut y = foot;
    while chat.space().0 < 100.0 {
        y -= 0.1;
        assert!(y > viewport.y, "the thumb never reached the space");
        let position = at(y).position().unwrap();
        let messages = (chat.reader.frame())
            .update(iced::Event::Mouse(Mouse::CursorMoved { position }), at(y));
        chat.take(messages);
        chat.answer();
    }
    let (above, _) = chat.space();
    assert!(above < viewport.height / 2.0, "{above}");
    let start = chat.start;
    chat.pump();
    assert_eq!(chat.start, start, "nothing moves under the held thumb");
    let before = chat.places();
    let messages = (chat.reader.frame()).update(
        iced::Event::Mouse(Mouse::ButtonReleased(Button::Left)),
        at(y),
    );
    chat.take(messages);
    chat.pump();
    assert!(chat.start < start, "letting go asks for what is above");
    assert_eq!(chat.space(), (0.0, 0.0));
    chat.assert_kept(&before);
}

/// Folded away, a whole window can be shorter than the screen, and moving it
/// up takes rows off the foot of the screen. Nobody is served by loading the
/// two sides in turn, so the window comes to rest.
#[test]
fn a_window_too_short_for_the_screen_comes_to_rest() {
    for every in [6, 8, 10, 12, 16, 24, 32, 64] {
        let mut chat = Conversation::folded(every);
        assert_eq!(chat.asks, 0, "{every}: a chat opens on its newest messages");
        for shown in [40.0, 150.0, 300.0] {
            chat.place(shown);
            let asked = chat.asks;
            // Panics where it never rests.
            chat.pump();
            assert!(chat.asks - asked <= 1, "{every}: {}", chat.asks - asked);
            if every <= 16 {
                assert_eq!(chat.space(), (0.0, 0.0), "{every}: the rows cover it");
            }
        }
        // Amid the conversation there is space both ways.
        for shown in [-1.0, 40.0, 300.0] {
            chat.start = 300;
            chat.show();
            chat.reader.runtime_mut().history_space = Default::default();
            chat.place(shown);
            let asked = chat.asks;
            chat.pump();
            assert!(chat.asks - asked <= 1, "{every}: {}", chat.asks - asked);
            if every <= 16 {
                assert_eq!(chat.space(), (0.0, 0.0), "{every}: the rows cover it");
            }
        }
    }
}

impl Conversation {
    fn window(&self) -> (bool, Option<Page>) {
        let runtime = self.reader.runtime();
        let pending = runtime.commands.in_flight();
        let seeks = pending.is_some_and(|pending| pending.seeks());
        (seeks, pending.and_then(|pending| pending.page))
    }

    /// Whether the window is asked to move.
    fn asking(&self) -> bool {
        self.window() != (false, None)
    }

    /// What there is to know when an expectation fails.
    fn state(&mut self) -> String {
        let space = self.space();
        let runtime = self.reader.runtime();
        format!(
            "asks {:?}, space {space:?}, shows {:?}, failed {:?}, retries {}, paging {:?}, \
             taken {}, sought {:?}, asked {:?}",
            self.window(),
            runtime.parent_scroll().space_shown(),
            runtime.page_failure().map(|failure| failure.page),
            runtime.can_retry_history_seek(),
            runtime.paging(),
            runtime.window_taken(),
            runtime.sought,
            runtime.page_request,
        )
    }

    fn offers_retry(&self) -> bool {
        let runtime = self.reader.runtime();
        runtime.failed_history_seek().is_some() && runtime.can_retry_history_seek()
    }

    fn settle(&mut self, result: Result<(), String>) {
        let card = self.reader.target.card;
        settle(&mut self.reader.app, card, result);
    }

    fn act(&mut self, action: Action) {
        drop(self.reader.app.update(Message::ChatUi(action)));
    }

    /// The space's page has had its time to arrive.
    fn time_passes(&mut self) {
        if let Some(watch) = self.reader.runtime().history_space.watch() {
            self.act(Action::HistorySpaceDue(self.reader.target, watch));
        }
    }

    fn home(&mut self) {
        use crate::app::dialog_ui::tests::key_press;
        use iced::keyboard::key::Named;
        let task = self
            .reader
            .app
            .chat_scroll_key(&key_press(Named::Home))
            .unwrap();
        self.reader.frame().apply(task);
        self.step();
    }

    fn wheel(&mut self, y: f32) {
        let viewport = self.reader.frame().read().viewport;
        let messages = self.reader.frame().update(
            iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y },
            }),
            iced::mouse::Cursor::Available(viewport.center()),
        );
        self.take(messages);
    }
}

/// Rows too few for the screen leave space above them, and the reader still
/// gets to the conversation's start, and back, by scrolling.
#[test]
fn a_window_too_short_for_the_screen_is_scrolled_through() {
    for every in [24, 32, 64] {
        let mut chat = Conversation::folded(every);
        let last = chat.start;
        for (way, end) in [(120.0, 0), (-120.0, last)] {
            let mut notches = 0;
            let mut still = 0;
            while chat.start != end {
                let start = chat.start;
                chat.wheel(way);
                chat.pump();
                notches += 1;
                still = if chat.start == start { still + 1 } else { 0 };
                assert!(
                    still <= 100,
                    "{every}: stuck at {start} after {notches} notches, showing {:?}",
                    chat.space()
                );
                assert!(notches <= 2000, "{every}: still at {}", chat.start);
            }
        }
    }
}

/// At the newest messages nothing is on its way to fill the space above rows
/// too few for the screen, so it isn't outlined. Every way up still loads
/// what is there.
#[test]
fn newest_messages_too_short_for_the_screen_lead_up_to_earlier_ones() {
    use crate::app::dialog_ui::tests::key_press;
    use iced::keyboard::key::Named;
    for key in [None, Some(Named::PageUp), Some(Named::Home)] {
        let mut chat = Conversation::folded(64);
        assert!(chat.space().0 > 200.0, "{:?}", chat.space());
        assert!(chat.reader.runtime().parent_scroll().at_newest());
        let newest = chat.start;
        for _ in 0..20 {
            if chat.start < newest {
                break;
            }
            match key {
                None => chat.wheel(60.0),
                Some(key) => {
                    let task = chat.reader.app.chat_scroll_key(&key_press(key)).unwrap();
                    chat.reader.frame().apply(task);
                }
            }
            chat.pump();
        }
        assert!(chat.start < newest, "{key:?} loads what is above");
        assert!(!chat.reader.runtime().parent_scroll().at_newest());
        if key == Some(Named::Home) {
            assert_eq!(chat.start, 0);
        }
    }
}

/// The two ends of a window, and how far down from the top of its space the
/// reader is put to see `shown` of it.
const ENDS: [Page; 2] = [Page::Earlier, Page::Newer];

/// Some of the space beside loaded rows, and nothing but space.
const SHOWN: [f32; 2] = [250.0, 2_000.0];

impl Conversation {
    /// Opens a chat amid its history with `shown` of the space at `end` on
    /// screen.
    fn beside(end: Page, shown: f32) -> Self {
        let mut chat = Self::tall();
        // One who left the newest messages isn't brought back to them.
        chat.place(-900.0);
        chat.pump();
        chat.start = 128;
        chat.show();
        chat.place(-900.0);
        chat.pump();
        let unloaded = chat.reader.runtime().unloaded_history();
        assert!(unloaded.before > 0.0 && unloaded.after > 0.0);
        // Where the window rests now is where the test begins.
        chat.reader.runtime_mut().history_space = Default::default();
        chat.look_at(end, shown);
        chat
    }

    fn look_at(&mut self, end: Page, shown: f32) {
        match end {
            Page::Earlier => self.place(shown),
            Page::Newer | Page::Latest => {
                self.reader.drain();
                let after = self.reader.runtime().unloaded_history().after;
                self.reader.frame().scroll_to(after - shown);
            }
        }
        self.step();
    }

    fn shown(&mut self, end: Page) -> f32 {
        let (above, below) = self.space();
        match end {
            Page::Earlier => above,
            Page::Newer | Page::Latest => below,
        }
    }
}

/// The page is in this computer's own copy of the chat, and reading it can
/// fail all the same. It is asked for once more, and then the reader is told
/// and can try again.
#[test]
fn a_page_that_cannot_be_read_offers_a_retry() {
    for (end, shown) in ENDS
        .into_iter()
        .flat_map(|end| SHOWN.map(|shown| (end, shown)))
    {
        let mut chat = Conversation::beside(end, shown);
        for _ in 0..2 {
            assert!(chat.asking(), "{end:?} {shown}");
            assert!(!chat.offers_retry());
            chat.settle(Err("disk I/O error".into()));
            chat.step();
        }
        for _ in 0..3 {
            assert!(
                !chat.asking(),
                "{end:?} {shown} is asked for on and on: {}",
                chat.state()
            );
            assert!(chat.offers_retry());
            chat.time_passes();
            chat.step();
        }
        // It is said once, in the space.
        let runtime = chat.reader.runtime();
        assert_eq!(runtime.error, None);
        assert!(runtime.history_notice_for(end).is_some());
        // Among the loaded rows there is nothing to retry.
        chat.look_at(end, -400.0);
        assert!(!chat.offers_retry(), "{end:?} {shown}: {}", chat.state());
        chat.look_at(end, shown);
        assert!(
            !chat.asking() && chat.offers_retry(),
            "{end:?} {shown}: {}",
            chat.state()
        );
        chat.press_notice();
        assert!(!chat.offers_retry());
        assert!(chat.asking());
        chat.pump();
        assert_eq!(chat.shown(end), 0.0);
        assert!(chat.reader.runtime().page_failure().is_none());
    }
}

/// A daemon can take the request and no page come of it, as when another
/// window moves the one they share.
#[test]
fn a_page_that_never_arrives_offers_a_retry() {
    for (end, shown) in ENDS
        .into_iter()
        .flat_map(|end| SHOWN.map(|shown| (end, shown)))
    {
        let mut chat = Conversation::beside(end, shown);
        for _ in 0..2 {
            assert!(chat.asking(), "{end:?} {shown}");
            chat.settle(Ok(()));
            chat.step();
            assert!(
                !chat.asking() && !chat.offers_retry(),
                "{end:?} {shown} may still arrive: {:?}",
                chat.window()
            );
            chat.time_passes();
        }
        for _ in 0..3 {
            assert!(
                !chat.asking() && chat.offers_retry(),
                "{end:?} {shown}: {}",
                chat.state()
            );
            chat.time_passes();
            chat.step();
        }
        chat.press_notice();
        chat.pump();
        assert_eq!(chat.shown(end), 0.0);
    }
}

/// Home holds the reader at the start as pages come in. That hold must not
/// keep asking for the same missing page, cached or still with the provider.
#[test]
fn home_stops_after_two_lost_pages() {
    for provider in [false, true] {
        let mut chat = Conversation::tall();
        if provider {
            chat.reader.publish(|snapshot| {
                snapshot.generation += 1;
                snapshot.history.unfetched = Some(snapshot.history.before);
                snapshot.history.before = 0;
            });
            chat.pump();
        }
        chat.home();
        for _ in 0..2 {
            assert!(chat.asking(), "{provider}: {}", chat.state());
            chat.settle(Ok(()));
            chat.step();
            assert!(!chat.asking(), "{provider}: {}", chat.state());
            chat.time_passes();
        }
        chat.step();
        assert!(
            !chat.asking() && chat.offers_retry(),
            "{provider}: {}",
            chat.state()
        );
        chat.press_notice();
        assert!(chat.asking());
        chat.pump();
        assert_eq!(chat.start, 0);
    }
}

/// A short window has no automatic fill. Losing the page the wheel or
/// Retry asked for must still leave a way to read on.
#[test]
fn a_short_window_watches_the_page_the_reader_asked_for() {
    for end in ENDS {
        let mut chat = Conversation::folded(64);
        chat.start -= WINDOW;
        chat.show();
        chat.reader.runtime_mut().history_space = Default::default();
        let height = chat.reader.frame().read().viewport.height;
        chat.look_at(end, height * 0.5);
        let scroll = chat.reader.runtime().parent_scroll();
        assert!(scroll.loaded() < height && scroll.shows_space(end));
        chat.time_passes();
        assert!(!chat.asking() && !chat.offers_retry(), "{}", chat.state());
        chat.wheel(if end == Page::Earlier { 48.0 } else { -48.0 });
        for attempt in 0..2 {
            assert!(chat.asking(), "{end:?} {attempt}: {}", chat.state());
            assert_eq!(chat.reader.runtime().parent_scroll().unfilled(), None);
            if attempt == 0 {
                // The answer can come while a newer layout is still due.
                chat.items.push(ran_command(chat.items.len()));
                chat.show();
            }
            chat.settle(Ok(()));
            chat.step();
            assert!(!chat.offers_retry());
            if attempt == 1 {
                // Even new cached history is no answer to Retry until
                // its rows actually enter the window.
                chat.read_ahead();
                chat.step();
            }
            chat.time_passes();
            chat.step();
            assert!(
                chat.offers_retry() && !chat.asking(),
                "{end:?} {attempt}: {}",
                chat.state()
            );
            assert_eq!(chat.reader.runtime().page_failure().unwrap().page, end);
            chat.press_notice();
        }
        let start = chat.start;
        chat.pump();
        assert!(!chat.offers_retry() && !chat.asking(), "{}", chat.state());
        assert!(if end == Page::Earlier {
            chat.start < start
        } else {
            chat.start > start
        });
        // The two lost requests do not make another window's next move ours.
        chat.start = 0;
        chat.show();
        assert!(chat.reader.runtime().window_taken(), "{}", chat.state());
    }
}

/// Streaming at the live end slides the oldest item out of the window. That
/// does not answer a short chat's request for earlier history.
#[test]
fn a_live_window_slide_does_not_clear_a_short_chats_earlier_page_watch() {
    let mut chat = Conversation::folded(64);
    let height = chat.reader.frame().read().viewport.height;
    chat.look_at(Page::Earlier, height * 0.5);
    let scroll = chat.reader.runtime().parent_scroll();
    assert!(scroll.loaded() < height && scroll.shows_space(Page::Earlier));
    // Leaving the live end first sends a hold-window seek (not a page load);
    // settle it so the wheel gesture actually requests Page::Earlier.
    if chat.asking() {
        chat.settle(Ok(()));
    }
    chat.wheel(48.0);
    assert!(chat.asking(), "{}", chat.state());
    assert_eq!(
        chat.reader.runtime().history_space.requested(),
        Some(Page::Earlier),
        "{}",
        chat.state()
    );
    // A new message slides the live window forward while the earlier request is in flight.
    chat.items.push(ran_command(chat.items.len()));
    chat.start += 1;
    chat.show();
    chat.settle(Ok(()));
    assert!(!chat.asking(), "{}", chat.state());
    chat.step();
    assert!(
        chat.reader.runtime().history_space.watch().is_some(),
        "live slide must not clear requested page watch: {}",
        chat.state()
    );
    chat.time_passes();
    chat.step();
    assert!(chat.offers_retry() && !chat.asking(), "{}", chat.state());
    assert_eq!(
        chat.reader.runtime().page_failure().unwrap().page,
        Page::Earlier
    );
}

/// A short chat that was hidden while its page request settled (including after
/// presentation eviction and same-generation rehydration) restarts its watch
/// when shown again.
#[test]
fn a_hidden_short_chat_restarts_its_page_watch_when_shown_again() {
    for evicted in [false, true] {
        let mut chat = Conversation::folded(64);
        chat.start -= WINDOW;
        chat.show();
        chat.reader.runtime_mut().history_space = Default::default();
        let height = chat.reader.frame().read().viewport.height;
        chat.look_at(Page::Earlier, height * 0.5);
        assert!(!chat.asking(), "{evicted}: {}", chat.state());
        chat.wheel(48.0);
        assert!(chat.asking(), "{evicted}: {}", chat.state());
        chat.reader.runtime_mut().set_visible(false).unwrap();
        if evicted {
            chat.reader.runtime_mut().release_transcript_presentation();
        }
        chat.settle(Ok(()));
        assert!(!chat.asking(), "{evicted}: {}", chat.state());
        assert!(
            chat.reader.runtime().history_space.watch().is_none(),
            "hidden chat must not start watch"
        );
        if evicted {
            // Rehydrating the same unchanged window must not clear the request.
            let mut rehydrated = (*chat.reader.runtime().snapshot).clone();
            rehydrated.items = chat.items[chat.start..chat.start + WINDOW]
                .iter()
                .cloned()
                .map(Arc::new)
                .collect();
            chat.reader
                .runtime_mut()
                .observe_requested_page(&rehydrated);
        }
        chat.reader.runtime_mut().set_visible(true).unwrap();
        if evicted {
            chat.show();
        }
        let messages = chat.reader.frame().redraw();
        chat.take(messages);
        chat.step();
        assert!(
            chat.reader.runtime().history_space.watch().is_some(),
            "shown short chat must restart page watch ({evicted}): {}",
            chat.state()
        );
        chat.time_passes();
        chat.step();
        assert!(
            chat.offers_retry() && !chat.asking(),
            "{evicted}: {}",
            chat.state()
        );
    }
}

#[test]
fn a_joined_answer_still_ends_at_its_last_part() {
    let answer = "a".repeat(chat::TRANSCRIPT_PART_BYTES + 10);
    let mut chat = Conversation::folded(64);
    chat.reader.publish(|snapshot| {
        snapshot.generation += 1;
        snapshot.items = logical_prose::parts("answer", &answer, 0..2);
        snapshot.has_later = true;
        snapshot.history.after = 10;
    });
    assert_eq!(chat.reader.runtime().snapshot.items.len(), 1);
    chat.reader
        .runtime_mut()
        .window_asked(Some(Page::Newer), None);
    chat.reader.publish(|snapshot| {
        snapshot.generation += 1;
        snapshot.items.insert(0, Arc::new(ran_command(0)));
        snapshot.history.before -= 1;
    });
    assert_eq!(
        chat.reader.runtime().history_space.requested(),
        Some(Page::Newer)
    );
    chat.reader.publish(|snapshot| {
        snapshot.generation += 1;
        snapshot.items.push(Arc::new(ran_command(1)));
        snapshot.history.after -= 1;
    });
    assert_eq!(chat.reader.runtime().history_space.requested(), None);
}

#[test]
fn a_late_page_cannot_satisfy_a_seek_farther_back() {
    let mut chat = Conversation::folded(64);
    let far = (chat.start - 90) as u64;
    let near = (chat.start - 20) as u64;
    let runtime = chat.reader.runtime_mut();
    runtime.window_asked(None, Some(near));
    runtime.window_asked(None, Some(far));
    runtime.sought = Some(far);
    chat.start -= 52;
    chat.show();
    assert_eq!(
        chat.reader.runtime().history_space.requested(),
        Some(Page::Earlier)
    );
    chat.start -= 70;
    chat.show();
    assert_eq!(chat.reader.runtime().history_space.requested(), None);
}

/// A timer can wake just after a new connection has accepted a request for
/// the same page, or the reader went further in the same direction.
#[test]
fn a_new_request_gets_its_whole_wait() {
    for reconnect in [false, true] {
        let mut chat = Conversation::beside(Page::Earlier, 250.0);
        let target = chat.reader.target;
        chat.settle(Ok(()));
        let old = chat.reader.runtime().history_space.watch().unwrap();
        if reconnect {
            chat.reader.runtime_mut().forget_history_requests();
            chat.act(Action::HistoryViewportChanged(target));
        } else {
            chat.home();
        }
        chat.settle(Ok(()));
        chat.act(Action::HistorySpaceDue(target, old));
        assert!(!chat.asking() && !chat.offers_retry(), "{}", chat.state());
        chat.time_passes();
        assert!(chat.asking());
        chat.pump();
        assert_eq!(chat.space(), (0.0, 0.0));
    }
}

/// What failed was this window's page, so another window has nothing to say
/// of it. Messages arriving at the conversation's end make no other window.
#[test]
fn a_failure_goes_with_its_end_of_the_window() {
    for end in ENDS {
        let mut chat = Conversation::beside(end, 250.0);
        for _ in 0..2 {
            chat.settle(Err("disk I/O error".into()));
            chat.step();
        }
        assert!(chat.offers_retry(), "{end:?}");
        let next = chat.items.len();
        chat.items.push(ran_command(next));
        chat.show();
        chat.step();
        assert!(
            !chat.asking() && chat.offers_retry(),
            "{end:?}: {}",
            chat.state()
        );
        match end {
            Page::Earlier => chat.start -= 32,
            Page::Newer | Page::Latest => chat.start += 32,
        }
        chat.show();
        assert!(chat.reader.runtime().page_failure().is_none(), "{end:?}");
    }
}

/// An error the person hasn't read isn't theirs to lose to a page nobody
/// asked for.
#[test]
fn loading_by_itself_leaves_an_unread_error() {
    let mut chat = Conversation::beside(Page::Earlier, -900.0);
    chat.reader.runtime_mut().error = Some("the model is overloaded".into());
    chat.look_at(Page::Earlier, 250.0);
    assert!(chat.asking());
    assert_eq!(
        chat.reader.runtime().error.as_deref(),
        Some("the model is overloaded")
    );
}

/// A page leaves out rows on the far side of the window. Where the reader
/// sees those, loading would only trade one gap for another.
#[test]
fn a_page_never_takes_rows_that_are_on_screen() {
    for every in [6, 8, 10, 12, 16, 24, 32, 64] {
        for end in ENDS {
            for shown in [20.0, 150.0, 300.0] {
                let mut chat = Conversation::folded(every);
                chat.start = 300;
                chat.show();
                chat.reader.runtime_mut().history_space = Default::default();
                chat.look_at(end, shown);
                let before = chat.places();
                let start = chat.start;
                chat.pump();
                if chat.start != start && !before.is_empty() {
                    let now = chat.places();
                    for (id, ..) in &before {
                        assert!(
                            now.iter().any(|(row, ..)| row == id),
                            "{every} {end:?} {shown}: {id} left the screen"
                        );
                    }
                }
            }
        }
    }
}

/// The button can go up where the transcript doesn't hear of it. Loading
/// goes on with the next frame, or once the window or the chat is left.
#[test]
fn a_release_out_of_hearing_lets_loading_go_on() {
    use iced::mouse::{Button, Cursor, Event as Mouse};
    for way in 0..4 {
        let mut chat = Conversation::tall();
        chat.place(-900.0);
        chat.pump();
        let viewport = chat.reader.frame().read().viewport;
        let at = Cursor::Available(viewport.center());
        let press = iced::Event::Mouse(Mouse::ButtonPressed(Button::Left));
        let messages = chat.reader.frame().update(press, at);
        chat.take(messages);
        chat.place(250.0);
        chat.step();
        assert!(!chat.asking(), "{way}: {:?}", chat.window());
        match way {
            0 | 1 => {
                let event = if way == 0 {
                    iced::Event::Mouse(Mouse::CursorEntered)
                } else {
                    iced::Event::Window(iced::window::Event::Unfocused)
                };
                let messages = chat.reader.frame().update(event, at);
                chat.take(messages);
            }
            // A menu takes it.
            2 => crate::input_trace::InputTrace::default()
                .record(&iced::Event::Mouse(Mouse::ButtonReleased(Button::Left))),
            _ => {
                chat.reader.runtime_mut().set_visible(false).unwrap();
                chat.reader.runtime_mut().set_visible(true).unwrap();
                chat.show();
            }
        }
        chat.pump();
        assert_eq!(chat.space(), (0.0, 0.0), "{way}");
    }
}

/// A wheel asks for the page ahead once. When that page is lost, further
/// notches the same way ask nothing, and the space they come to does.
#[test]
fn a_page_lost_ahead_of_the_wheel_is_asked_for_again() {
    let mut chat = Conversation::tall();
    chat.open_at(-900.0);
    chat.step();
    let mut lost = 0;
    let mut before = Vec::new();
    for _ in 0..40 {
        chat.wheel(60.0);
        before = chat.places();
        if chat.space().0 > 0.0 {
            break;
        }
        if chat.asking() {
            lost += 1;
            chat.settle(Err("disk I/O error".into()));
        }
    }
    assert!(
        (1..=3).contains(&lost),
        "notches the same way ask once: {lost}"
    );
    assert!(chat.space().0 > 0.0);
    assert!(chat.asking(), "the space on screen asks for its page");
    chat.pump();
    assert_eq!(chat.space(), (0.0, 0.0));
    chat.assert_kept(&before);
}

/// Nobody sees the space in a chat out of sight, so nothing is read for it.
#[test]
fn a_hidden_chat_asks_for_nothing() {
    let mut chat = Conversation::tall();
    chat.open_at(250.0);
    let target = chat.reader.target;
    let messages = chat.reader.frame().redraw();
    chat.reader.runtime_mut().set_visible(false).unwrap();
    chat.take(messages);
    chat.act(Action::HistoryViewportChanged(target));
    assert!(!chat.asking());
    chat.time_passes();
    assert!(!chat.asking() && !chat.offers_retry());
}

/// Reading on through a screen that shows space above tells the app once,
/// not for each frame.
#[test]
fn space_on_screen_is_told_once() {
    let mut chat = Conversation::tall();
    chat.open_at(200.0);
    let messages = chat.reader.frame().redraw();
    let told = messages
        .iter()
        .filter(|message| matches!(message, Message::ChatUi(Action::HistoryViewportChanged(_))))
        .count();
    assert_eq!(told, 1);
    chat.wheel(10.0);
    for _ in 0..4 {
        let viewport = chat.reader.frame().read().viewport;
        let messages = chat.reader.frame().update(
            iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: 10.0 },
            }),
            iced::mouse::Cursor::Available(viewport.center()),
        );
        assert!(!chat.take(messages));
    }
}

/// Where the control named by `id` is.
struct Bounds {
    id: widget::Id,
    found: Option<iced::Rectangle>,
}

impl iced::advanced::widget::Operation for Bounds {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        if id == Some(&self.id) {
            self.found = Some(bounds);
        }
    }
}

impl Conversation {
    /// Where the button in the space is on screen.
    fn notice_button(&mut self) -> Option<iced::Point> {
        self.reader.drain();
        let mut bounds = Bounds {
            id: card_control_id(self.reader.target.card, "retry-history"),
            found: None,
        };
        let mut frame = self.reader.frame();
        let reading = frame.read();
        frame.operate(&mut bounds);
        // It is told where it is in the whole transcript.
        let mut at = bounds.found?.center();
        at.y -= reading.top;
        reading.viewport.contains(at).then_some(at)
    }

    /// Presses the button in the space.
    fn press_notice(&mut self) {
        use iced::mouse::{Button, Cursor, Event as Mouse};
        let at = self.notice_button().expect("the space has a button");
        let mut frame = self.reader.frame();
        let mut pressed = Vec::new();
        for event in [
            Mouse::ButtonPressed(Button::Left),
            Mouse::ButtonReleased(Button::Left),
        ] {
            pressed.extend(frame.update(iced::Event::Mouse(event), Cursor::Available(at)));
        }
        drop(frame);
        let target = self.reader.target;
        let mut retries = 0;
        for message in pressed {
            if matches!(&message, Message::ChatUi(Action::RetryHistory(of)) if *of == target) {
                retries += 1;
            }
            drop(self.reader.app.update(message));
        }
        assert_eq!(retries, 1);
    }

    /// Shows the window as `other`, on another desktop, has moved it.
    fn follow(&mut self, other: &Self) {
        self.start = other.start;
        self.items.clone_from(&other.items);
        self.show();
        self.step();
    }

    /// The agent says something more.
    fn says_more(&mut self) {
        let n = self.items.len();
        self.items.push(said(
            &format!("i{n}"),
            chat::Role::Assistant,
            format!("Answer {n}: {}", "ordinary text ".repeat(20)),
        ));
    }

    /// The window is `other`'s, and this reader is told so and leaves it.
    fn assert_left_alone(&mut self, end: Page) {
        for _ in 0..3 {
            assert!(self.shown(end) > 0.0, "{}", self.state());
            assert!(!self.asking(), "{}", self.state());
            assert_eq!(
                self.reader.runtime().history_notice_for(end),
                Some(HistoryNotice::Taken { returns: true }),
                "{}",
                self.state()
            );
            self.time_passes();
            self.step();
        }
    }
}

/// How a reader who was away takes the window back.
#[derive(Clone, Copy, Debug)]
enum Comes {
    Presses,
    Wheels(f32),
}

const COMES: [Comes; 3] = [Comes::Presses, Comes::Wheels(60.0), Comes::Wheels(-60.0)];

impl Conversation {
    fn come(&mut self, how: Comes) {
        match how {
            Comes::Presses => self.press_notice(),
            Comes::Wheels(y) => self.wheel(y),
        }
    }
}

/// Every desktop that shows a chat has the one window. A reader who scrolls
/// back on one computer isn't sent to the newest messages by another where
/// nobody is, and that one catches up once somebody is.
#[test]
fn a_desktop_left_at_the_newest_messages_leaves_the_window_to_another() {
    for how in COMES {
        let mut reads = Conversation::tall();
        let mut left = Conversation::tall();
        let newest = left.start;
        for _ in 0..4 {
            let start = reads.start;
            reads.place(250.0);
            reads.pump();
            assert!(reads.start < start);
            left.follow(&reads);
        }
        left.assert_left_alone(Page::Newer);
        // The agent goes on meanwhile.
        for _ in 0..3 {
            let next = reads.items.len();
            reads.items.push(ran_command(next));
            reads.show();
            reads.pump();
            left.follow(&reads);
        }
        left.assert_left_alone(Page::Newer);

        left.come(how);
        assert!(left.asking(), "{how:?}: {}", left.state());
        left.pump();
        assert!(left.start >= newest, "{how:?}: {}", left.start);
        assert_eq!(left.space(), (0.0, 0.0), "{how:?}");

        // Now it is the other's turn to be left where they were.
        reads.follow(&left);
        reads.assert_left_alone(Page::Earlier);
        reads.come(how);
        assert!(reads.asking(), "{how:?}: {}", reads.state());
        reads.pump();
        assert_eq!(reads.space(), (0.0, 0.0), "{how:?}");
    }
}

/// Without knowing that somebody else moved it, the app would ask.
#[test]
fn a_window_nobody_took_is_filled() {
    let mut reads = Conversation::tall();
    let mut left = Conversation::tall();
    reads.place(250.0);
    reads.pump();
    left.follow(&reads);
    left.assert_left_alone(Page::Newer);
    left.reader.runtime_mut().history_space = Default::default();
    left.act(Action::HistoryViewportChanged(left.reader.target));
    assert!(left.asking());
}

/// Once the other reader is back, there is nothing to say, and what the
/// person does here later loads as ever.
#[test]
fn a_window_that_comes_back_is_followed_again() {
    let mut reads = Conversation::tall();
    let mut left = Conversation::tall();
    let newest = reads.start;
    reads.place(250.0);
    reads.pump();
    assert!(reads.start < newest);
    left.follow(&reads);
    left.assert_left_alone(Page::Newer);
    // It goes on without them, and the other reader goes to its end.
    for _ in 0..3 {
        reads.says_more();
        left.follow(&reads);
    }
    reads.start = reads.items.len() - WINDOW;
    left.follow(&reads);
    left.pump();
    assert_eq!(left.space(), (0.0, 0.0));
    assert!(!left.reader.runtime().window_taken());
    for _ in 0..WINDOW + 4 {
        left.says_more();
        left.start += 1;
        left.show();
        left.pump();
        assert!(left.reader.runtime().parent_scroll().at_newest());
    }
    assert_eq!((left.asks, left.space()), (0, (0.0, 0.0)));
    let newest = left.start;
    left.place(250.0);
    left.pump();
    assert!(left.start < newest);
    assert_eq!(left.space(), (0.0, 0.0));
}

/// Another reader who stays off the newest messages holds the window there,
/// so what arrives comes after it. The app at the end leaves that be.
#[test]
fn a_window_another_reader_holds_is_left_held() {
    let mut left = Conversation::tall();
    for _ in 0..3 {
        let next = left.items.len();
        left.items.push(ran_command(next));
        left.show();
        left.step();
    }
    left.assert_left_alone(Page::Newer);
    left.press_notice();
    left.pump();
    assert_eq!(left.start + WINDOW, left.items.len());
    assert_eq!(left.space(), (0.0, 0.0));
}

/// Messages that arrive push the oldest out of a window nobody holds.
#[test]
fn a_window_that_follows_the_newest_messages_is_nobody_elses() {
    let mut chat = Conversation::tall();
    for _ in 0..WINDOW + 4 {
        let next = chat.items.len();
        chat.items.push(ran_command(next));
        chat.start += 1;
        chat.show();
        chat.pump();
        assert!(!chat.reader.runtime().window_taken());
    }
    assert_eq!(chat.asks, 0);
}

/// Nothing kept some messages of a chat that ended or was paused. Nobody
/// scrolled, and asking again can't help, so the space says it once and
/// quietly, and asks again when the chat runs.
#[test]
fn messages_nothing_kept_are_said_to_be_missing_until_the_chat_runs() {
    for (refusal, paused) in [
        (chat::failure::HISTORY_NOT_KEPT, false),
        (chat::failure::HISTORY_NOT_KEPT_PAUSED, true),
        // What the helper of an agent that died answers.
        (chat::failure::delivery::CLOSING_INPUT, false),
        (chat::failure::HISTORY_NOT_SAVED, true),
    ] {
        for (end, shown) in ENDS
            .into_iter()
            .flat_map(|end| SHOWN.map(|shown| (end, shown)))
        {
            let mut chat = Conversation::beside(end, shown);
            chat.reader.publish(|snapshot| {
                snapshot.generation += 1;
                snapshot.exited = true;
                snapshot.provider_parked = paused;
            });
            chat.step();
            assert!(chat.asking(), "{end:?} {shown}: {}", chat.state());
            chat.settle(Err(refusal.into()));
            for y in [0.0, 60.0, -60.0] {
                chat.step();
                chat.time_passes();
                chat.wheel(y);
                chat.look_at(end, shown);
                assert!(!chat.asking(), "{end:?} {shown}: {}", chat.state());
                let runtime = chat.reader.runtime();
                assert_eq!(
                    runtime.history_notice_for(end),
                    Some(HistoryNotice::NotKept {
                        gone: refusal == chat::failure::HISTORY_NOT_SAVED
                    })
                );
                assert_eq!(runtime.error, None);
                assert_eq!(runtime.composer_note(), None);
            }
            assert_eq!(chat.notice_button(), None, "{end:?} {shown}");

            chat.reader.publish(|snapshot| {
                snapshot.generation += 1;
                snapshot.exited = false;
                snapshot.provider_parked = false;
            });
            // As what the daemon publishes has the app do.
            drop(
                chat.reader
                    .app
                    .resume_history_navigation(chat.reader.target),
            );
            chat.pump();
            assert_eq!(chat.shown(end), 0.0, "{end:?} {shown}: {}", chat.state());
        }
    }
}

/// The daemon says that it moved the window before the window arrives, and
/// what the agent says can arrive in between. That is still the page this app
/// asked for, and the next one nobody asked for here is another reader's.
#[test]
fn a_page_this_reader_asked_for_is_not_another_readers() {
    for command in [
        Command::LoadEarlier,
        Command::LoadLater,
        Command::Refresh,
        Command::Seek { index: 127 },
    ] {
        let mut chat = Conversation::beside(Page::Earlier, -900.0);
        chat.show();
        let target = chat.reader.target;
        drop(chat.reader.app.chat_send(target, command.clone(), false));
        let start = chat.start;
        assert!(chat.answer(), "{command:?}");
        assert_ne!(chat.start, start, "{command:?}");
        assert!(!chat.reader.runtime().window_taken(), "{command:?}");
        chat.pump();
        chat.start = if chat.start > 200 { 0 } else { 250 };
        chat.show();
        assert!(
            chat.reader.runtime().window_taken(),
            "{command:?}: {}",
            chat.state()
        );
    }
}

/// One who scrolls off the newest messages has the window held there. What
/// arrived just before pushes it on, and is shown after the daemon answered.
#[test]
fn messages_that_arrive_as_a_reader_leaves_the_end_are_not_another_reader() {
    let mut chat = Conversation::tall();
    chat.wheel(300.0);
    let (seeks, _) = chat.window();
    assert!(seeks, "{}", chat.state());
    chat.settle(Ok(()));
    for _ in 0..3 {
        chat.says_more();
    }
    chat.start += 2;
    chat.show();
    assert!(!chat.reader.runtime().window_taken(), "{}", chat.state());
    chat.pump();
    chat.start = 0;
    chat.show();
    assert!(chat.reader.runtime().window_taken(), "{}", chat.state());
}

impl Conversation {
    /// Asks for the page before the window, amid the conversation, by an app
    /// that asked for nothing else since it connected.
    fn asking_for_earlier() -> Self {
        let mut chat = Self::beside(Page::Earlier, -900.0);
        chat.show();
        let target = chat.reader.target;
        drop((chat.reader.app).chat_send(target, Command::LoadEarlier, false));
        chat
    }
}

/// The daemon reads the provider's older messages ahead by itself. They come
/// before the window, which stays where it is.
#[test]
fn older_messages_read_ahead_are_not_the_page_asked_for() {
    let mut chat = Conversation::asking_for_earlier();
    chat.settle(Ok(()));
    chat.read_ahead();
    chat.start -= WINDOW / 2;
    chat.show();
    assert!(!chat.reader.runtime().window_taken(), "{}", chat.state());
    chat.start = chat.items.len() - WINDOW;
    chat.show();
    assert!(chat.reader.runtime().window_taken(), "{}", chat.state());
}

/// A page can come while its chat is hidden, and is first seen as the reader
/// returns, however long that takes.
#[test]
fn a_page_that_came_while_the_chat_was_hidden_is_this_readers() {
    let mut chat = Conversation::asking_for_earlier();
    chat.settle(Ok(()));
    chat.reader.runtime_mut().set_visible(false).unwrap();
    chat.start -= WINDOW / 2;
    chat.show();
    chat.reader.runtime_mut().history_space.pass_due();
    chat.reader.runtime_mut().set_visible(true).unwrap();
    let runtime = chat.reader.runtime();
    assert_eq!(runtime.snapshot.history.before, chat.start as u64);
    assert!(!runtime.window_taken(), "{}", chat.state());
}

/// A page that was refused never comes, so what moves the window next is
/// another reader.
#[test]
fn a_page_that_was_refused_is_not_waited_for() {
    let mut chat = Conversation::asking_for_earlier();
    chat.settle(Err("The transcript could not be read".into()));
    assert!(!chat.asking(), "{}", chat.state());
    chat.start = chat.items.len() - WINDOW;
    chat.show();
    assert!(chat.reader.runtime().window_taken(), "{}", chat.state());
}

/// The daemon can have carried out a request whose answer was lost, so its
/// window is still waited for.
#[test]
fn a_page_that_was_never_confirmed_is_still_waited_for() {
    let mut chat = Conversation::asking_for_earlier();
    chat.settle(Err(chat::failure::COMMAND_UNACKNOWLEDGED.into()));
    chat.start -= WINDOW / 2;
    chat.show();
    assert!(!chat.reader.runtime().window_taken(), "{}", chat.state());
}

/// A request that had its time before its chat was hidden isn't waited for
/// again when the chat is back.
#[test]
fn a_page_overdue_as_its_chat_is_hidden_is_not_waited_for_again() {
    let mut chat = Conversation::asking_for_earlier();
    chat.settle(Ok(()));
    chat.reader.runtime_mut().history_space.pass_due();
    chat.reader.runtime_mut().set_visible(false).unwrap();
    chat.start = chat.items.len() - WINDOW;
    chat.show();
    chat.reader.runtime_mut().set_visible(true).unwrap();
    assert!(chat.reader.runtime().window_taken(), "{}", chat.state());
}

/// A pane keeps what it drew while another channel is on screen. What became
/// of its page meanwhile is seen to once it is back, though the space on
/// screen is the one it told of before.
#[test]
fn space_left_on_screen_is_loaded_once_its_channel_is_back() {
    for end in ENDS {
        for shown in SHOWN {
            let mut chat = Conversation::beside(end, shown);
            chat.step();
            assert!(chat.asking(), "{end:?} {shown}: {}", chat.state());
            chat.reader.runtime_mut().set_visible(false).unwrap();
            chat.settle(Err("The transcript could not be read".into()));
            assert!(!chat.asking(), "{end:?} {shown}: {}", chat.state());
            chat.reader.runtime_mut().set_visible(true).unwrap();
            // What a returning pane says to this is dropped.
            chat.reader.drain();
            drop(chat.reader.frame().update(
                iced::Event::Mouse(iced::mouse::Event::CursorLeft),
                iced::mouse::Cursor::Unavailable,
            ));
            chat.step();
            assert!(chat.asking(), "{end:?} {shown}: {}", chat.state());
            chat.pump();
            assert_eq!(chat.shown(end), 0.0, "{end:?} {shown}: {}", chat.state());
        }
    }
}

/// A page from another connection, or from the saved conversation, stands
/// where that one has its window. No reader moved it there.
#[test]
fn the_window_of_another_connection_is_nobody_elses() {
    let mut chat = Conversation::beside(Page::Earlier, -900.0);
    chat.show();
    chat.reader.runtime_mut().forget_history_requests();
    chat.start = chat.items.len() - WINDOW;
    chat.show();
    assert!(!chat.reader.runtime().window_taken(), "{}", chat.state());
}

/// Rows of folded work leave space beside them again and again, and one who
/// reads through it alone, while the agent goes on, is never told of others.
#[test]
fn a_reader_alone_in_folded_work_is_never_told_of_others() {
    for every in [16, 32, 64] {
        let mut chat = Conversation::folded(every);
        for way in [120.0, -120.0] {
            for _ in 0..60 {
                chat.wheel(way);
                chat.says_more();
                if chat.start + WINDOW + 1 == chat.items.len() && !chat.held {
                    chat.start += 1;
                }
                chat.show();
                chat.pump();
                assert!(
                    !chat.reader.runtime().window_taken(),
                    "{every} {way}: {}",
                    chat.state()
                );
            }
        }
    }
}
