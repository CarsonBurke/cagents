//! One browser card's back/forward history while it has a live page.
//!
//! A browser engine keeps its own session history for each page it shows,
//! and only that history can be traversed natively: an entry the engine holds
//! comes back through the engine's own back and forward. A card can show more
//! than the engine holds, though. A restored card starts the engine on its
//! current entry alone while it shows every entry it saved, and stepping
//! outside what the engine holds has to load the neighbouring entry as a fresh
//! page.
//!
//! The card's history is therefore the engine's list framed by entries the
//! engine does not have: `back ++ engine[window_start..] ++ forward`. Entries
//! in the engine's list before `window_start` are pages the card's history has
//! since replaced, which the engine still holds because an embedder cannot
//! remove them.
//!
//! An engine may ignore a page load requested while another is still loading,
//! as Servo does, so such a card issues one at a time: a page requested
//! meanwhile waits, shown at its place in the history, and is loaded once the
//! engine commits the one in flight. Chromium instead lets a new load replace
//! one it has not committed, so a card on it loads each page at once, and a
//! page that never answers holds nothing up.

use url::Url;

/// How to carry out a traversal that [`NavigationState::traverse`] accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HistoryStep {
    /// The engine holds the target entry: traverse its own history by one
    /// entry.
    Back,
    Forward,
    /// The engine does not hold the target entry: load it as a new page.
    Load(Url),
    /// The target waits for the load the engine is still carrying out.
    Wait,
    /// The target is the page the engine still shows, which a load not yet
    /// committed was leaving: stop that load. Only for
    /// [`LoadOrder::Replaces`].
    Stop,
}

/// What the engine does with a page load asked for while another is loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadOrder {
    /// It may ignore the new one, as Servo does, so loads go one at a time.
    OneAtATime,
    /// The new one replaces the one it has not committed, as Chromium's
    /// does.
    Replaces,
}

/// Why the card loads a page the engine has not committed yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadReason {
    /// The card navigates to a new address, as a new entry after the current
    /// one.
    Navigate,
    /// The card returns to one of its entries the engine does not hold, with
    /// no document it was reached from. A later navigation while this load
    /// still waits replaces it with [`LoadReason::Navigate`].
    Revisit,
}

#[derive(Debug)]
pub(super) struct NavigationState {
    /// The page the card shows, which the engine reports separately from
    /// history.
    url: Url,
    /// Entries before the engine's window, which the engine does not hold.
    back: Vec<Url>,
    /// Entries after the engine's list, which the engine does not hold. A new
    /// navigation discards them, as it discards the engine's own forward
    /// entries.
    forward: Vec<Url>,
    /// The engine's history as last reported, and its current entry. The
    /// index moves ahead of the report when this card asks the engine to
    /// traverse, so a second Back pressed before the engine answers counts
    /// from the first.
    engine: Vec<Url>,
    engine_index: usize,
    /// The engine's current entry as last reported, which `engine_index`
    /// leaves while a traversal this card asked for is under way.
    reported_index: usize,
    /// Where the card's history begins within `engine`.
    window_start: usize,
    /// A page this card asked the engine to load, shown at its place in the
    /// history until the engine reports the entry it committed for it.
    pending: Option<PendingLoad>,
    /// The saved scroll offset applies once, to the page the card restored.
    restore_scroll: bool,
    order: LoadOrder,
}

#[derive(Debug)]
struct PendingLoad {
    url: Url,
    reason: LoadReason,
    /// Set when the load continues from the current entry of the engine's
    /// window, which the engine then keeps in front of the new entry. Without
    /// it, the engine's report starts a new window at the committed entry.
    window_start: Option<usize>,
    /// The entry of the engine's list the load was issued from. The engine
    /// commits it as the entry after that one, discarding any after it.
    from: usize,
    /// The card asked for `url` after the engine began loading another page,
    /// so the engine has yet to be asked for it.
    waiting: bool,
    /// Pages this load replaced under [`LoadOrder::Replaces`]. The engine may
    /// have committed one before the replacement reached it, and it then
    /// commits this load after that one.
    replaced: Vec<Url>,
}

