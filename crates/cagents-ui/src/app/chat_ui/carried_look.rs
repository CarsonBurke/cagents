//! How a conversation looks to its reader, for the window's next process:
//! their place in each transcript, what is unfolded, the subagent whose
//! transcript is shown, and Find.
//!
//! A conversation takes it up once its messages are there and it is on screen,
//! before a frame shows them, so the reader sees what they saw. Until then what
//! was carried stays as it is, however many processes come and go.
//!
//! Rows are known by their items' IDs. Those stay with a Codex or a Claude
//! conversation; for any other agent they hold only as long as the background
//! service does, as another one counts them anew.

mod rows;

use super::*;
use crate::model::TerminalId;
use find_navigation::canonical;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(in crate::app) use rows::{Carried, Rows, Told};

/// Which conversation a look belongs to.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Conversation {
    session: Option<TerminalId>,
    /// The provider's own name for it, once it has one.
    thread: Option<String>,
    /// The background service that had it.
    host: Option<String>,
}

impl Conversation {
    fn has_same_host(&self, now: &Self) -> bool {
        self.host.is_some() && self.host == now.host
    }

    /// Whether what was left in this conversation can be found in the one
    /// there is `now`.
    fn continues_as(&self, now: &Self, provider: Provider) -> bool {
        let same = match (&self.thread, &now.thread) {
            (Some(left), Some(now)) => left == now,
            _ => self.session.is_some() && self.session == now.session,
        };
        let keeps_ids = matches!(provider, Provider::Codex | Provider::Claude);
        same && (keeps_ids || self.has_same_host(now))
    }
}

/// Where the reader is, in the transcripts that may not open there.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Places {
    conversation: Conversation,
    spots: Vec<scroll::Spot>,
}

/// The steps and card parts unfolded in one transcript.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Folds {
    items: Vec<String>,
    parts: Vec<String>,
}

impl Folds {
    /// Those of `items` and `parts` that Find opened, or that it didn't.
    fn of(
        items: Option<&Revised<HashSet<String>>>,
        parts: Option<&Revised<HashSet<String>>>,
        find: Option<&find::Disclosure>,
        by_find: bool,
    ) -> Self {
        let sorted = |ids: Option<&Revised<HashSet<String>>>,
                      opened: fn(&find::Disclosure, &str) -> bool| {
            let mut ids: Vec<_> = ids
                .into_iter()
                .flat_map(|ids| ids.iter())
                .filter(|id| find.is_some_and(|find| opened(find, id)) == by_find)
                .cloned()
                .collect();
            ids.sort_unstable();
            ids
        };
        Self {
            items: sorted(items, find::Disclosure::opened_item),
            parts: sorted(parts, find::Disclosure::opened_part),
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.parts.is_empty()
    }
}

/// What is unfolded in the conversation and open beside it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Look {
    conversation: Conversation,
    /// The subagent whose transcript is shown.
    agent: Option<String>,
    /// What the open Find searches for.
    find: Option<String>,
    /// Its list was put away by taking a match from it.
    find_list_away: bool,
    /// What Find opened to show its match, which closes with it.
    found: Folds,
    found_turns: Vec<String>,
    own: Folds,
    /// The reader's choice for a group of steps or an exchange.
    turns: BTreeMap<String, bool>,
    previews: BTreeMap<String, String>,
    edits: Vec<String>,
    agents: BTreeMap<String, Folds>,
    /// The exchanges that the turn numbered so leaves folded.
    settled: Vec<String>,
    settled_turn: u64,
    /// Where the agent stopped to ask, and the requests that is known for.
    asked_after: Vec<String>,
    asked: Vec<String>,
    finished_agents: bool,
    agents_limit: Option<usize>,
    automations: bool,
    queue_folded: bool,
    /// The background service holds its window where the reader is.
    held: bool,
}

/// What one conversation has still to take up.
pub(in crate::app) struct Owed {
    places: Places,
    look: Look,
    rows: Option<Rows>,
    /// What `rows` had.
    page: Option<Carried>,
    /// How often the reader had moved when the conversation was last given
    /// some of it.
    begun: Option<u64>,
}

impl Owed {
    /// `None` where nothing was carried.
    pub(in crate::app) fn new(
        places: Option<Places>,
        look: Option<Look>,
        rows: Option<Rows>,
    ) -> Option<Self> {
        (places.is_some() || look.is_some()).then(|| Self {
            places: places.unwrap_or_default(),
            look: look.unwrap_or_default(),
            rows,
            page: None,
            begun: None,
        })
    }

    /// Leaves out what only the agent that ran until now can go by: the window
    /// it holds, and how it counts its turns.
    fn for_successor(mut self) -> Self {
        self.places.conversation.host = None;
        self.look.conversation.host = None;
        self
    }

    /// Leaves the reader, who has gone on by themselves, where they are now.
    fn let_them_stay(&mut self) {
        self.places.spots.retain(|spot| spot.agent().is_some());
        self.rows = None;
        self.page = None;
        self.look.agent = None;
        self.look.find = None;
    }
}

/// The same for the same names, in whatever order they come.
fn stamp_of<'a>(names: impl IntoIterator<Item = &'a String>) -> (usize, u64) {
    use std::hash::{Hash, Hasher};
    (names.into_iter()).fold((0, 0), |(count, all), name| {
        let mut stamp = crate::fingerprint::hasher();
        name.hash(&mut stamp);
        (count + 1, all ^ stamp.finish())
    })
}

fn sorted<'a>(ids: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut ids: Vec<_> = ids.into_iter().cloned().collect();
    ids.sort_unstable();
    ids
}

