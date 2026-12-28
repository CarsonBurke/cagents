//! A CEF pane's address, back and forward history and scroll offset, kept
//! across the browsers the host opens for it.
//!
//! The host's browser for a pane starts on one page and knows nothing of the
//! history before it: CEF can't be given session history. So while the pane
//! has a browser, its history is the browser's framed by the entries it saved
//! ([`NavigationState`]), and stepping onto one the browser lacks loads it as
//! a new page. While it has none, as when hibernated, the saved history is all
//! there is, and the next browser opens on its current entry, scrolled where
//! the person left it.

use cagents_browser::{
    agent::web_origin,
    protocol::{self as wire, Scroll},
};
use url::Url;

use super::super::{
    BrowserRestoreState,
    history::{HistoryStep, NavigationState},
};

/// The address standing in for one the pane can't tell: cut before its site
/// was named, left out of a long list, or not an address at all. CEF's own
/// list keeps its place, so the entries after it keep their indices.
pub(super) fn unavailable() -> Url {
    Url::parse("about:blank").expect("about:blank is a valid URL")
}

/// The address the host reported as `text`. One it had to cut short is the
/// address among `held` it was cut from, as when the person opened it, or
/// else that of its site alone. `None` when `text` doesn't say for certain
/// which site that is.
pub(super) fn reported<'a>(text: &str, held: impl IntoIterator<Item = &'a Url>) -> Option<Url> {
    if !wire::clipped(text, wire::MAX_URL) {
        return Url::parse(text).ok();
    }
    let start = text.strip_suffix('…')?;
    let (scheme, rest) = start.split_once(':')?;
    // A name and password come before the host, and can be so long that it
    // was cut off. A `data:` address has no host.
    let past_host = rest
        .strip_prefix("//")
        .is_some_and(|rest| rest.contains(['/', '\\', '?', '#']));
    if !past_host && scheme != "data" {
        return None;
    }
    held.into_iter()
        .find(|url| url.as_str().len() > wire::MAX_URL && url.as_str().starts_with(start))
        .cloned()
        .or_else(|| Url::parse(&web_origin(start)?).ok())
}

/// What the host's browser is asked to do for a step through the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Step {
    Back,
    Forward,
    /// Load an entry the browser doesn't hold as a new page.
    Load(Url),
    /// Stop the load under way, which returns to the page still shown.
    Stop,
}

#[derive(Debug, Default)]
pub(super) struct PaneHistory {
    /// The history while the pane has a browser.
    live: Option<NavigationState>,
    /// The browser opened on a page with a saved offset, which its script
    /// is restoring: the first document keeps that offset.
    keep_scroll: bool,
    /// Where the page still shown was scrolled when the pane asked for
    /// another, until a new document replaces it.
    departed: Option<Scroll>,
}

impl PaneHistory {
    /// Starts the history of a new browser for the pane, returning the
    /// offset to scroll its first page to.
    pub(super) fn open(&mut self, restore: &mut BrowserRestoreState) -> Option<Scroll> {
        let live = NavigationState::restored(&restore.url, &restore.history, restore.history_index);
        self.live = Some(live);
        store(self.live.as_ref(), restore);
        let scroll = scroll_of(restore).bounded();
        self.keep_scroll = !scroll.is_origin();
        self.keep_scroll.then_some(scroll)
    }

    /// Another window went to `url` with the tab, entry `current` of `history`,
    /// which is where the pane opens next.
    pub(super) fn follow(
        &mut self,
        restore: &mut BrowserRestoreState,
        url: Url,
        history: Vec<Url>,
        current: usize,
    ) {
        let there = NavigationState::restored(&url, &history, current);
        store(Some(&there), restore);
        (restore.scroll_x, restore.scroll_y) = (0.0, 0.0);
        self.live = self.live.take().map(|_| there);
    }

    /// Starts over for a page that comes from another window, whose browser
    /// says what it went through there.
    pub(super) fn arrived(&mut self, restore: &mut BrowserRestoreState) {
        self.live = Some(NavigationState::running(&restore.url));
        self.keep_scroll = false;
        self.departed = None;
    }

