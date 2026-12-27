//! The conversation's items as a reader that follows all of it sees them:
//! each item whose content changed since it last asked, whole rather than
//! paged or excerpted for the view. The Work tracker reads a conversation
//! cagents is the client of this way, whether or not anything shows it.
//!
//! Following leaves the presented window alone: it neither moves nor
//! refreshes the window, nor consumes the changes the next presentation is
//! computed from.

use super::{Store, StoreError};
use crate::chat::{Item, ItemContent};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The newest items a read that starts again serves.
const FIRST_ITEMS: usize = 256;
/// Changed items remembered between reads, besides those a read left waiting;
/// past this many, the next read starts again from the newest items.
const REMEMBERED: usize = 4096;
/// The most of one body served: its start and its end, where a command
/// prints what it made. The middle of a longer one is left out.
const BODY_BYTES: usize = 1024 * 1024;
/// The most of all bodies one read serves; the rest waits for the next. A
/// helper's answer has to hold them however much escaping lengthens them.
const READ_BYTES: usize = 4 * 1024 * 1024;

/// What has changed since the follower last read.
#[derive(Debug, Default)]
pub(super) enum Following {
    /// Nothing follows the conversation, so nothing is remembered.
    #[default]
    Not,
    Changed {
        ids: HashSet<String>,
        /// The most of them remembered.
        most: usize,
    },
    /// More changed than is remembered.
    Lost,
}

impl Following {
    /// Remembers what changes from now on, besides the `ids` that wait to be
    /// served.
    fn from(ids: HashSet<String>) -> Self {
        Self::Changed {
            most: ids.len() + REMEMBERED,
            ids,
        }
    }

    pub(super) fn changed(&mut self, id: &str) {
        if let Self::Changed { ids, most } = self {
            ids.insert(id.to_owned());
            if ids.len() > *most {
                *self = Self::Lost;
            }
        }
    }
}

/// One read of what changed in the conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unread {
    /// Changed items, oldest first, with whole bodies up to a bound.
    pub items: Vec<Item>,
    /// This read started from the newest items rather than from what
    /// changed: the first read of a conversation not followed from its
    /// start, or one after more changed than was remembered.
    pub restarted: bool,
    /// The conversation has items older than any this read served that the
    /// follower may never have been served: ones a restarted read left
    /// out, or history the provider has not given cagents.
    pub has_earlier: bool,
    /// The newest item in the conversation, the only one still written to.
    pub newest: Option<String>,
    /// Items asked for again that the conversation no longer has.
    pub gone: Vec<String>,
    /// More items are waiting after this bounded read.
    pub more: bool,
}

impl Store {
    /// Remembers every change from now on, so the first read serves all of
    /// them rather than starting from the newest items.
    pub(in crate::chat::runtime) fn follow(&mut self) {
        if matches!(self.following, Following::Not) {
            self.following = Following::from(HashSet::new());
        }
    }

    /// The items changed since the last call, or the newest ones when no
    /// change was remembered, together with the items `again` names. Unserved
    /// changes carry over to the next read. The caller passes any items it
    /// still needs again. A read that fails forgets nothing.
    pub(in crate::chat::runtime) fn unread(&mut self, again: &[String]) -> Result<Unread, String> {
        let started = std::time::Instant::now();
        // Streamed prose waits for its next part before it is stored.
        self.flush_pending().map_err(|error| error.to_string())?;
        let mut budget = READ_BYTES;
        let mut remaining = HashSet::new();
        let unread = self
            .read_following(again, &mut budget, &mut remaining)
            .map_err(|error| error.to_string())?;
        self.following = Following::from(remaining);
        if !unread.items.is_empty() {
            tracing::debug!(
                items = unread.items.len(),
                bytes = READ_BYTES - budget,
                restarted = unread.restarted,
                micros = started.elapsed().as_micros() as u64,
                "served a conversation's follower"
            );
        }
        Ok(unread)
    }

    /// [`Self::unread`], for a follower in another process that `received` so
    /// many reads. A read is served only once, so one that has received none,
    /// or that a read never reached, starts over with the whole conversation.
    pub(in crate::chat::runtime) fn unread_after(
        &mut self,
        received: u64,
        again: &[String],
    ) -> Result<Unread, String> {
        if received == 0 || received != self.unread_served {
            let ids = self.ids().map_err(|error| error.to_string())?;
            self.following = Following::from(ids);
        }
        let unread = self.unread(again)?;
        self.unread_served = received.saturating_add(1);
        Ok(unread)
    }