impl NavigationState {
    /// The history of a card whose page is about to load entry `index`, or
    /// `url` alone when it saved no history, on an engine that takes loads
    /// in `order`.
    pub(super) fn restored(url: &Url, history: &[Url], index: usize, order: LoadOrder) -> Self {
        let history = if history.is_empty() {
            std::slice::from_ref(url)
        } else {
            history
        };
        let index = index.min(history.len().saturating_sub(1));
        let url = history[index].clone();
        Self {
            back: history[..index].to_vec(),
            forward: history[index + 1..].to_vec(),
            engine: Vec::new(),
            engine_index: 0,
            reported_index: 0,
            window_start: 0,
            pending: Some(PendingLoad {
                url: url.clone(),
                reason: LoadReason::Revisit,
                window_start: None,
                from: 0,
                waiting: false,
                replaced: Vec::new(),
            }),
            url,
            restore_scroll: true,
            order,
        }
    }

    pub(super) fn url(&self) -> &Url {
        &self.url
    }

    pub(super) fn set_url(&mut self, url: Url) {
        self.url = url;
    }

    /// Why the card will load `url`, if `url` waits behind the engine's load
    /// in flight; `None` once the engine has been asked for it.
    pub(super) fn unsent_load(&self, url: &Url) -> Option<LoadReason> {
        self.pending
            .as_ref()
            .filter(|pending| pending.waiting && &pending.url == url)
            .map(|pending| pending.reason)
    }

    /// Every entry the card shows, and the index of the current one, bounded as
    /// durable state is.
    pub(super) fn entries(&self) -> (Vec<Url>, usize) {
        let (mut entries, mut current) = self.all_entries();
        crate::model::trim_browser_history(&mut entries, &mut current);
        (entries, current)
    }

    fn all_entries(&self) -> (Vec<Url>, usize) {
        let window: &[Url] = match &self.pending {
            Some(pending) => std::slice::from_ref(&pending.url),
            None => &self.engine[self.window_start..],
        };
        let current = self.back.len()
            + match self.pending {
                Some(_) => 0,
                None => self.engine_index - self.window_start,
            };
        let entries = self
            .back
            .iter()
            .chain(window)
            .chain(&self.forward)
            .cloned()
            .collect();
        (entries, current)
    }

    /// Moves one entry back (`-1`) or forward (`1`), or returns `None` at that
    /// end of the history.
    pub(super) fn traverse(&mut self, delta: isize) -> Option<HistoryStep> {
        let (entries, current) = self.all_entries();
        let target = current
            .checked_add_signed(delta)
            .filter(|target| *target < entries.len() && *target != current)?;
        self.url = entries[target].clone();
        if self.order == LoadOrder::Replaces
            && target + 1 == current
            && let Some(start) = self.stoppable_window()
        {
            // The page the load was leaving is still the engine's current
            // entry: stopping the load returns to it, with the engine's
            // own history around it.
            self.back
                .truncate(self.back.len() - (self.engine_index + 1 - start));
            self.window_start = start;
            self.pending = None;
            return Some(HistoryStep::Stop);
        }
        if let Some(pending) = &mut self.pending {
            let replaced = std::mem::replace(&mut pending.url, self.url.clone());
            pending.reason = LoadReason::Revisit;
            pending.window_start = None;
            self.back = entries[..target].to_vec();
            self.forward = entries[target + 1..].to_vec();
            if self.order == LoadOrder::Replaces {
                // The engine drops the load it was carrying out for this
                // one, which commits after the same entry.
                pending.replaced.push(replaced);
                return Some(HistoryStep::Load(self.url.clone()));
            }
            pending.waiting = true;
            return Some(HistoryStep::Wait);
        }
        if let Some(engine_target) = self.engine_index.checked_add_signed(delta)
            && (self.window_start..self.engine.len()).contains(&engine_target)
        {
            self.engine_index = engine_target;
            return Some(if delta < 0 {
                HistoryStep::Back
            } else {
                HistoryStep::Forward
            });
        }
        self.back = entries[..target].to_vec();
        self.forward = entries[target + 1..].to_vec();
        self.pending = Some(PendingLoad {
            url: self.url.clone(),
            reason: LoadReason::Revisit,
            window_start: None,
            from: self.load_origin(),
            waiting: false,
            replaced: Vec::new(),
        });
        Some(HistoryStep::Load(self.url.clone()))
    }

    /// The entry of the engine's list a load issued now leaves from. Chromium
    /// drops a traversal it has not committed for the load, which it adds
    /// after the entry it last committed; Servo carries the load out after
    /// the traversal.
    fn load_origin(&self) -> usize {
        match self.order {
            LoadOrder::OneAtATime => self.engine_index,
            LoadOrder::Replaces => self.reported_index,
        }
    }