/// Adds `more` to `ids`, which count as changed only if that adds any.
fn add(ids: &mut Revised<HashSet<String>>, more: Vec<String>) {
    if more.iter().any(|id| !ids.contains(id)) {
        ids.edit().extend(more);
    }
}

/// What became of the reader's place in the conversation's own transcript.
enum OwnPlace {
    /// They are there, or won't be.
    Settled,
    /// It may still load.
    Comes,
    /// They see it as it was carried, while it is looked for.
    Sought,
}

impl Runtime {
    pub(in crate::app) fn conversation(&self) -> Conversation {
        Conversation {
            session: Some(self.session.id),
            thread: self.thread().cloned(),
            host: self.session.proof.as_ref().map(|proof| {
                [
                    proof.host_session_id.as_str(),
                    proof.boot_id.as_str(),
                    proof.host_incarnation.as_str(),
                ]
                .join("/")
            }),
        }
    }

    /// The provider's name for the conversation, which a page can be shown
    /// before the connection says.
    fn thread(&self) -> Option<&String> {
        (self.snapshot.session_id.as_ref()).or(self.session.launch.session_id.as_ref())
    }

    /// Whether the reader has messages before them, or will in the next frame.
    pub(in crate::app) fn has_a_look(&self) -> bool {
        self.is_visible() && !self.presentation_evicted && !self.snapshot.items.is_empty()
    }