    fn ids(&self) -> Result<HashSet<String>, StoreError> {
        Ok(self
            .db
            .prepare_cached("SELECT id FROM items")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<HashSet<String>, _>>()?)
    }

    fn read_following(
        &self,
        again: &[String],
        budget: &mut usize,
        remaining: &mut HashSet<String>,
    ) -> Result<Unread, StoreError> {
        let mut unread = Unread {
            has_earlier: self.provider_earlier,
            ..Unread::default()
        };
        let ids = match &self.following {
            Following::Changed { ids: changed, .. } => {
                let mut ordered = Vec::with_capacity(changed.len() + again.len());
                for id in changed {
                    if let Some(ordinal) = self.ordinal(id)? {
                        ordered.push((ordinal, id.clone()));
                    }
                }
                for id in again {
                    if changed.contains(id) {
                        continue;
                    }
                    match self.ordinal(id)? {
                        Some(ordinal) => ordered.push((ordinal, id.clone())),
                        None => unread.gone.push(id.clone()),
                    }
                }
                ordered.sort();
                ordered
            }
            Following::Not | Following::Lost => {
                unread.restarted = true;
                let mut newest = self
                    .db
                    .prepare_cached("SELECT ordinal,id FROM items ORDER BY ordinal DESC LIMIT ?1")?
                    .query_map([FIRST_ITEMS as i64 + 1], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<Result<Vec<(i64, String)>, _>>()?;
                unread.has_earlier |= newest.len() > FIRST_ITEMS;
                newest.truncate(FIRST_ITEMS);
                newest.reverse();
                let served = newest.iter().map(|(_, id)| id).collect::<HashSet<_>>();
                for id in again {
                    if !served.contains(id) && self.ordinal(id)?.is_none() {
                        unread.gone.push(id.clone());
                    }
                }
                newest
            }
        };
        let mut left = false;
        for (_, id) in ids {
            if !left {
                match self.whole(&id, budget)? {
                    Some(item) => {
                        unread.items.push(item);
                        continue;
                    }
                    None => left = true,
                }
            }
            // Only the unread portion of the original change set carries
            // over. The caller can ask again for additional items.
            if !matches!(&self.following, Following::Changed { ids, .. } if !ids.contains(&id)) {
                remaining.insert(id);
            }
        }
        unread.more = left;
        unread.newest = self
            .db
            .prepare_cached("SELECT id FROM items ORDER BY ordinal DESC LIMIT 1")?
            .query_row([], |row| row.get(0))
            .optional()?;
        Ok(unread)
    }

    /// The item `id` with its bodies, or `None` when they do not fit what is
    /// left of `budget`. The first item of a read is served whatever it costs.
    fn whole(&self, id: &str, budget: &mut usize) -> Result<Option<Item>, StoreError> {
        let Some((metadata, len0, len1)) = self
            .db
            .prepare_cached("SELECT metadata,len0,len1 FROM items WHERE id=?1")?
            .query_row(params![id], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i64>(1)? as usize,
                    row.get::<_, i64>(2)? as usize,
                ))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let mut item: Item = postcard::from_bytes(&metadata)
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        // A patch's paths are in the item itself; neither a patch nor an
        // image says anything more about the work.
        let (len0, len1) = match &item.content {
            ItemContent::Text { .. }
            | ItemContent::Delivery { .. }
            | ItemContent::Command { .. } => (len0, 0),
            ItemContent::Tool { .. } => (len0, len1),
            ItemContent::Changes { .. }
            | ItemContent::WebSearch { .. }
            | ItemContent::Image { .. } => (0, 0),
        };
        let cost = metadata.len() + len0.min(BODY_BYTES) + len1.min(BODY_BYTES);
        if cost > *budget && *budget < READ_BYTES {
            return Ok(None);
        }
        *budget = budget.saturating_sub(cost);
        let body0 = self.body(id, 0, len0)?;
        let body1 = self.body(id, 1, len1)?;
        match &mut item.content {
            ItemContent::Text { text, .. } => *text = body0,
            ItemContent::Delivery { body, .. } => *body = body0,
            ItemContent::Command { output, .. } => *output = body0,
            ItemContent::Tool { input, output, .. } => {
                *input = body0;
                *output = body1;
            }
            ItemContent::Changes { .. }
            | ItemContent::WebSearch { .. }
            | ItemContent::Image { .. } => {}
        }
        Ok(Some(item))
    }

