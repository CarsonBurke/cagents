//! Windows of a saved conversation for a reader who already holds one from
//! elsewhere, as what a chat left when its agent stopped. The rows they hold
//! say where they are, so nothing is remembered between two of them.
use super::{Cursor, Reading, Store, WINDOW_ITEMS, Window};

/// Which way a page goes from the rows a reader holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::chat::runtime) enum Turn {
    Earlier,
    Later,
}

impl Store {
    pub(in crate::chat::runtime) fn len(&self) -> u64 {
        self.item_count
    }

    /// How many items come before the one `row` shows, or shows a part of.
    pub(in crate::chat::runtime) fn index_of(&self, row: &str) -> Result<Option<u64>, String> {
        let Some((ordinal, _)) = self.place(row)? else {
            return Ok(None);
        };
        self.db
            .query_row(
                "SELECT COUNT(*) FROM items WHERE ordinal<?1",
                [ordinal],
                |row| row.get(0),
            )
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// The IDs of up to `most` items next to the one `row` shows, the nearest
    /// first. `None` where that one is not here.
    pub(in crate::chat::runtime) fn beside(
        &self,
        row: &str,
        turn: Turn,
        most: usize,
    ) -> Result<Option<Vec<String>>, String> {
        let Some((ordinal, _)) = self.place(row)? else {
            return Ok(None);
        };
        let ids = || {
            let mut ids = self.db.prepare_cached(match turn {
                Turn::Earlier => {
                    "SELECT id FROM items WHERE ordinal<?1 ORDER BY ordinal DESC LIMIT ?2"
                }
                Turn::Later => "SELECT id FROM items WHERE ordinal>?1 ORDER BY ordinal LIMIT ?2",
            })?;
            ids.query_map((ordinal, most as i64), |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        };
        ids().map(Some).map_err(|error| error.to_string())
    }

    pub(in crate::chat::runtime) fn holds_any<'a>(
        &self,
        mut rows: impl Iterator<Item = &'a str>,
    ) -> Result<bool, String> {
        rows.try_fold(false, |held, row| Ok(held || self.place(row)?.is_some()))
            .map_err(|error: super::StoreError| error.into())
    }

    /// The window one page from `rows`, which a reader holds, as the window
    /// readers share would turn to it. `None` where there is nothing further
    /// that way, or none of the rows is here.
    pub(in crate::chat::runtime) fn page_from<'a>(
        &mut self,
        rows: impl Iterator<Item = &'a str>,
        turn: Turn,
    ) -> Result<Option<Window>, String> {
        self.flush_pending()?;
        let places = rows
            .filter_map(|row| self.place(row).transpose())
            .collect::<Result<Vec<Cursor>, _>>()?;
        let (Some(&first), Some(&last)) = (places.iter().min(), places.iter().max()) else {
            return Ok(None);
        };
        let middle = places[places.len() / 2];
        self.latest();
        let window = match turn {
            Turn::Earlier => {
                // A short window grows, rather than losing its newer half.
                if places.len() < WINDOW_ITEMS / 2 {
                    self.hold_before(first, last);
                    let grown = self.window()?;
                    if self.first.is_some_and(|start| start < first) {
                        return Ok(Some(grown));
                    }
                    self.latest();
                }
                self.hold_before(first, last);
                self.slide_earlier(first, Some(middle));
                let window = self.window()?;
                self.first
                    .is_some_and(|start| start < first)
                    .then_some(window)
            }
            Turn::Later => {
                self.reading = Reading::Held { from: None };
                self.first = Some(first);
                self.middle = Some(middle);
                self.newest = Some(last);
                self.end = Some((last.0, last.1 + 1));
                self.later()?;
                let window = self.window()?;
                self.newest.is_some_and(|end| end > last).then_some(window)
            }
        };
        Ok(window)
    }

    /// Stands where a window from `first` to `last` was shown.
    fn hold_before(&mut self, first: Cursor, last: Cursor) {
        self.reading = Reading::Held { from: None };
        self.first = Some(first);
        self.newest = Some(last);
        self.end = Some((last.0, last.1 + 1));
    }

    /// The whole text `row` shows some of, by a source of this store.
    pub(in crate::chat::runtime) fn copy_source_of(
        &self,
        row: &str,
    ) -> Result<Option<crate::chat::TextCopySource>, String> {
        let item = match crate::chat::TranscriptPart::parse(row) {
            Some(part) if self.ordinal(row)?.is_none() => part.item,
            _ => row,
        };
        self.copy_parent_source(item).map_err(String::from)
    }
}