    /// Changes whenever [`Self::conversation`] does.
    fn conversation_stamp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut stamp = crate::fingerprint::hasher();
        self.target.generation.hash(&mut stamp);
        self.session.id.hash(&mut stamp);
        self.thread().hash(&mut stamp);
        if let Some(proof) = &self.session.proof {
            proof.host_incarnation.as_str().hash(&mut stamp);
        }
        stamp.finish()
    }

    /// Changes whenever [`Self::look`] may have, or whose it is.
    pub(in crate::app) fn look_stamp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut stamp = crate::fingerprint::hasher();
        self.conversation_stamp().hash(&mut stamp);
        self.selected_subagent.hash(&mut stamp);
        self.find.hash(&mut stamp);
        self.find_navigation.lists_matches().hash(&mut stamp);
        [
            self.opened.stamp(),
            self.kept_previews.stamp(),
            self.expanded.stamp(),
            self.unfolded.stamp(),
            self.edits_unfolded.stamp(),
        ]
        .hash(&mut stamp);
        for folds in [&self.child_expanded, &self.child_unfolded] {
            // In no order, and each stamp is one of its own.
            let children = folds.values().fold(0_u64, |all, folds| {
                let mut stamp = crate::fingerprint::hasher();
                folds.stamp().hash(&mut stamp);
                all ^ stamp.finish()
            });
            children.hash(&mut stamp);
        }
        self.settled_generation.hash(&mut stamp);
        [&self.settled_folds, &self.asked_after, &self.asked]
            .map(stamp_of)
            .hash(&mut stamp);
        (
            self.finished_agents_shown,
            self.agents_limit,
            self.automations_unfolded,
            self.queue_collapsed,
            self.window_held,
        )
            .hash(&mut stamp);
        stamp.finish()
    }

    /// `None` where it looks as it would opened anew.
    pub(in crate::app) fn look(&self) -> Option<Look> {
        let find = &self.find_disclosure;
        let children: std::collections::BTreeSet<_> = (self.child_expanded.keys())
            .chain(self.child_unfolded.keys())
            .collect();
        let folds_of = |child: &String, by_find| {
            Folds::of(
                self.child_expanded.get(child),
                self.child_unfolded.get(child),
                self.child_find_disclosure.get(child),
                by_find,
            )
        };
        let found = match &self.selected_subagent {
            Some(child) => folds_of(child, true),
            None => Folds::of(Some(&self.expanded), Some(&self.unfolded), Some(find), true),
        };
        let mut found_turns: Vec<_> = (self.opened.iter())
            .filter(|(key, open)| **open && find.reader_turn(key, &self.opened) != Some(true))
            .map(|(key, _)| key.clone())
            .collect();
        found_turns.sort_unstable();
        let look = Look {
            conversation: Conversation::default(),
            agent: self.selected_subagent.clone(),
            find: self.find.clone(),
            find_list_away: self.find.is_some() && !self.find_navigation.lists_matches(),
            found,
            found_turns,
            own: Folds::of(
                Some(&self.expanded),
                Some(&self.unfolded),
                Some(find),
                false,
            ),
            turns: (self.opened.keys())
                .filter_map(|key| Some((key.clone(), find.reader_turn(key, &self.opened)?)))
                .collect(),
            previews: (self.kept_previews.iter())
                .map(|(key, row)| (key.clone(), row.clone()))
                .collect(),
            edits: sorted(self.edits_unfolded.iter()),
            agents: (children.into_iter())
                .map(|child| (child.clone(), folds_of(child, false)))
                .filter(|(_, folds)| !folds.is_empty())
                .collect(),
            settled: sorted(&self.settled_folds),
            settled_turn: if self.settled_folds.is_empty() {
                0
            } else {
                self.settled_generation
            },
            asked_after: sorted(&self.asked_after),
            asked: sorted(&self.asked),
            finished_agents: self.finished_agents_shown,
            agents_limit: Some(self.agents_limit).filter(|limit| *limit != agents::PAGE),
            automations: self.automations_unfolded,
            queue_folded: self.queue_collapsed,
            held: self.window_held,
        };
        (look != Look::default()).then(|| Look {
            conversation: self.conversation(),
            ..look
        })
    }

    /// Has `tell` take the reader's places now and whenever they move, or that
    /// there are none to come back to.
    pub(in crate::app) fn watch_places(&self, tell: impl Fn(Option<Places>) + 'static) {
        let conversation = self.conversation();
        self.scroll_memory.watch(move |spots| {
            tell((!spots.is_empty()).then(|| Places {
                conversation: conversation.clone(),
                spots,
            }));
        });
    }

    /// What the chat that goes on with this conversation has to take up, where
    /// this presentation of it isn't kept.
    pub(in crate::app) fn left_to_successor(&self) -> Option<Owed> {
        let spots = self.scroll_memory.spots();
        let places = (!spots.is_empty()).then(|| Places {
            conversation: self.conversation(),
            spots,
        });
        let mut rows = None;
        self.tell_rows(&mut Told::default(), |told| rows = told.cloned());
        Owed::new(places, self.look(), rows).map(Owed::for_successor)
    }

    /// Whether `agent` has a transcript to show.
    fn lists_agent(&self, agent: &str) -> bool {
        (self.snapshot.subagents.iter())
            .any(|listed| listed.id == agent && !listed.items.is_empty())
    }

    /// Whether the agent has said something after the loaded item at `index`.
    fn says_more_after(&self, index: usize) -> bool {
        let mut later = self.snapshot.items.iter().skip(index);
        let of = later.next().map(|item| canonical(&item.id));
        later.any(|item| {
            item.role == chat::Role::Assistant
                && matches!(
                    item.content,
                    ItemContent::Text {
                        thinking: false,
                        ..
                    }
                )
                && Some(canonical(&item.id)) != of
        })
    }

    /// Whether something already takes the reader to another place than the
    /// one they left.
    fn goes_somewhere(&self) -> bool {
        self.find.is_some()
            || self.selected_subagent.is_some()
            || self.scroll_memory.edge(None).is_some()
            || self.scroll_memory.landing().is_some()
    }

    /// Unfolds the conversation's own transcript as it was.
    fn take_up_own_look(&mut self, owed: &mut Owed) {
        let look = &mut owed.look;
        let now = self.conversation();
        let same_host = self.connected() && look.conversation.has_same_host(&now);
        if same_host && look.held {
            self.window_held = true;
        }
        // The rows are grouped as they were before any choice for a group is
        // put back, as grouping them anew hands choices on.
        if same_host && look.settled_turn == self.settled_generation {
            self.settled_folds.extend(look.settled.drain(..));
        }
        // A request that still waits has just been taken to come after the
        // newest message, as nothing said where it came.
        if !self.asked.is_empty() && (self.asked.iter()).all(|request| look.asked.contains(request))
        {
            self.asked_after.clear();
        }
        self.asked_after.extend(look.asked_after.drain(..));
        self.regroup();
        let own = std::mem::take(&mut look.own);
        add(&mut self.expanded, own.items);
        add(&mut self.unfolded, own.parts);
        add(&mut self.edits_unfolded, std::mem::take(&mut look.edits));
        if !look.turns.is_empty() {
            self.opened.edit().extend(std::mem::take(&mut look.turns));
        }
        if !look.previews.is_empty() {
            let previews = std::mem::take(&mut look.previews);
            self.kept_previews.edit().extend(previews);
        }
        self.finished_agents_shown |= look.finished_agents;
        if let Some(limit) = look.agents_limit {
            self.agents_limit = limit.max(agents::PAGE);
        }
        self.automations_unfolded |= look.automations;
        self.queue_collapsed |= look.queue_folded && !self.queue_is_empty();

        self.prepare_again();
    }

    /// The loaded item that `spot` is at. One that the agent named anew may
    /// say something else than the same one of `carried`.
    fn item_at(&self, spot: &scroll::Spot, carried: Option<&Snapshot>) -> Option<usize> {
        spot.rows().find_map(|row| {
            let row = canonical(row);
            let is_row = |item: &chat::Item| canonical(&item.id) == row;
            let index = self.snapshot.items.iter().position(|item| is_row(item))?;
            carried
                .and_then(|carried| carried.items.iter().find(|item| is_row(item)))
                .is_none_or(|old| self.is_still(old, &self.snapshot.items[index]))
                .then_some(index)
        })
    }

    /// Brings the reader back to their place in the conversation's own
    /// transcript.
    fn take_up_own_place(&mut self, owed: &mut Owed) -> OwnPlace {
        let spots = &mut owed.places.spots;
        let Some(own) = spots.iter().position(|spot| spot.agent().is_none()) else {
            return OwnPlace::Settled;
        };
        let behind = (owed.look.agent.as_deref()).is_some_and(|agent| self.lists_agent(agent));
        let carried = owed.page.as_ref().map(|carried| carried.page.as_ref());
        let Some(index) = self.item_at(&spots[own], carried) else {
            let has_it = carried.is_some_and(|page| {
                let mut rows = spots[own].rows().map(canonical);
                rows.any(|row| page.items.iter().any(|item| canonical(&item.id) == row))
            });
            if has_it
                && !spots[own].at_end()
                && let Some(carried) = owed.page.take()
            {
                let spot = spots.swap_remove(own);
                self.scroll_memory.take_up(spot.clone(), !behind);
                self.keep_carried_place(carried);
                if self.kept_place.is_some() {
                    self.show_row_of(&spot);
                    return OwnPlace::Sought;
                }
                return OwnPlace::Settled;
            }
            if self.snapshot.history_loading || !self.connected() {
                return OwnPlace::Comes;
            }
            spots.swap_remove(own);
            owed.page = None;
            return OwnPlace::Settled;
        };
        let spot = spots.swap_remove(own);
        owed.page = None;
        // At the end they had read all there was, but what was said since
        // opens as it always does.
        if spot.at_end() && self.says_more_after(index) {
            return OwnPlace::Settled;
        }
        if !spot.at_end() {
            self.show_row_of(&spot);
            if !self.window_held {
                self.defer_history_hold();
            }
        }
        self.scroll_memory.take_up(spot, !behind);
        OwnPlace::Settled
    }

    /// Unfolds what holds the first row of `spot`, which was in view.
    fn show_row_of(&mut self, spot: &scroll::Spot) {
        if let Some(index) = self.item_at(spot, None) {
            let row = self.snapshot.items[index].id.clone();
            self.open_fold_holding(&row);
        }
    }

    /// The same for the subagents. Says whether some may still be listed.
    fn take_up_agents(&mut self, owed: &mut Owed) -> bool {
        let shown = owed.look.agent.clone();
        // A saved page needn't list them all, but only the one that takes the
        // pane holds the rest up until the chat is connected.
        let (loading, connected) = (self.snapshot.history_loading, self.connected());
        let comes = |agent: &str| loading || !connected && shown.as_deref() == Some(agent);
        let mut missing = false;
        for (agent, folds) in std::mem::take(&mut owed.look.agents) {
            if self.lists_agent(&agent) {
                if !folds.items.is_empty() {
                    add(
                        self.child_expanded.entry(agent.clone()).or_default(),
                        folds.items,
                    );
                }
                if !folds.parts.is_empty() {
                    add(self.child_unfolded.entry(agent).or_default(), folds.parts);
                }
            } else if comes(&agent) {
                missing = true;
                owed.look.agents.insert(agent, folds);
            }
        }
        owed.places.spots.retain(|spot| {
            let Some(agent) = spot
                .agent()
                .filter(|agent| shown.as_deref() != Some(*agent))
            else {
                return true;
            };
            if self.lists_agent(agent) {
                self.scroll_memory.take_up(spot.clone(), false);
                return false;
            }
            missing |= comes(agent);
            comes(agent)
        });
        missing || (shown.as_deref()).is_some_and(|agent| !self.lists_agent(agent) && comes(agent))
    }

    /// Opens again what Find had opened to show its match.
    fn take_up_found(&mut self, found: Folds, turns: Vec<String>) {
        if found.is_empty() && turns.is_empty() {
            return;
        }
        let (disclosure, items, parts) = match self.selected_subagent.clone() {
            Some(child) => (
                self.child_find_disclosure.entry(child.clone()).or_default(),
                self.child_expanded.entry(child.clone()).or_default(),
                self.child_unfolded.entry(child).or_default(),
            ),
            None => {
                for turn in turns {
                    self.find_disclosure.turn(&turn, &mut self.opened);
                }
                (
                    &mut self.find_disclosure,
                    &mut self.expanded,
                    &mut self.unfolded,
                )
            }
        };
        for item in found.items {
            disclosure.item(&item, items);
        }
        for part in found.parts {
            disclosure.part(&part, parts);
        }
        self.prepare_again();
    }
}