    /// Keeps where the pane's browser was, now that it closes.
    pub(super) fn close(&mut self, restore: &mut BrowserRestoreState) {
        store(self.live.take().as_ref(), restore);
        self.keep_scroll = false;
        self.departed = None;
    }

    /// Records `url` as a new entry after the current one, returning
    /// whether to ask the browser for it, which a pane without one never is.
    pub(super) fn navigate(&mut self, restore: &mut BrowserRestoreState, url: Url) -> bool {
        self.left_page(restore);
        match &mut self.live {
            Some(live) => {
                live.navigate(url);
                store(Some(&*live), restore);
                true
            }
            None => {
                restore.history.truncate(restore.history_index + 1);
                restore.history.push(url.clone());
                restore.history_index = restore.history.len() - 1;
                crate::model::trim_browser_history(
                    &mut restore.history,
                    &mut restore.history_index,
                );
                restore.url = url;
                false
            }
        }
    }

    /// Moves one entry back (`-1`) or forward (`1`). `None` when there is
    /// none that way; `Some(None)` when it moved with nothing to ask the
    /// browser, as without one.
    pub(super) fn traverse(
        &mut self,
        restore: &mut BrowserRestoreState,
        delta: isize,
    ) -> Option<Option<Step>> {
        let step = match &mut self.live {
            Some(live) => {
                let step = live.traverse(delta)?;
                store(Some(&*live), restore);
                match step {
                    HistoryStep::Back => Some(Step::Back),
                    HistoryStep::Forward => Some(Step::Forward),
                    HistoryStep::Load(url) => Some(Step::Load(url)),
                    HistoryStep::Stop => {
                        // The page the stopped load was leaving stays, where
                        // it was scrolled.
                        if let Some(scroll) = self.departed.take() {
                            set_scroll(restore, scroll);
                        }
                        return Some(Some(Step::Stop));
                    }
                }
            }
            None => {
                let index = restore
                    .history_index
                    .checked_add_signed(delta)
                    .filter(|index| *index < restore.history.len())?;
                restore.history_index = index;
                restore.url = restore.history[index].clone();
                None
            }
        };
        self.left_page(restore);
        Some(step)
    }

    /// Takes the browser's report of its history: entries as the host
    /// passed them, the first of which is the browser's entry `first`.
    pub(super) fn engine_history(
        &mut self,
        restore: &mut BrowserRestoreState,
        entries: Vec<String>,
        current: usize,
        first: usize,
    ) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let current = first.saturating_add(current);
        // An entry cut short may be the one the browser had there before, the
        // address the pane shows, or that of a load under way.
        let entry = |index: usize, text: &str| {
            let held = live
                .engine_entry(index)
                .into_iter()
                .chain([live.url()])
                .chain(live.loads());
            reported(text, held).unwrap_or_else(unavailable)
        };
        let list = (0..first)
            .map(|index| {
                live.engine_entry(index)
                    .cloned()
                    .unwrap_or_else(unavailable)
            })
            .chain(
                entries
                    .iter()
                    .enumerate()
                    .map(|(offset, text)| entry(first.saturating_add(offset), text)),
            )
            .collect();
        live.engine_history_changed(list, current);
        store(Some(&*live), restore);
    }

    /// The addresses the pane has whole that the page's may be: the one it
    /// shows, and those of a load under way, which it doesn't show once the
    /// page being left reports another of its own.
    pub(super) fn held<'a>(
        &'a self,
        restore: &'a BrowserRestoreState,
    ) -> impl Iterator<Item = &'a Url> {
        let loads = self.live.iter().flat_map(|live| live.loads());
        std::iter::once(&restore.url).chain(loads)
    }

    /// The page's address changed, as by a redirect or the page's own
    /// script.
    pub(super) fn address(&mut self, restore: &mut BrowserRestoreState, url: Url) {
        if let Some(live) = &mut self.live {
            live.set_url(url.clone());
        }
        restore.url = url;
    }

    /// A new document began in the main frame. It starts at its top unless
    /// it is the page the pane reopened on, which the browser scrolls back.
    pub(super) fn document_started(&mut self, restore: &mut BrowserRestoreState) {
        self.departed = None;
        if !std::mem::take(&mut self.keep_scroll) {
            set_scroll(restore, Scroll::default());
        }
    }

    /// The page says where it is scrolled to.
    pub(super) fn scrolled(&mut self, restore: &mut BrowserRestoreState, scroll: Scroll) {
        self.keep_scroll = false;
        self.departed = None;
        set_scroll(restore, scroll.bounded());
    }

    /// The pane moves to another page, which opens at its top.
    fn left_page(&mut self, restore: &mut BrowserRestoreState) {
        self.keep_scroll = false;
        let scroll = scroll_of(restore);
        self.departed.get_or_insert(scroll);
        set_scroll(restore, Scroll::default());
    }
}