    /// Where the engine's window starts when the pending load continues it
    /// and the card's entries behind the load still end with the window up
    /// to the engine's current entry, which the engine still shows.
    fn stoppable_window(&self) -> Option<usize> {
        if self.engine_index != self.reported_index {
            return None;
        }
        let start = self.pending.as_ref()?.window_start?;
        let window = self.engine.get(start..=self.engine_index)?;
        let behind = self.back.len().checked_sub(window.len())?;
        (self.back[behind..] == *window).then_some(start)
    }

    /// Records a page the card loads as a new entry after the current one,
    /// returning whether to ask the engine for it now. A page that has not
    /// loaded yet is replaced by this one: under [`LoadOrder::OneAtATime`]
    /// it waits for the engine to finish that one.
    #[must_use]
    pub(super) fn navigate(&mut self, url: Url) -> bool {
        self.forward.clear();
        self.url = url.clone();
        if let Some(pending) = &mut self.pending {
            let replaced = std::mem::replace(&mut pending.url, url);
            pending.reason = LoadReason::Navigate;
            if self.order == LoadOrder::Replaces {
                // It leaves from where the replaced load did.
                pending.replaced.push(replaced);
                return true;
            }
            pending.window_start = None;
            pending.waiting = true;
            return false;
        }
        let (mut entries, current) = self.all_entries();
        entries.truncate(current + 1);
        self.back = entries;
        self.pending = Some(PendingLoad {
            url,
            reason: LoadReason::Navigate,
            window_start: (self.engine_index == self.reported_index).then_some(self.window_start),
            from: self.load_origin(),
            waiting: false,
            replaced: Vec::new(),
        });
        true
    }

    /// Applies the engine's report of its history for this page, returning a
    /// page that was waiting and should now be loaded.
    #[must_use]
    pub(super) fn engine_history_changed(
        &mut self,
        entries: Vec<Url>,
        current: usize,
    ) -> Option<(Url, LoadReason)> {
        let last = entries.len().checked_sub(1)?;
        let current = current.min(last);
        // A traversal leaves the engine's list as it was, and a redirect or
        // `history.replaceState` rewrites only the current entry.
        let same_list = entries.len() == self.engine.len()
            && entries
                .iter()
                .zip(&self.engine)
                .enumerate()
                .all(|(index, (new, old))| {
                    new == old || (index == current && current == self.engine_index)
                });
        // While a load is pending, the engine still reports the page it
        // replaces: a Back that was already under way, or that page's own
        // script. Only the entry the load adds after the one it was issued
        // from, or the engine's first report for this page, commits it. That
        // entry can repeat the URL the engine held there before, so the list
        // may look unchanged.
        let committed = match self.pending.take() {
            Some(mut pending)
                if self.engine.is_empty()
                    || (current == pending.from + 1 && entries.len() == current + 1) =>
            {
                // A page this load replaced that the engine committed
                // before it heard of the replacement: the load is still to
                // come, after that page, which isn't the card's.
                if entries[current] != pending.url
                    && let Some(position) = pending
                        .replaced
                        .iter()
                        .position(|replaced| *replaced == entries[current])
                {
                    pending.replaced.remove(position);
                    pending.from = current;
                    pending.window_start = None;
                    self.pending = Some(pending);
                    self.engine = entries;
                    self.engine_index = current;
                    self.reported_index = current;
                    self.window_start = current;
                    return None;
                }
                Some(pending)
            }
            pending => {
                self.pending = pending;
                None
            }
        };
        match committed {
            Some(pending) if pending.waiting => {
                // The engine committed a page the card has since moved away
                // from. It is not part of the card's history; the page that
                // waited is next.
                self.engine = entries;
                self.engine_index = current;
                self.reported_index = current;
                self.window_start = current;
                self.pending = Some(PendingLoad {
                    url: pending.url.clone(),
                    reason: pending.reason,
                    window_start: None,
                    from: current,
                    waiting: false,
                    replaced: Vec::new(),
                });
                return Some((pending.url, pending.reason));
            }
            Some(pending) => {
                // What the engine holds in front of the committed page is the
                // card's history only when the load continued the window and
                // the engine kept the window's entries up to it.
                self.window_start = current;
                if let Some(start) = pending.window_start
                    && let Some(kept) = current.checked_sub(start)
                    && let Some(back_len) = self.back.len().checked_sub(kept)
                    && entries[start..current] == self.back[back_len..]
                {
                    self.back.truncate(back_len);
                    self.window_start = start;
                }
            }
            None => {
                // Anything else is a new navigation from the page, such as a
                // followed link, and that discards every forward entry,
                // including the card's own.
                if !same_list {
                    self.forward.clear();
                }
                // The page a typed load continues from rewrote its own entry,
                // which the card holds as the last entry behind the load.
                if same_list
                    && current == self.engine_index
                    && let Some(PendingLoad {
                        window_start: Some(_),
                        ..
                    }) = self.pending
                    && let Some(departed) = self.back.last_mut()
                {
                    departed.clone_from(&entries[current]);
                }
                // A traversal the engine committed before the load reached
                // it moved the entry the load leaves from.
                if same_list
                    && self.order == LoadOrder::Replaces
                    && let Some(pending) = &mut self.pending
                {
                    pending.from = current;
                }
                // Page script can traverse into the entries this card
                // replaced. They are part of its history again.
                self.window_start = self.window_start.min(current);
            }
        }
        if self.pending.is_none() {
            self.url = entries[current].clone();
        }
        self.engine = entries;
        self.engine_index = current;
        self.reported_index = current;
        None
    }