    /// One field's bytes, or its start and end when it is longer than
    /// `BODY_BYTES`, cut between characters.
    fn body(&self, id: &str, field: i64, length: usize) -> Result<String, StoreError> {
        let bytes = if length <= BODY_BYTES {
            self.field(id, field, 0, length)?
        } else {
            let head = self.boundary(id, field, BODY_BYTES / 2)?;
            let tail = self.boundary(id, field, length - BODY_BYTES / 2)?;
            let mut bytes = self.field(id, field, 0, head)?;
            bytes.extend_from_slice(b"\n");
            bytes.extend(self.field(id, field, tail, length)?);
            bytes
        };
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{CommandAction, Event, Role, ToolStatus};

    fn command(id: &str, output: &str, status: ToolStatus) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: String::new(),
                command: "gh pr create --fill".into(),
                working_directory: "/repo".into(),
                action: CommandAction::Run,
                status,
                exit_code: None,
                duration_ms: None,
                output: output.into(),
            },
            started_at: None,
            at: None,
        }
    }

    fn ids(unread: &Unread) -> Vec<&str> {
        unread.items.iter().map(|item| item.id.as_str()).collect()
    }

    #[test]
    fn a_first_read_serves_the_newest_items_and_later_ones_only_what_changed() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        for index in 0..FIRST_ITEMS + 2 {
            store
                .apply(Event::Item(command(
                    &format!("c{index}"),
                    "",
                    ToolStatus::Succeeded,
                )))
                .unwrap();
        }
        let first = store.unread(&[]).unwrap();
        assert!(first.restarted && first.has_earlier);
        assert_eq!(first.items.len(), FIRST_ITEMS);
        assert_eq!(first.items[0].id, "c2");
        assert_eq!(
            first.newest.as_deref(),
            Some(format!("c{}", FIRST_ITEMS + 1).as_str())
        );

        assert!(store.unread(&[]).unwrap().items.is_empty());
        store
            .apply(Event::Item(command("new", "", ToolStatus::Running)))
            .unwrap();
        store
            .apply(Event::OutputDelta {
                id: "new".into(),
                offset: 0,
                delta: "https://github.com/o/r/pull/7".into(),
            })
            .unwrap();
        let changed = store.unread(&[]).unwrap();
        assert!(!changed.restarted && !changed.has_earlier);
        assert_eq!(ids(&changed), ["new"]);
        assert!(matches!(&changed.items[0].content,
            ItemContent::Command { output, .. } if output == "https://github.com/o/r/pull/7"));
        // Asked for again, an unchanged item is served again.
        assert_eq!(ids(&store.unread(&["c5".into()]).unwrap()), ["c5"]);
    }

    #[test]
    fn following_leaves_the_presented_window_and_its_changes_alone() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(command("a", "", ToolStatus::Succeeded)))
            .unwrap();
        store.window().unwrap();
        store.unread(&[]).unwrap();
        store
            .apply(Event::Item(command("b", "", ToolStatus::Succeeded)))
            .unwrap();
        assert_eq!(ids(&store.unread(&[]).unwrap()), ["b"]);
        assert!(store.dirty);
        assert!(
            store
                .changed
                .as_ref()
                .is_some_and(|changed| changed.contains("b"))
        );
    }

    #[test]
    fn a_long_body_is_served_by_its_start_and_its_end() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let output = format!(
            "start\n{}\nhttps://github.com/o/r/pull/9\n",
            "é".repeat(BODY_BYTES)
        );
        store
            .apply(Event::Item(command("long", &output, ToolStatus::Succeeded)))
            .unwrap();
        let unread = store.unread(&[]).unwrap();
        let ItemContent::Command { output: served, .. } = &unread.items[0].content else {
            panic!("{unread:?}");
        };
        // Each cut moves back to the start of a character, of up to 4 bytes.
        assert!(served.len() <= BODY_BYTES + 1 + 3, "{}", served.len());
        assert!(served.starts_with("start\n"));
        assert!(served.ends_with("https://github.com/o/r/pull/9\n"));
        assert!(!served.contains('\u{fffd}'));
    }

    #[test]
    fn a_conversation_followed_from_its_start_is_served_whole() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.follow();
        for index in 0..FIRST_ITEMS + 2 {
            store
                .apply(Event::Item(command(
                    &format!("c{index}"),
                    "",
                    ToolStatus::Succeeded,
                )))
                .unwrap();
        }
        let first = store.unread(&[]).unwrap();
        assert!(!first.restarted && !first.has_earlier);
        assert_eq!(first.items.len(), FIRST_ITEMS + 2);
        assert_eq!(first.items[0].id, "c0");
    }

    #[test]
    fn a_restarted_read_over_budget_leaves_the_newer_items_for_the_next() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let big = "x".repeat(BODY_BYTES);
        let count = READ_BYTES / BODY_BYTES + 2;
        for index in 0..count {
            store
                .apply(Event::Item(command(
                    &format!("b{index}"),
                    &big,
                    ToolStatus::Succeeded,
                )))
                .unwrap();
        }
        let first = store.unread(&[]).unwrap();
        assert!(first.restarted);
        // Nothing older than what was served was left out.
        assert!(!first.has_earlier);
        assert_eq!(first.items[0].id, "b0");
        assert!(first.items.len() < count);
        assert!(first.more);
        let rest = store.unread(&[]).unwrap();
        assert!(!rest.more);
        assert!(!rest.restarted && !rest.has_earlier);
        assert_eq!(first.items.len() + rest.items.len(), count);
        assert_eq!(
            rest.items.last().map(|item| item.id.as_str()),
            Some(format!("b{}", count - 1).as_str())
        );
    }

    #[test]
    fn a_read_that_fails_forgets_nothing() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.follow();
        store
            .apply(Event::Item(command("a", "out", ToolStatus::Succeeded)))
            .unwrap();
        store
            .db
            .execute_batch("ALTER TABLE chunks RENAME TO kept")
            .unwrap();
        assert!(store.unread(&[]).is_err());
        store
            .db
            .execute_batch("ALTER TABLE kept RENAME TO chunks")
            .unwrap();
        assert_eq!(ids(&store.unread(&[]).unwrap()), ["a"]);

        // A read that was to start again still does.
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store
            .apply(Event::Item(command("a", "out", ToolStatus::Succeeded)))
            .unwrap();
        store
            .db
            .execute_batch("ALTER TABLE chunks RENAME TO kept")
            .unwrap();
        assert!(store.unread(&[]).is_err());
        store
            .db
            .execute_batch("ALTER TABLE kept RENAME TO chunks")
            .unwrap();
        let unread = store.unread(&[]).unwrap();
        assert!(unread.restarted);
        assert_eq!(ids(&unread), ["a"]);
    }

    #[test]
    fn an_item_asked_for_again_that_is_gone_is_named() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.follow();
        store
            .apply(Event::Item(command("a", "", ToolStatus::Succeeded)))
            .unwrap();
        let unread = store.unread(&["a".into(), "missing".into()]).unwrap();
        assert_eq!(ids(&unread), ["a"]);
        assert_eq!(unread.gone, ["missing"]);
    }

    #[test]
    fn a_read_that_runs_out_of_budget_leaves_the_rest_for_the_next() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.unread(&[]).unwrap();
        let big = "x".repeat(BODY_BYTES);
        let count = READ_BYTES / BODY_BYTES + 2;
        for index in 0..count {
            store
                .apply(Event::Item(command(
                    &format!("b{index}"),
                    &big,
                    ToolStatus::Succeeded,
                )))
                .unwrap();
        }
        let first = store.unread(&[]).unwrap();
        assert!(first.items.len() < count);
        assert!(first.more);
        let rest = store.unread(&[]).unwrap();
        assert!(!rest.more);
        assert_eq!(first.items.len() + rest.items.len(), count);
        assert_eq!(
            rest.items.last().map(|item| item.id.as_str()),
            Some(format!("b{}", count - 1).as_str())
        );
    }

    #[test]
    fn deferred_repeats_do_not_consume_the_change_budget() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        let big = "x".repeat(BODY_BYTES);
        let big_items = READ_BYTES / BODY_BYTES;
        for index in 0..big_items {
            store
                .apply(Event::Item(command(
                    &format!("big-{index}"),
                    &big,
                    ToolStatus::Succeeded,
                )))
                .unwrap();
        }
        let again: Vec<_> = (0..big_items)
            .map(|index| format!("held-{index}"))
            .collect();
        for id in &again {
            store
                .apply(Event::Item(command(id, "", ToolStatus::Succeeded)))
                .unwrap();
        }
        store.follow();
        for id in (0..big_items).map(|index| format!("big-{index}")) {
            store
                .apply(Event::OutputDelta {
                    id,
                    offset: big.len(),
                    delta: ".".into(),
                })
                .unwrap();
        }
        for index in big_items..REMEMBERED {
            store
                .apply(Event::Item(command(
                    &format!("new-{index}"),
                    "",
                    ToolStatus::Succeeded,
                )))
                .unwrap();
        }

        let first = store.unread(&again).unwrap();
        assert!(first.more);
        assert!(first.items.iter().all(|item| item.id.starts_with("big-")));
        let rest = store.unread(&again).unwrap();
        assert!(!rest.more && !rest.restarted && !rest.has_earlier);
        assert_eq!(
            first.items.len() + rest.items.len(),
            REMEMBERED + again.len()
        );
        assert!(
            again
                .iter()
                .all(|id| rest.items.iter().any(|item| &item.id == id))
        );
    }

    /// A daemon that takes over a helper has read nothing of what the one
    /// before it was served.
    #[test]
    fn a_new_follower_is_served_the_whole_conversation() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.follow();
        let count = REMEMBERED + 1;
        let item = |index| command(&format!("c{index}"), "", ToolStatus::Succeeded);
        for index in 0..count {
            store.apply(Event::Item(item(index))).unwrap();
        }
        for _ in 0..2 {
            let first = store.unread_after(0, &[]).unwrap();
            assert!(!first.restarted && !first.has_earlier && !first.more);
            assert_eq!(first.items.len(), count);
            assert_eq!(first.items[0].id, "c0");
            assert!(store.unread_after(1, &[]).unwrap().items.is_empty());
            store.apply(Event::Item(item(7))).unwrap();
            assert_eq!(ids(&store.unread_after(2, &[]).unwrap()), ["c7"]);
        }
    }

    #[test]
    fn a_follower_that_a_read_never_reached_is_served_it_again() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.follow();
        let item = |id| Event::Item(command(id, "", ToolStatus::Succeeded));
        store.apply(item("a")).unwrap();
        store.unread_after(0, &[]).unwrap();
        store.apply(item("b")).unwrap();
        assert_eq!(ids(&store.unread_after(1, &[]).unwrap()), ["b"]);
        // Its answer was lost, so the follower still counts one.
        assert_eq!(ids(&store.unread_after(1, &[]).unwrap()), ["a", "b"]);
        store.apply(item("c")).unwrap();
        assert_eq!(ids(&store.unread_after(2, &[]).unwrap()), ["c"]);
    }

    /// What waits to be served doesn't use up what is remembered besides.
    #[test]
    fn a_long_conversation_goes_on_while_it_is_served() {
        let mut store = Store::at(std::env::temp_dir()).unwrap();
        store.follow();
        let big = "x".repeat(BODY_BYTES);
        let large = READ_BYTES / BODY_BYTES + 1;
        for index in 0..large {
            let item = command(&format!("b{index}"), &big, ToolStatus::Succeeded);
            store.apply(Event::Item(item)).unwrap();
        }
        let add = |store: &mut Store, ids: std::ops::Range<usize>| {
            for index in ids {
                let item = command(&format!("c{index}"), "", ToolStatus::Succeeded);
                store.apply(Event::Item(item)).unwrap();
            }
        };
        add(&mut store, 0..REMEMBERED);
        let first = store.unread_after(0, &[]).unwrap();
        assert!(first.more);
        add(&mut store, REMEMBERED..REMEMBERED + 2);
        let rest = store.unread_after(1, &[]).unwrap();
        assert!(!rest.more && !rest.restarted && !rest.has_earlier);
        assert_eq!(first.items.len() + rest.items.len(), large + REMEMBERED + 2);
    }
}