pub(super) fn scroll_of(restore: &BrowserRestoreState) -> Scroll {
    Scroll {
        x: restore.scroll_x,
        y: restore.scroll_y,
    }
}

fn set_scroll(restore: &mut BrowserRestoreState, scroll: Scroll) {
    restore.scroll_x = scroll.x;
    restore.scroll_y = scroll.y;
}

/// Makes what the pane shows, and reopens, the live history's.
fn store(live: Option<&NavigationState>, restore: &mut BrowserRestoreState) {
    if let Some(live) = live {
        restore.url = live.url().clone();
        (restore.history, restore.history_index) = live.entries();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::PhysicalViewport;

    fn url(path: &str) -> Url {
        Url::parse(&format!("https://example.test/{path}")).unwrap()
    }

    fn urls(paths: &[&str]) -> Vec<Url> {
        paths.iter().map(|path| url(path)).collect()
    }

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| url(path).to_string()).collect()
    }

    fn fresh(path: &str) -> BrowserRestoreState {
        BrowserRestoreState {
            url: url(path),
            history: vec![url(path)],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scale_factor: 1.0,
            viewport: PhysicalViewport::new(800, 600),
        }
    }

    /// The host's browser reporting its list, with nothing left waiting.
    fn report(
        history: &mut PaneHistory,
        restore: &mut BrowserRestoreState,
        paths: &[&str],
        current: usize,
    ) {
        history.engine_history(restore, strings(paths), current, 0);
    }

    /// `url` as the host passes it.
    fn cut(url: &Url) -> String {
        let mut text = url.to_string();
        wire::clip(&mut text, wire::MAX_URL);
        text
    }

    fn shown(restore: &BrowserRestoreState) -> (Vec<Url>, usize, Url) {
        (
            restore.history.clone(),
            restore.history_index,
            restore.url.clone(),
        )
    }

    /// It goes back through the browser's own history, so to the page as it was
    /// left there, and none of what this window saved is in the way.
    #[test]
    fn a_page_from_another_window_goes_back_where_it_went_there() {
        let mut restore = fresh("saved");
        let mut history = PaneHistory::default();
        history.arrived(&mut restore);
        report(&mut history, &mut restore, &["a", "b", "c"], 1);
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 1, url("b")));
        assert_eq!(history.traverse(&mut restore, 1), Some(Some(Step::Forward)));
        report(&mut history, &mut restore, &["a", "b", "c"], 2);
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Back)));
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Back)));
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 0, url("a")));
        assert_eq!(history.traverse(&mut restore, -1), None);
    }

    /// The person goes on before the browser has said what the page went
    /// through: whether it had committed the page by then or not, its list is
    /// the history.
    #[test]
    fn going_on_in_a_page_that_just_arrived_keeps_its_history_right() {
        let arrive = || {
            let mut restore = fresh("b");
            let mut history = PaneHistory::default();
            history.arrived(&mut restore);
            assert!(history.navigate(&mut restore, url("x")));
            assert_eq!(shown(&restore), (urls(&["b", "x"]), 1, url("x")));
            (restore, history)
        };
        // It gave up the page it was still loading, and "x" redirected.
        let (mut restore, mut history) = arrive();
        report(&mut history, &mut restore, &["y"], 0);
        assert_eq!(shown(&restore), (urls(&["y"]), 0, url("y")));
        // It says what it had before it takes up the load.
        let (mut restore, mut history) = arrive();
        report(&mut history, &mut restore, &["a", "b"], 1);
        report(&mut history, &mut restore, &["a", "b", "x"], 2);
        assert_eq!(shown(&restore), (urls(&["a", "b", "x"]), 2, url("x")));
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Back)));
        // Back before either page is there loads the first one again.
        let (mut restore, mut history) = arrive();
        assert_eq!(
            history.traverse(&mut restore, -1),
            Some(Some(Step::Load(url("b"))))
        );
        report(&mut history, &mut restore, &["b"], 0);
        assert_eq!(shown(&restore), (urls(&["b"]), 0, url("b")));
    }

    #[test]
    fn three_pages_survive_hibernation_with_back_and_forward_and_the_scroll() {
        let mut restore = fresh("a");
        let mut history = PaneHistory::default();
        assert_eq!(history.open(&mut restore), None);
        report(&mut history, &mut restore, &["a"], 0);
        for (path, list) in [("b", &["a", "b"][..]), ("c", &["a", "b", "c"])] {
            assert!(history.navigate(&mut restore, url(path)));
            history.document_started(&mut restore);
            report(&mut history, &mut restore, list, list.len() - 1);
        }
        history.scrolled(&mut restore, Scroll { x: 0.0, y: 1800.0 });

        history.close(&mut restore);
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 2, url("c")));
        assert_eq!(scroll_of(&restore), Scroll { x: 0.0, y: 1800.0 });

        // The new browser opens on `c`, scrolled where it was left.
        assert_eq!(
            history.open(&mut restore),
            Some(Scroll { x: 0.0, y: 1800.0 })
        );
        history.document_started(&mut restore);
        assert_eq!(scroll_of(&restore), Scroll { x: 0.0, y: 1800.0 });
        // The browser's first report holds `c` alone; the pane still shows
        // all three.
        report(&mut history, &mut restore, &["c"], 0);
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 2, url("c")));

        // Back loads `b`, which the new browser doesn't hold, at its top.
        assert_eq!(
            history.traverse(&mut restore, -1),
            Some(Some(Step::Load(url("b"))))
        );
        assert_eq!(scroll_of(&restore), Scroll::default());
        history.document_started(&mut restore);
        report(&mut history, &mut restore, &["c", "b"], 1);
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 1, url("b")));

        // Forward returns to `c`, as a new page too.
        assert_eq!(
            history.traverse(&mut restore, 1),
            Some(Some(Step::Load(url("c"))))
        );
        report(&mut history, &mut restore, &["c", "b", "c"], 2);
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 2, url("c")));
        assert_eq!(history.traverse(&mut restore, 1), None);
    }

    #[test]
    fn a_pane_without_a_browser_moves_through_its_saved_history() {
        let mut restore = BrowserRestoreState {
            history: urls(&["a", "b", "c"]),
            history_index: 2,
            url: url("c"),
            scroll_y: 40.0,
            ..fresh("c")
        };
        let mut history = PaneHistory::default();
        assert_eq!(history.traverse(&mut restore, -1), Some(None));
        assert_eq!(shown(&restore), (urls(&["a", "b", "c"]), 1, url("b")));
        assert_eq!(scroll_of(&restore), Scroll::default());
        assert!(!history.navigate(&mut restore, url("d")));
        assert_eq!(shown(&restore), (urls(&["a", "b", "d"]), 2, url("d")));
        assert_eq!(history.traverse(&mut restore, 1), None);

        // The next browser opens on the entry the pane moved to.
        assert_eq!(history.open(&mut restore), None);
        assert_eq!(restore.url, url("d"));
    }

    #[test]
    fn a_new_document_starts_at_its_top_unless_it_is_the_reopened_page() {
        let mut restore = BrowserRestoreState {
            scroll_y: 500.0,
            ..fresh("a")
        };
        let mut history = PaneHistory::default();
        assert!(history.open(&mut restore).is_some());
        history.document_started(&mut restore);
        assert_eq!(scroll_of(&restore).y, 500.0);
        // A link the page follows by itself opens the next page at its top.
        history.document_started(&mut restore);
        assert_eq!(scroll_of(&restore), Scroll::default());
    }

    #[test]
    fn a_current_page_whose_address_was_cut_short_keeps_its_address() {
        let mut restore = fresh("a");
        let mut history = PaneHistory::default();
        history.open(&mut restore);
        report(&mut history, &mut restore, &["a"], 0);
        let long = Url::parse(&format!(
            "https://example.test/{}",
            "x".repeat(wire::MAX_URL)
        ))
        .unwrap();
        history.address(&mut restore, long.clone());
        let entries = vec![url("a").to_string(), cut(&long)];
        history.engine_history(&mut restore, entries, 1, 0);
        assert_eq!(shown(&restore), (vec![url("a"), long.clone()], 1, long));
    }

    #[test]
    fn a_clipped_current_address_replaces_a_stale_forward_entry() {
        let mut restore = fresh("a");
        let mut history = PaneHistory::default();
        history.open(&mut restore);
        report(&mut history, &mut restore, &["a"], 0);
        report(&mut history, &mut restore, &["a", "b"], 1);
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Back)));
        report(&mut history, &mut restore, &["a", "b"], 0);
        let long = Url::parse(&format!(
            "https://example.test/{}",
            "x".repeat(wire::MAX_URL)
        ))
        .unwrap();
        assert!(history.navigate(&mut restore, long.clone()));
        history.address(&mut restore, long.clone());
        let entries = vec![url("a").to_string(), cut(&long)];
        history.engine_history(&mut restore, entries, 1, 0);
        assert_eq!(shown(&restore), (vec![url("a"), long.clone()], 1, long));
    }

    #[test]
    fn a_long_address_keeps_its_place_while_a_typed_load_is_under_way() {
        let mut restore = fresh("a");
        let mut history = PaneHistory::default();
        history.open(&mut restore);
        report(&mut history, &mut restore, &["a"], 0);
        let other = Url::parse("https://other.example/").unwrap();
        let entries = vec![
            url("a").to_string(),
            format!("{other}{}…", "x".repeat(wire::MAX_URL)),
        ];
        history.address(&mut restore, other.clone());
        history.engine_history(&mut restore, entries.clone(), 1, 0);
        assert_eq!(
            shown(&restore),
            (vec![url("a"), other.clone()], 1, other.clone())
        );

        // The page still shown reports its history again as the load starts.
        assert!(history.navigate(&mut restore, url("typed")));
        history.engine_history(&mut restore, entries, 1, 0);
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Stop)));
        assert_eq!(shown(&restore), (vec![url("a"), other.clone()], 1, other));
    }

    #[test]
    fn back_during_a_typed_load_keeps_the_page_s_scroll() {
        let mut restore = fresh("a");
        let mut history = PaneHistory::default();
        history.open(&mut restore);
        report(&mut history, &mut restore, &["a"], 0);
        history.scrolled(&mut restore, Scroll { x: 0.0, y: 900.0 });
        assert!(history.navigate(&mut restore, url("x")));
        assert_eq!(scroll_of(&restore), Scroll::default());
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Stop)));
        assert_eq!(shown(&restore), (urls(&["a"]), 0, url("a")));
        assert_eq!(scroll_of(&restore), Scroll { x: 0.0, y: 900.0 });
    }

    #[test]
    fn entries_the_host_could_not_pass_keep_their_places() {
        let mut restore = fresh("a");
        let mut history = PaneHistory::default();
        history.open(&mut restore);
        report(&mut history, &mut restore, &["a"], 0);
        // The page followed links until its list outgrew a message: `a` was
        // left out before the list, and the entry after it was cut short.
        let long = format!("{}…", "x".repeat(wire::MAX_URL));
        let entries = vec![long, url("c").to_string()];
        history.engine_history(&mut restore, entries, 1, 1);
        // `a` is still the entry the browser reported there before; the
        // entry cut short, which it never reported whole, stands empty.
        let blank = Url::parse("about:blank").unwrap();
        assert_eq!(
            shown(&restore),
            (vec![url("a"), blank, url("c")], 2, url("c"))
        );
        // Back is the browser's own, onto the entry it holds before `c`.
        assert_eq!(history.traverse(&mut restore, -1), Some(Some(Step::Back)));
    }
}