    /// The engine's entry `index` as last reported.
    pub(super) fn engine_entry(&self, index: usize) -> Option<&Url> {
        self.engine.get(index)
    }

    /// The engine's history as last reported.
    #[cfg(test)]
    pub(super) fn engine_entries(&self) -> &[Url] {
        &self.engine
    }

    /// Whether the page that just finished loading is the restored one, whose
    /// saved scroll offset should now be applied. True once per page.
    pub(super) fn take_restore_scroll(&mut self) -> bool {
        std::mem::take(&mut self.restore_scroll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(path: &str) -> Url {
        Url::parse(&format!("https://example.test/{path}")).unwrap()
    }

    fn urls(paths: &[&str]) -> Vec<Url> {
        paths.iter().map(|path| url(path)).collect()
    }

    fn restored(history: &[Url], index: usize) -> NavigationState {
        NavigationState::restored(&history[index], history, index, LoadOrder::OneAtATime)
    }

    /// A card on an engine whose loads replace one another, as Chromium's
    /// do.
    fn replacing(history: &[Url], index: usize) -> NavigationState {
        NavigationState::restored(&history[index], history, index, LoadOrder::Replaces)
    }

    /// Applies a report from the engine that leaves no waiting page to load.
    fn report(state: &mut NavigationState, paths: &[&str], current: usize) {
        assert_eq!(state.engine_history_changed(urls(paths), current), None);
    }

    fn shown(state: &NavigationState) -> (Vec<Url>, usize) {
        state.entries()
    }

    /// A fresh card on `a`, with the engine's first report in.
    fn started_on_a() -> NavigationState {
        let mut state = restored(&urls(&["a"]), 0);
        report(&mut state, &["a"], 0);
        state
    }

    #[test]
    fn a_followed_link_can_be_traversed_back_and_forward_in_the_engine() {
        let mut state = started_on_a();
        // The page navigates by itself: no command from the card announced it.
        report(&mut state, &["a", "b"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b"]), 1));

        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.url(), &url("a"));
        assert_eq!(shown(&state), (urls(&["a", "b"]), 0));
        report(&mut state, &["a", "b"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b"]), 0));
        assert_eq!(state.traverse(-1), None);

        assert_eq!(state.traverse(1), Some(HistoryStep::Forward));
        report(&mut state, &["a", "b"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b"]), 1));
        assert_eq!(state.url(), &url("b"));
        assert_eq!(state.traverse(1), None);
    }

    #[test]
    fn a_second_back_before_the_engine_answers_counts_from_the_first() {
        let mut state = started_on_a();
        report(&mut state, &["a", "b"], 1);
        report(&mut state, &["a", "b", "c"], 2);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.traverse(-1), None);
        report(&mut state, &["a", "b", "c"], 1);
        report(&mut state, &["a", "b", "c"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 0));
    }

    #[test]
    fn a_restored_card_loads_entries_the_engine_does_not_hold() {
        let mut state = restored(&urls(&["a", "b", "c"]), 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        // The engine knows only the page it was started on.
        report(&mut state, &["b"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));

        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 0));
        report(&mut state, &["b", "a"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 0));
        assert_eq!(state.traverse(-1), None);

        // `b` is in the engine, but before the page that replaced it: loading it
        // again keeps the card's order instead of the engine's.
        assert_eq!(state.traverse(1), Some(HistoryStep::Load(url("b"))));
        report(&mut state, &["b", "a", "b"], 2);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        assert_eq!(state.traverse(1), Some(HistoryStep::Load(url("c"))));
        report(&mut state, &["b", "a", "b", "c"], 3);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 2));
        assert_eq!(state.traverse(1), None);
    }

    #[test]
    fn a_link_from_a_restored_entry_keeps_the_history_behind_it() {
        let mut state = restored(&urls(&["a", "b", "c"]), 1);
        report(&mut state, &["b"], 0);
        report(&mut state, &["b", "d"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "d"]), 2));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));
    }

    #[test]
    fn a_redirect_of_the_restored_page_keeps_its_saved_neighbours() {
        let mut state = restored(&urls(&["a", "b", "c"]), 1);
        report(&mut state, &["b-redirected"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b-redirected", "c"]), 1));
        report(&mut state, &["b-replaced"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b-replaced", "c"]), 1));
    }

    #[test]
    fn navigating_after_back_discards_the_forward_entries() {
        let mut state = started_on_a();
        report(&mut state, &["a", "b"], 1);
        state.traverse(-1);
        report(&mut state, &["a", "b"], 0);

        assert!(state.navigate(url("typed")));
        assert_eq!(shown(&state), (urls(&["a", "typed"]), 1));
        report(&mut state, &["a", "typed"], 1);
        assert_eq!(shown(&state), (urls(&["a", "typed"]), 1));
        assert_eq!(state.traverse(1), None);
        // The engine kept `a` in front of the typed page, so Back traverses to it.
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
    }

    #[test]
    fn navigating_from_a_loaded_entry_keeps_the_entries_the_engine_lacks() {
        let mut state = restored(&urls(&["a", "b"]), 1);
        report(&mut state, &["b"], 0);
        assert!(state.navigate(url("typed")));
        report(&mut state, &["b", "typed"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "typed"]), 2));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));
    }

    #[test]
    fn a_link_discards_restored_forward_entries() {
        let mut state = restored(&urls(&["a", "b", "c"]), 0);
        report(&mut state, &["a"], 0);
        report(&mut state, &["a", "d"], 1);
        assert_eq!(shown(&state), (urls(&["a", "d"]), 1));
    }

    #[test]
    fn a_back_the_engine_reports_while_a_load_is_pending_does_not_commit_it() {
        let mut state = restored(&urls(&["a", "b"]), 1);
        report(&mut state, &["b"], 0);
        report(&mut state, &["b", "d"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "d"]), 2));
        // Two quick Backs: the first is the engine's, the second leaves its list.
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));

        // The engine reports the first Back only after the second was asked for.
        report(&mut state, &["b", "d"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b", "d"]), 0));
        assert_eq!(state.url(), &url("a"));
        report(&mut state, &["b", "a"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "d"]), 0));
        assert_eq!(state.traverse(1), Some(HistoryStep::Load(url("b"))));
    }

    #[test]
    fn a_page_rewriting_its_entry_while_a_typed_load_is_pending_keeps_the_engine_history() {
        let mut state = started_on_a();
        report(&mut state, &["a", "b"], 1);
        assert!(state.navigate(url("x")));
        // The page being left calls `history.replaceState`.
        report(&mut state, &["a", "b2"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b2", "x"]), 2));
        report(&mut state, &["a", "b2", "x"], 2);
        assert_eq!(shown(&state), (urls(&["a", "b2", "x"]), 2));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
    }

    #[test]
    fn a_page_typed_while_another_loads_waits_for_it() {
        let mut state = started_on_a();
        assert!(state.navigate(url("x")));
        // An engine may ignore a second load, so the card holds it back.
        assert!(!state.navigate(url("y")));
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        assert_eq!(state.url(), &url("y"));
        assert_eq!(state.unsent_load(&url("y")), Some(LoadReason::Navigate));
        assert_eq!(state.unsent_load(&url("x")), None);

        // The engine commits the first page, and the waiting one is loaded next.
        assert_eq!(
            state.engine_history_changed(urls(&["a", "x"]), 1),
            Some((url("y"), LoadReason::Navigate))
        );
        assert_eq!(state.unsent_load(&url("y")), None);
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        report(&mut state, &["a", "x", "y"], 2);
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        assert_eq!(state.url(), &url("y"));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));
    }

    #[test]
    fn a_second_back_across_entries_the_engine_lacks_waits_for_the_first() {
        let mut state = restored(&urls(&["a", "b", "c"]), 2);
        report(&mut state, &["c"], 0);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("b"))));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Wait));
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 0));

        assert_eq!(
            state.engine_history_changed(urls(&["c", "b"]), 1),
            Some((url("a"), LoadReason::Revisit))
        );
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 0));
        report(&mut state, &["c", "b", "a"], 2);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 0));
        assert_eq!(state.url(), &url("a"));
        assert_eq!(state.traverse(-1), None);
    }

    #[test]
    fn back_during_a_restored_card_s_first_load_waits_for_it() {
        let mut state = restored(&urls(&["a", "b", "c"]), 2);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Wait));
        assert_eq!(
            state.engine_history_changed(urls(&["c"]), 0),
            Some((url("b"), LoadReason::Revisit))
        );
        report(&mut state, &["c", "b"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        assert_eq!(state.url(), &url("b"));
    }

    #[test]
    fn a_load_the_engine_commits_over_an_identical_entry_still_commits() {
        // A restored page links back to the entry saved before it.
        let mut state = restored(&urls(&["home", "article"]), 1);
        report(&mut state, &["article"], 0);
        report(&mut state, &["article", "home"], 1);
        assert_eq!(shown(&state), (urls(&["home", "article", "home"]), 2));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
        report(&mut state, &["article", "home"], 0);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("home"))));
        // The engine's list after the load equals the one before it.
        report(&mut state, &["article", "home"], 1);
        assert_eq!(shown(&state), (urls(&["home", "article", "home"]), 0));

        // The load committed, so a link from it starts a fresh forward.
        report(&mut state, &["article", "home", "x"], 2);
        assert_eq!(shown(&state), (urls(&["home", "x"]), 1));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
    }

    #[test]
    fn a_page_typed_while_another_loads_replaces_it_when_loads_replace() {
        let mut state = replacing(&urls(&["a"]), 0);
        report(&mut state, &["a"], 0);
        assert!(state.navigate(url("x")));
        // Chromium drops `x` for `y`, so `y` is asked for at once.
        assert!(state.navigate(url("y")));
        assert_eq!(state.unsent_load(&url("y")), None);
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        report(&mut state, &["a", "y"], 1);
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
    }

    #[test]
    fn back_during_a_typed_load_stops_it_when_loads_replace() {
        let mut state = replacing(&urls(&["a"]), 0);
        report(&mut state, &["a"], 0);
        report(&mut state, &["a", "b"], 1);
        assert!(state.navigate(url("x")));
        assert_eq!(shown(&state), (urls(&["a", "b", "x"]), 2));

        // The engine still shows `b`, so the load stops rather than `b`
        // loading again.
        assert_eq!(state.traverse(-1), Some(HistoryStep::Stop));
        assert_eq!(state.url(), &url("b"));
        assert_eq!(shown(&state), (urls(&["a", "b"]), 1));
        report(&mut state, &["a", "b"], 1);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
    }

    #[test]
    fn a_stopped_load_the_engine_had_already_committed_is_shown_as_the_engine_has_it() {
        let mut state = replacing(&urls(&["a"]), 0);
        report(&mut state, &["a"], 0);
        report(&mut state, &["a", "b"], 1);
        assert!(state.navigate(url("x")));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Stop));
        // `x` committed before the stop reached the engine.
        report(&mut state, &["a", "b", "x"], 2);
        assert_eq!(shown(&state), (urls(&["a", "b", "x"]), 2));
        assert_eq!(state.url(), &url("x"));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
    }

    #[test]
    fn a_replaced_load_the_engine_committed_anyway_leaves_the_card_s_order() {
        let mut state = replacing(&urls(&["a", "b", "c"]), 2);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("b"))));
        // `c` committed before the engine heard Back, then `b` after it.
        report(&mut state, &["c"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        assert_eq!(state.url(), &url("b"));
        report(&mut state, &["c", "b"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        assert_eq!(state.traverse(1), Some(HistoryStep::Load(url("c"))));
    }

    #[test]
    fn a_load_replacing_a_traversal_under_way_commits_after_the_entry_the_engine_had() {
        for back_committed_first in [false, true] {
            let mut state = replacing(&urls(&["a", "b", "c"]), 2);
            report(&mut state, &["c"], 0);
            report(&mut state, &["c", "d"], 1);
            report(&mut state, &["c", "d", "e"], 2);
            assert_eq!(shown(&state), (urls(&["a", "b", "c", "d", "e"]), 4));
            // Three quick Backs: two in the engine, then one out of it.
            assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
            assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
            assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("b"))));
            if back_committed_first {
                report(&mut state, &["c", "d", "e"], 1);
                report(&mut state, &["c", "d", "b"], 2);
            } else {
                report(&mut state, &["c", "d", "e", "b"], 3);
            }
            assert_eq!(shown(&state), (urls(&["a", "b", "c", "d", "e"]), 1));
            assert_eq!(state.url(), &url("b"));
            // The page then navigates by itself, which the card records.
            let mut engine = state.engine_entries().to_vec();
            engine.push(url("f"));
            let last = engine.len() - 1;
            assert_eq!(state.engine_history_changed(engine, last), None);
            assert_eq!(shown(&state), (urls(&["a", "b", "f"]), 2));
        }
    }

    #[test]
    fn back_during_a_typed_load_after_an_uncommitted_back_loads_instead_of_stopping() {
        for back_committed_first in [false, true] {
            let mut state = replacing(&urls(&["a"]), 0);
            report(&mut state, &["a"], 0);
            report(&mut state, &["a", "b"], 1);
            report(&mut state, &["a", "b", "c"], 2);
            // Back is still in flight (`reported_index` is still `c`) when a
            // typed address replaces it; Chromium drops the Back and starts
            // loading `x` from `c`, so stopping `x` would leave Chromium on `c`.
            assert_eq!(state.traverse(-1), Some(HistoryStep::Back));
            assert!(state.navigate(url("x")));
            assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("b"))));
            if back_committed_first {
                report(&mut state, &["a", "b", "c"], 1);
                report(&mut state, &["a", "b", "b"], 2);
            } else {
                report(&mut state, &["a", "b", "c", "b"], 3);
            }
            assert_eq!(shown(&state), (urls(&["a", "b", "x"]), 1));
            assert_eq!(state.url(), &url("b"));
            let mut engine = state.engine_entries().to_vec();
            engine.push(url("f"));
            let last = engine.len() - 1;
            assert_eq!(state.engine_history_changed(engine, last), None);
            assert_eq!(shown(&state), (urls(&["a", "b", "f"]), 2));
        }
    }

    #[test]
    fn a_typed_page_replacing_one_the_engine_committed_still_commits() {
        let mut state = replacing(&urls(&["a"]), 0);
        report(&mut state, &["a"], 0);
        assert!(state.navigate(url("x")));
        assert!(state.navigate(url("y")));
        report(&mut state, &["a", "x"], 1);
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        report(&mut state, &["a", "x", "y"], 2);
        assert_eq!(shown(&state), (urls(&["a", "y"]), 1));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));
    }

    #[test]
    fn back_during_a_restored_card_s_first_load_loads_the_neighbour_when_loads_replace() {
        let mut state = replacing(&urls(&["a", "b", "c"]), 2);
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("b"))));
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        // The engine dropped `c` and commits `b` as its first entry.
        report(&mut state, &["b"], 0);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        assert_eq!(state.traverse(-1), Some(HistoryStep::Load(url("a"))));
        // A second Back before `a` commits replaces that load too.
        assert_eq!(state.traverse(1), Some(HistoryStep::Load(url("b"))));
        report(&mut state, &["b", "b"], 1);
        assert_eq!(shown(&state), (urls(&["a", "b", "c"]), 1));
        assert_eq!(state.traverse(1), Some(HistoryStep::Load(url("c"))));
    }

    #[test]
    fn a_card_without_saved_history_starts_on_its_url() {
        let state = NavigationState::restored(&url("a"), &[], 3, LoadOrder::OneAtATime);
        assert_eq!(shown(&state), (urls(&["a"]), 0));
    }

    #[test]
    fn the_saved_scroll_offset_applies_to_the_restored_page_only() {
        let mut state = started_on_a();
        assert!(state.take_restore_scroll());
        assert!(!state.take_restore_scroll());
    }
}