impl Cagents {
    /// Has the conversation at `target` look as it was left, as far as it is
    /// loaded. `true` once nothing more is owed to it.
    pub(in crate::app) fn take_up_look(
        &mut self,
        target: Target,
        owed: &mut Owed,
    ) -> (bool, Task<Message>) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return (true, Task::none());
        };
        let moves = runtime.find_navigation.moves_in_sight();
        match owed.begun.replace(moves) {
            None => {
                let now = runtime.conversation();
                let provider = runtime.session.launch.provider;
                if !owed.places.conversation.continues_as(&now, provider) {
                    owed.places = Places::default();
                }
                if !owed.look.conversation.continues_as(&now, provider) {
                    owed.look = Look::default();
                }
                let keeps_rows = matches!(provider, Provider::Codex | Provider::Claude);
                owed.page = (owed.rows.take())
                    .filter(|rows| keeps_rows && rows.conversation.continues_as(&now, provider))
                    .map(|rows| rows.carried(&runtime.snapshot));
                if runtime.goes_somewhere() {
                    owed.let_them_stay();
                }
                runtime.take_up_own_look(owed);
            }
            Some(before) if before != moves => owed.let_them_stay(),
            Some(_) => {}
        }
        let mut tasks = Vec::new();
        let place = runtime.take_up_own_place(owed);
        if matches!(place, OwnPlace::Sought) {
            tasks.push(Self::await_kept_place(target));
        }
        if runtime.take_up_agents(owed) {
            return (false, Task::batch(tasks));
        }
        let look = std::mem::take(&mut owed.look);
        let agent = look.agent.filter(|agent| runtime.lists_agent(agent));
        // Behind a subagent's transcript, the window stays with their place in
        // the conversation only if asked for now: that waits for the place to
        // be drawn.
        let held = (runtime.live_window_end()).filter(|_| {
            (agent.is_some() || runtime.selected_subagent.is_some())
                && runtime.deferred_hold
                && runtime.connected()
                && !runtime.snapshot.has_later
        });
        let spot = (agent.as_deref())
            .and_then(|agent| {
                let mut spots = owed.places.spots.iter();
                spots.position(|spot| spot.agent() == Some(agent))
            })
            .map(|spot| owed.places.spots.swap_remove(spot));
        if agent.is_some() {
            tasks.push(self.show_subagent(target, agent));
        }
        if let Some(index) = held {
            tasks.push(self.chat_send(target, Command::Seek { index }, false));
        }
        if let Some((runtime, spot)) = self.chat_runtime_mut(target).zip(spot) {
            runtime.scroll_memory.take_up(spot, true);
        }
        if let Some(query) = look.find
            && let Some(reopened) = self.reopen_find(target, query, !look.find_list_away)
        {
            tasks.push(reopened);
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.take_up_found(look.found, look.found_turns);
            }
        }
        // What was just shown is no move of theirs.
        owed.begun =
            (self.chat_runtime(target)).map(|runtime| runtime.find_navigation.moves_in_sight());
        let settled = !matches!(place, OwnPlace::Comes);
        (settled, Task::batch(tasks))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        KNOWN_THREAD, answer_start, chat_runtime, chat_runtime_attempt, chat_runtime_mut,
        fixture_handle, history_app_for, presentation_text, publish, republish, scrolled,
        settle as settle_command, subagent,
    };
    use super::*;
    use crate::app::carried_state;
    use crate::model::BootId;
    use crate::workspace_widget::WorkspaceViewportEvent;
    use cagents_window_store::{CarriedState, StateStore};

    fn items(range: std::ops::Range<u32>) -> Vec<Arc<chat::Item>> {
        range
            .map(|index| presentation_text(&format!("turn/item-{index}"), &format!("{index}")))
            .collect()
    }

    fn page(snapshot: &mut Snapshot) {
        snapshot.items = items(0..40);
        snapshot.history_loading = false;
        snapshot.subagents = vec![subagent(
            "worker",
            chat::ToolStatus::Succeeded,
            items(100..110),
        )];
    }

    /// What the window that saves in `database` carries, as a process opens it.
    fn carried(app: &Cagents, database: &Path) -> carried_state::State {
        let store = StateStore::open(database, BootId::new("test")).unwrap();
        carried_state::State::open(&store, app.durable.id)
    }

    /// A window with `database` that shows a chat of [`page`].
    fn window(provider: Provider, database: &Path) -> (Cagents, CardId) {
        let (mut app, card, target, handle) = history_app_for(provider);
        // No pane is on screen until the window has a size.
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
        app.carried = carried(&app, database);
        publish(&mut app, target, &handle, page);
        settle(&mut app);
        (app, card)
    }

    /// An update that changes nothing, which hands over what did before it.
    fn settle(app: &mut Cagents) {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
    }

    /// The window is killed, and another process reads what it had on disk.
    fn killed(app: &mut Cagents, card: CardId, database: &Path) -> chat::Session {
        settle(app);
        assert!(app.carried.flush());
        std::mem::forget(std::mem::take(&mut app.carried));
        let session = chat_runtime(app, card).session.clone();
        app.cards.insert(card, CardRuntime::Loading);
        app.carried = carried(app, database);
        app.restore_carried();
        settle(app);
        session
    }

    /// The chat opens, and the daemon has what `edit` makes of it.
    fn opened(
        app: &mut Cagents,
        card: CardId,
        session: chat::Session,
        edit: impl FnOnce(&mut Snapshot),
    ) -> (Target, Arc<ClientHandle>) {
        drop(app.start_chat(card, session, chat::Intent::Restore, None, false));
        let target = chat_runtime_attempt(app, card);
        let handle = fixture_handle(app, card, Some(KNOWN_THREAD));
        republish(&handle, edit);
        answer_start(app, target, Ok(handle.clone()));
        (target, handle)
    }

    fn read_at(app: &Cagents, card: CardId, agent: Option<&str>, rows: &[&str]) {
        let memory = &chat_runtime(app, card).scroll_memory;
        memory.save_window(agent, rows);
        memory.drawn();
    }

    fn place(app: &Cagents, card: CardId, agent: Option<&str>) -> Vec<(String, f32)> {
        let reading = chat_runtime(app, card).scroll_memory.reading(agent);
        reading.map_or_else(Vec::new, |reading| {
            (reading.rows().map(|(id, at)| (id.to_owned(), at))).collect()
        })
    }

    fn database() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.sqlite3");
        (directory, database)
    }

    #[test]
    fn a_killed_windows_chat_opens_where_it_was_read_and_as_it_was_unfolded() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        read_at(&app, card, None, &["turn/item-5", "turn/item-6"]);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.expanded.edit().insert("turn/item-6".into());
        runtime.unfolded.edit().insert("turn/item-6#lines".into());
        runtime.finished_agents_shown = true;
        let left = place(&app, card, None);

        let session = killed(&mut app, card, &database);
        opened(&mut app, card, session, page);
        let runtime = chat_runtime(&app, card);
        assert_eq!(place(&app, card, None), left);
        assert_eq!(left.len(), 2);
        assert!(runtime.deferred_hold, "the window stays with the reader");
        assert_eq!(runtime.expanded, HashSet::from(["turn/item-6".to_owned()]));
        assert_eq!(
            runtime.unfolded,
            HashSet::from(["turn/item-6#lines".to_owned()])
        );
        assert!(runtime.finished_agents_shown);
    }

    #[test]
    fn a_shown_subagent_opens_at_its_place_over_the_conversations_own() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Claude, &database);
        read_at(&app, card, None, &["turn/item-5"]);
        let target = chat_runtime(&app, card).target;
        drop(app.show_subagent(target, Some("worker".into())));
        chat_runtime_mut(&mut app, card)
            .child_expanded
            .entry("worker".into())
            .or_default()
            .edit()
            .insert("turn/item-104".into());
        settle(&mut app);
        // At its top is where it would open by itself.
        let memory = &chat_runtime(&app, card).scroll_memory;
        memory.save_window_down(Some("worker"), &["turn/item-103"], 300.0);
        memory.drawn();
        let left = [None, Some("worker")].map(|agent| place(&app, card, agent));

        let session = killed(&mut app, card, &database);
        // Subagents are listed only once the conversation has been read back.
        let (target, handle) = opened(&mut app, card, session, |snapshot| {
            page(snapshot);
            snapshot.subagents.clear();
            snapshot.history_loading = true;
        });
        assert_eq!(chat_runtime(&app, card).selected_subagent, None);
        publish(&mut app, target, &handle, page);
        settle(&mut app);
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.selected_subagent.as_deref(), Some("worker"));
        assert_eq!(
            [None, Some("worker")].map(|agent| place(&app, card, agent)),
            left
        );
        assert!(runtime.child_expanded["worker"].contains("turn/item-104"));
    }

    #[test]
    fn find_opens_with_its_text_and_what_it_unfolded_closes_with_it() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        let target = chat_runtime(&app, card).target;
        drop(app.open_find(target));
        drop(app.find_typed(target, "needle".into()));
        let runtime = chat_runtime_mut(&mut app, card);
        (runtime.find_disclosure).item("turn/item-7", &mut runtime.expanded);
        runtime.expanded.edit().insert("turn/item-8".into());

        let session = killed(&mut app, card, &database);
        opened(&mut app, card, session, page);
        let runtime = chat_runtime_mut(&mut app, card);
        assert_eq!(runtime.find.as_deref(), Some("needle"));
        assert!(runtime.find_navigation.lists_matches());
        assert!(runtime.expanded.contains("turn/item-7"));
        runtime.restore_find_disclosures();
        assert_eq!(runtime.expanded, HashSet::from(["turn/item-8".to_owned()]));
    }

    #[test]
    fn nothing_comes_back_in_another_conversation() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        read_at(&app, card, None, &["turn/item-5"]);
        (chat_runtime_mut(&mut app, card).expanded.edit()).insert("turn/item-6".into());

        let session = killed(&mut app, card, &database);
        opened(&mut app, card, session, |snapshot| {
            page(snapshot);
            snapshot.session_id = Some("another".into());
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.expanded.is_empty());
        assert!(runtime.scroll_memory.reading(None).is_none());
    }

    /// Its items are counted anew by each background service.
    #[test]
    fn an_agent_whose_items_are_counted_comes_back_only_to_the_same_service() {
        for same in [true, false] {
            let (_directory, database) = database();
            let (mut app, card) = window(Provider::Omp, &database);
            read_at(&app, card, None, &["turn/item-5"]);
            if !same {
                let runtime = chat_runtime_mut(&mut app, card);
                let proof = runtime.session.proof.as_mut().unwrap();
                proof.host_incarnation = "ended".to_owned().into();
                settle(&mut app);
                chat_runtime(&app, card).scroll_memory.drawn();
            }
            let session = killed(&mut app, card, &database);
            opened(&mut app, card, session, page);
            assert_eq!(place(&app, card, None).is_empty(), !same);
        }
    }

    #[test]
    fn a_chat_nobody_opened_keeps_its_look_for_the_process_after() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        read_at(&app, card, None, &["turn/item-5"]);
        let left = place(&app, card, None);
        let session = killed(&mut app, card, &database);
        assert!(app.carried.flush());
        std::mem::forget(std::mem::take(&mut app.carried));
        app.carried = carried(&app, &database);
        app.restore_carried();
        opened(&mut app, card, session, page);
        assert_eq!(place(&app, card, None), left);
    }

    #[test]
    fn a_reader_who_went_back_to_the_end_stays_there() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        read_at(&app, card, None, &["turn/item-5"]);
        let memory = &chat_runtime(&app, card).scroll_memory;
        memory.clear();
        memory.drawn();
        let session = killed(&mut app, card, &database);
        opened(&mut app, card, session, page);
        assert!(
            chat_runtime(&app, card)
                .scroll_memory
                .reading(None)
                .is_none()
        );
    }

    #[test]
    fn a_reader_at_the_end_is_brought_back_there_unless_more_was_said() {
        for more in [false, true] {
            let (_directory, database) = database();
            let (mut app, card) = window(Provider::Codex, &database);
            read_at(&app, card, None, &["turn/item-38", "turn/item-39"]);
            let memory = &chat_runtime(&app, card).scroll_memory;
            memory.request_edge(None, scroll::Edge::End);
            memory.drawn();

            let session = killed(&mut app, card, &database);
            opened(&mut app, card, session, |snapshot| {
                page(snapshot);
                if more {
                    snapshot.items.extend(items(40..41));
                }
            });
            let runtime = chat_runtime(&app, card);
            let edge = runtime.scroll_memory.edge(None);
            assert_eq!(edge, (!more).then_some(scroll::Edge::End));
            assert!(!runtime.deferred_hold, "the window follows the end");
        }
    }

    #[test]
    fn a_place_waits_for_its_messages_unless_the_reader_goes_on() {
        for goes_on in [false, true] {
            let (_directory, database) = database();
            // An agent without carried rows waits for its messages to load.
            let (mut app, card) = window(Provider::Omp, &database);
            read_at(&app, card, None, &["turn/item-5"]);
            let left = place(&app, card, None);
            let target = chat_runtime(&app, card).target;
            drop(app.show_subagent(target, Some("worker".into())));

            let session = killed(&mut app, card, &database);
            let (target, handle) = opened(&mut app, card, session, |snapshot| {
                page(snapshot);
                snapshot.items.drain(..20);
                snapshot.subagents.clear();
                snapshot.history_loading = true;
            });
            assert!(place(&app, card, None).is_empty());
            // Looking at another chat meanwhile is no move in this one.
            for visible in [false, true] {
                let runtime = chat_runtime_mut(&mut app, card);
                runtime.set_visible(visible).unwrap();
            }
            if goes_on {
                chat_runtime(&app, card).find_navigation.reader_moved();
            }
            publish(&mut app, target, &handle, page);
            settle(&mut app);
            let (left, shown) = match goes_on {
                false => (left, Some("worker")),
                true => (Vec::new(), None),
            };
            assert_eq!(place(&app, card, None), left);
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.selected_subagent.as_deref(), shown);
        }
    }

    #[test]
    fn a_closed_chat_leaves_nothing_behind() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        read_at(&app, card, None, &["turn/item-5"]);
        chat_runtime_mut(&mut app, card).finished_agents_shown = true;
        settle(&mut app);
        let on_disk = |app: &Cagents| {
            assert!(app.carried.flush());
            let state = CarriedState::read(&database).unwrap();
            ["chat.places", "chat.look", "chat.rows"].map(|facet| state.cards(facet))
        };
        assert_eq!(on_disk(&app), [vec![card], vec![card], vec![card]]);

        app.teardown_removed_card(card);
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|pane| pane.id != card);
        settle(&mut app);
        assert_eq!(on_disk(&app), [vec![], vec![], vec![]]);
    }

    /// What a chat ran with is there for the window's next process, for while
    /// the chat's agent doesn't run, and goes when the chat is closed.
    #[test]
    fn a_killed_windows_chat_still_says_what_it_ran_with() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Claude, &database);
        let runtime = chat_runtime(&app, card);
        let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.capabilities.permission_modes = vec!["plan".into()];
            snapshot.permission_mode = Some("plan".into());
        });
        let ran = chat_runtime(&app, card).known_run();
        assert!(ran.is_some());

        let session = killed(&mut app, card, &database);
        opened(&mut app, card, session, |snapshot| {
            page(snapshot);
            snapshot.ready = false;
            snapshot.exited = true;
        });
        settle(&mut app);
        assert_eq!(chat_runtime(&app, card).known_run(), ran);

        let on_disk = |app: &Cagents| {
            assert!(app.carried.flush());
            let state = CarriedState::read(&database).unwrap();
            state.cards("chat.last_run")
        };
        assert_eq!(on_disk(&app), [card]);
        app.teardown_removed_card(card);
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|pane| pane.id != card);
        settle(&mut app);
        assert!(on_disk(&app).is_empty());
    }

    fn long_id(index: u32) -> String {
        format!("turn-{}/item-{index}", index / 4)
    }

    fn long_items(range: std::ops::Range<u32>) -> Vec<Arc<chat::Item>> {
        range
            .map(|index| {
                presentation_text(
                    &long_id(index),
                    &format!("Message {index} of turn {}", index / 4),
                )
            })
            .collect()
    }

    fn replace_daemon(session: &mut chat::Session) {
        if let Some(proof) = session.proof.as_mut() {
            proof.host_incarnation = "replacement".to_owned().into();
        }
    }

    fn found_at(index: u64) -> kept_place::Answer {
        Ok(Some(Box::new(chat::find::Found {
            matches: Vec::new(),
            start: 0,
            end: 0,
            next: chat::find::Place::default(),
            known: Some(index),
            newest: None,
            since: None,
            done: true,
            earlier: chat::find::Earlier::None,
            words: false,
        })))
    }

    #[test]
    fn a_replaced_daemon_shows_carried_rows_until_the_place_loads() {
        for provider in [Provider::Codex, Provider::Claude] {
            let (_directory, database) = database();
            let (mut app, card) = window(provider, &database);
            let target = chat_runtime(&app, card).target;
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.items = long_items(200..328);
                snapshot.has_earlier = true;
                snapshot.has_later = false;
                snapshot.history_loading = false;
                snapshot.history.before = 200;
            });
            read_at(&app, card, None, &[&long_id(205), &long_id(206)]);
            let left = place(&app, card, None);

            let mut session = killed(&mut app, card, &database);
            replace_daemon(&mut session);
            let (target, handle) = opened(&mut app, card, session, |snapshot| {
                snapshot.items = long_items(500..520);
                snapshot.has_earlier = true;
                snapshot.has_later = false;
                snapshot.history_loading = false;
                snapshot.history.before = 0;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.kept_place.is_some(), "{provider:?}");
            assert_eq!(runtime.snapshot.items.len(), 31, "{provider:?}");
            assert_eq!(runtime.snapshot.items[0].id, long_id(200));
            assert_eq!(runtime.snapshot.items.last().unwrap().id, long_id(230));
            assert!(runtime.snapshot.has_earlier && runtime.snapshot.has_later);
            assert_eq!(place(&app, card, None), left);
            assert!(!runtime.can_page());

            drop(app.handle_chat_ui(Action::SeekKeptPlace(target, None)));
            drop(app.handle_chat_ui(Action::SeekKeptPlace(target, Some(found_at(205)))));
            assert!(
                chat_runtime(&app, card)
                    .commands
                    .repeats(&Command::Seek { index: 205 })
            );
            settle_command(&mut app, card, Ok(()));
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.items = long_items(150..278);
                snapshot.has_earlier = true;
                snapshot.has_later = true;
                snapshot.history_loading = false;
                snapshot.history.before = 150;
            });
            let runtime = chat_runtime(&app, card);
            assert!(runtime.kept_place.is_none(), "{provider:?}");
            assert_eq!(runtime.snapshot.items.len(), 128);
            assert_eq!(runtime.snapshot.items[0].id, long_id(150));
            assert_eq!(place(&app, card, None), left);
            assert!(runtime.window_held && runtime.can_page());
        }
    }

    #[test]
    fn carried_rows_yield_and_are_forgotten_when_the_reader_goes_to_the_end() {
        type Leave = fn(&mut Cagents, Target);
        let ways: [(&str, u32, Leave); 3] = [
            ("latest", 328, |app, target| {
                drop(app.handle_chat_ui(Action::Latest(target)));
            }),
            ("send", 328, |app, target| {
                drop(app.follow_sent_message(target));
            }),
            ("scroll_past_end", 220, |app, target| {
                scrolled(
                    app,
                    target,
                    view::Scroll::new(600.0, 1000.0, 400.0),
                    Some(view::Page::Newer),
                );
            }),
        ];
        for (label, end, leave) in ways {
            let (_directory, database) = database();
            let (mut app, card) = window(Provider::Codex, &database);
            let target = chat_runtime(&app, card).target;
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.items = long_items(200..end);
                snapshot.has_earlier = true;
                snapshot.has_later = false;
                snapshot.history_loading = false;
                snapshot.history.before = 200;
            });
            read_at(&app, card, None, &[&long_id(205), &long_id(206)]);

            let mut session = killed(&mut app, card, &database);
            replace_daemon(&mut session);
            let (target, _handle) = opened(&mut app, card, session, |snapshot| {
                snapshot.items = long_items(500..520);
                snapshot.has_earlier = true;
                snapshot.has_later = false;
                snapshot.history_loading = false;
                snapshot.history.before = 0;
            });
            assert!(chat_runtime(&app, card).kept_place.is_some(), "{label}");

            leave(&mut app, target);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.kept_place.is_none(), "{label}");
            assert_eq!(runtime.snapshot.items[0].id, long_id(500), "{label}");
            settle(&mut app);
            assert!(app.carried.flush());
            let state = CarriedState::read(&database).unwrap();
            assert!(state.cards("chat.rows").is_empty(), "{label}");
        }
    }

    #[test]
    fn a_normal_reload_with_the_place_already_loaded_uses_live_rows() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        read_at(&app, card, None, &["turn/item-5", "turn/item-6"]);
        let left = place(&app, card, None);

        let session = killed(&mut app, card, &database);
        assert_eq!(
            CarriedState::read(&database).unwrap().cards("chat.rows"),
            vec![card]
        );
        opened(&mut app, card, session, |snapshot| {
            page(snapshot);
            snapshot.items[10] = presentation_text("turn/item-10", "Live update");
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.kept_place.is_none());
        assert_eq!(place(&app, card, None), left);
        assert_eq!(runtime.snapshot.items.len(), 40);
        assert!(matches!(
            &runtime.snapshot.items[10].content,
            ItemContent::Text { text, .. } if text == "Live update"
        ));
    }

    #[test]
    fn a_codex_reused_id_with_different_content_lands_on_the_real_row() {
        let (_directory, database) = database();
        let (mut app, card) = window(Provider::Codex, &database);
        let target = chat_runtime(&app, card).target;
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.items = long_items(200..240);
            snapshot.has_earlier = false;
            snapshot.has_later = false;
            snapshot.history_loading = false;
        });
        read_at(&app, card, None, &[&long_id(205)]);

        let mut session = killed(&mut app, card, &database);
        replace_daemon(&mut session);
        opened(&mut app, card, session, |snapshot| {
            let mut read = long_items(200..204);
            read.push(presentation_text(&long_id(205), "Something else"));
            read.push(presentation_text(
                "turn-51/item-7",
                "Message 205 of turn 51",
            ));
            read.extend(long_items(208..240));
            snapshot.items = read;
            snapshot.has_earlier = false;
            snapshot.has_later = false;
            snapshot.history_loading = false;
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.kept_place.is_none());
        assert!(runtime.scroll_memory.goes_to("turn-51/item-7"));
    }

    #[test]
    fn carried_look_without_rows_and_partial_rows_json_remain_compatible() {
        let look: Look = serde_json::from_str(r#"{"finished_agents":true}"#).unwrap();
        assert!(look.finished_agents);
        assert!(Owed::new(None, None, Some(Rows::default())).is_none());
        assert!(Owed::new(None, Some(look), None).is_some());

        let empty: Rows = serde_json::from_str("{}").unwrap();
        assert!(empty.page(&Snapshot::default()).items.is_empty());

        let valid = serde_json::to_string(&presentation_text("msg-1", "Kept")).unwrap();
        let json = format!(
            r#"{{"items":[{valid},{{"id":"msg-2","role":"Assistant","content":{{"FutureKind":{{"x":1}}}}}}],"before":12,"has_earlier":true,"unknown_future_field":true}}"#
        );
        let rows: Rows = serde_json::from_str(&json).unwrap();
        let now = Snapshot {
            session_id: Some("thread-1".into()),
            ..Snapshot::default()
        };
        let page = rows.page(&now);
        assert_eq!(page.session_id.as_deref(), Some("thread-1"));
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "msg-1");
        assert_eq!(page.history.before, 12);
        assert!(page.has_earlier);
        assert!(page.has_later);
    }
}
