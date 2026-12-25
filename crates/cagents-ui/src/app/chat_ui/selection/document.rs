//! Logical selection data: no widget tree, styled spans or shaped paragraphs.
//!
//! The existing clipboard formatter consumes this same block/structure model.
//! Mounted chunks only contribute sparse hit geometry; endpoints name a whole
//! rendered block and a UTF-8 byte, independently of chunk boundaries.
use super::*;

#[derive(Clone, Copy, Default)]
pub(in crate::app::chat_ui) struct Bookmark {
    pub anchor: Option<Endpoint>,
    pub end: Option<Endpoint>,
    pub anchor_prefix: Option<[u8; 32]>,
    pub end_prefix: Option<[u8; 32]>,
    pub document: Option<find_navigation::DocumentEpoch>,
    /// What is selected of a conversation that is still being read.
    pub pending: Option<PendingSelection>,
}

impl Bookmark {
    /// What a copy takes, where anything is selected.
    pub(super) fn range(self) -> Option<CopyRange> {
        match self.pending {
            Some(PendingSelection::All) => Some(CopyRange::All),
            Some(PendingSelection::FromStart) => Some(CopyRange::FromStart(self)),
            None => (self.anchor != self.end).then_some(CopyRange::Between(self)),
        }
    }

    pub fn changed(&self, catalog: &Catalog) -> bool {
        [
            self.anchor.zip(self.anchor_prefix),
            self.end.zip(self.end_prefix),
        ]
        .into_iter()
        .flatten()
        .any(|(point, hash)| catalog.fingerprint(point).is_some_and(|now| now != hash))
    }

    pub fn unverified_in(&self, document: find_navigation::DocumentEpoch) -> bool {
        self.document.is_some_and(|previous| previous != document)
            && (self.anchor.is_some() && self.anchor_prefix.is_none()
                || self.end.is_some() && self.end_prefix.is_none())
    }
}

pub(in crate::app::chat_ui) struct Catalog(Option<Box<CatalogData>>);
pub(in crate::app::chat_ui) struct CatalogData {
    read: Read,
    positions: HashMap<u64, usize>,
    #[cfg(test)]
    plain_bytes: usize,
    prefix_hashes: HashMap<u64, Arc<Vec<[u8; 32]>>>,
    owners: HashMap<u64, Arc<str>>,
}
impl std::ops::Deref for Catalog {
    type Target = CatalogData;
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().expect("live selection catalog")
    }
}
impl Drop for Catalog {
    fn drop(&mut self) {
        if let Some(data) = self.0.take() {
            super::super::preparation::retire_catalog(data);
        }
    }
}
pub(super) const PREFIX_STRIDE: usize = 4096;

fn prefix_fingerprint(prefix: &[u8; 32], tail: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(prefix);
    hash.update(tail);
    *hash.finalize().as_bytes()
}

/// What [`Catalog::fingerprint`] gives for `byte` of the block `text`, which
/// is read up to there.
pub(super) fn mounted_fingerprint(text: &str, byte: usize) -> Option<[u8; 32]> {
    let (prefix, tail) = text
        .get(..byte)?
        .as_bytes()
        .split_at(byte - byte % PREFIX_STRIDE);
    Some(prefix_fingerprint(blake3::hash(prefix).as_bytes(), tail))
}

impl Catalog {
    #[cfg(test)]
    pub fn retained_plain_bytes(&self) -> usize {
        self.plain_bytes
    }
    /// Cheap immutable input for background Find indexing. This clones Arc
    /// handles only, and never creates styled spans or font paragraphs.
    #[cfg(test)]
    pub fn search_blocks(&self) -> Vec<(u64, Arc<str>)> {
        self.read
            .blocks
            .iter()
            .map(|block| (block.identity, block.plain.clone()))
            .collect()
    }

    #[cfg(test)]
    pub fn owned_search_blocks(&self, items: &HashSet<String>) -> Vec<(Arc<str>, u64, Arc<str>)> {
        self.read
            .blocks
            .iter()
            .filter_map(|block| {
                let owner = self.owners.get(&block.identity)?;
                items
                    .contains(owner.as_ref())
                    .then(|| (owner.clone(), block.identity, block.plain.clone()))
            })
            .collect()
    }

    pub fn search_blocks_for<'a>(
        &'a self,
        items: &'a HashSet<String>,
    ) -> impl Iterator<Item = (&'a str, u64, &'a str)> {
        self.read.blocks.iter().filter_map(|block| {
            let owner = self.owners.get(&block.identity)?;
            items.contains(owner.as_ref()).then_some((
                owner.as_ref(),
                block.identity,
                block.plain.as_ref(),
            ))
        })
    }
    pub fn is_empty(&self) -> bool {
        self.read.blocks.is_empty()
    }
    pub fn fingerprint(&self, point: Endpoint) -> Option<[u8; 32]> {
        let block = &self.read.blocks[*self.positions.get(&point.identity)?];
        block.plain.get(..point.byte)?;
        let chunk = point.byte / PREFIX_STRIDE;
        let prefix = self.prefix_hashes.get(&point.identity)?.get(chunk)?;
        Some(prefix_fingerprint(
            prefix,
            &block.plain.as_bytes()[chunk * PREFIX_STRIDE..point.byte],
        ))
    }
    pub fn builder() -> Builder {
        Builder {
            read: Read::new(None),
            prefixes: HashMap::new(),
            owners: HashMap::new(),
            owner_pool: HashMap::new(),
        }
    }
    pub fn endpoints(&self) -> Option<(Endpoint, Endpoint)> {
        Some((
            Endpoint {
                identity: self.read.blocks.first()?.identity,
                byte: 0,
            },
            Endpoint {
                identity: self.read.blocks.last()?.identity,
                byte: self.read.blocks.last()?.plain.len(),
            },
        ))
    }
    pub fn position(&self, identity: u64) -> Option<usize> {
        self.positions.get(&identity).copied()
    }
    pub fn bounds(
        &self,
        anchor: Endpoint,
        end: Endpoint,
    ) -> Option<((usize, usize), (usize, usize))> {
        let locate = |endpoint: Endpoint| {
            let index = *self.positions.get(&endpoint.identity)?;
            self.read.blocks[index]
                .plain
                .is_char_boundary(endpoint.byte)
                .then_some((index, endpoint.byte))
        };
        let a = locate(anchor)?;
        let b = locate(end)?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }
    pub fn range(&self, anchor: Endpoint, end: Endpoint, identity: u64) -> Range<usize> {
        let Some((lo, hi)) = self.bounds(anchor, end) else {
            return 0..0;
        };
        let Some(&index) = self.positions.get(&identity) else {
            return 0..0;
        };
        if index < lo.0 || index > hi.0 {
            return 0..0;
        }
        (if index == lo.0 { lo.1 } else { 0 })..(if index == hi.0 {
            hi.1
        } else {
            self.read.blocks[index].plain.len()
        })
    }
    pub fn copy(&self, anchor: Endpoint, end: Endpoint) -> Option<String> {
        Some(self.read.copy(&self.read.ranges(anchor, end)?))
    }
    /// What parts of `identity`'s text copy as instead.
    pub fn copies(&self, identity: u64) -> Option<Arc<markdown::Inlines>> {
        self.read.blocks[*self.positions.get(&identity)?]
            .copies
            .clone()
    }
    pub fn text(&self, identity: u64) -> Option<Arc<str>> {
        Some(
            self.read.blocks[*self.positions.get(&identity)?]
                .plain
                .clone(),
        )
    }
}

/// The exposed transcript in display order. Collecting it visits items and
/// disclosures, but leaves the traversal of each item's parsed blocks,
/// materialization of plain text, and indexing to the catalog worker.
#[derive(Default)]
pub(in crate::app::chat_ui) struct Source(Vec<Part>);

enum Part {
    Logical(u64, Arc<str>),
    Text(String, Vec<u32>, Arc<str>, Option<Arc<Vec<[u8; 32]>>>),
    Markdown(String, Vec<u32>, markdown::Items),
}

impl Source {
    pub fn logical(&mut self, identity: u64, text: Arc<str>) {
        self.0.push(Part::Logical(identity, text));
    }

    pub fn plain(&mut self, item: &str, path: &[u32], text: Arc<str>) {
        self.0
            .push(Part::Text(item.into(), path.into(), text, None));
    }

    pub fn indexed(
        &mut self,
        item: &str,
        path: &[u32],
        text: Arc<str>,
        prefixes: Arc<Vec<[u8; 32]>>,
    ) {
        self.0
            .push(Part::Text(item.into(), path.into(), text, Some(prefixes)));
    }

    pub fn markdown(&mut self, item: &str, path: &[u32], items: markdown::Items) {
        self.0.push(Part::Markdown(item.into(), path.into(), items));
    }

    pub fn build(self, previous: Option<&Catalog>) -> Arc<Catalog> {
        let mut builder = Catalog::builder();
        for part in self.0 {
            match part {
                Part::Logical(identity, text) => builder.logical(identity, text),
                Part::Text(item, path, text, Some(prefixes)) => {
                    builder.indexed(&item, &path, text, prefixes)
                }
                Part::Text(item, path, text, None) => builder.plain(&item, &path, text),
                Part::Markdown(item, path, items) => builder.markdown(&item, &path, items.iter()),
            }
        }
        builder.finish_reusing(previous)
    }
}

pub(in crate::app::chat_ui) struct Builder {
    read: Read,
    prefixes: HashMap<u64, Arc<Vec<[u8; 32]>>>,
    owners: HashMap<u64, Arc<str>>,
    owner_pool: HashMap<String, Arc<str>>,
}
impl Builder {
    pub fn logical(&mut self, identity: u64, text: Arc<str>) {
        self.logical_copying(identity, text, None);
    }
    fn logical_copying(
        &mut self,
        identity: u64,
        text: Arc<str>,
        copies: Option<Arc<markdown::Inlines>>,
    ) {
        let mut logical = LogicalText {
            identity,
            plain: text,
            copies,
        };
        self.read.custom(None, Rectangle::default(), &mut logical);
    }
    pub fn plain(&mut self, item: &str, path: &[u32], text: Arc<str>) {
        self.plain_copying(item, path, text, None);
    }
    fn plain_copying(
        &mut self,
        item: &str,
        path: &[u32],
        text: Arc<str>,
        copies: Option<Arc<markdown::Inlines>>,
    ) {
        let identity = logical_identity(item, path);
        self.logical_copying(identity, text, copies);
        let owner = self
            .owner_pool
            .entry(item.to_owned())
            .or_insert_with(|| Arc::from(item));
        self.owners.insert(identity, owner.clone());
    }
    pub fn indexed(
        &mut self,
        item: &str,
        path: &[u32],
        text: Arc<str>,
        prefixes: Arc<Vec<[u8; 32]>>,
    ) {
        let key = logical_identity(item, path);
        self.plain(item, path, text);
        self.prefixes.insert(key, prefixes);
    }
    /// Rendered Markdown text, which may copy other than it reads: a pull
    /// request link shown by its label copies as its address.
    fn rendered(&mut self, item: &str, path: &[u32], text: &markdown::Text) {
        let key = logical_identity(item, path);
        self.plain_copying(item, path, text.plain(), text.inlines());
        self.prefixes.insert(key, text.plain_prefixes());
    }
    fn enter(&mut self, item: &str, path: &[u32], kind: Kind) {
        self.read.custom(
            None,
            Rectangle::default(),
            &mut boundary::Enter {
                identity: logical_identity(item, path),
                kind,
            },
        );
    }
    fn exit(&mut self) {
        self.read
            .custom(None, Rectangle::default(), &mut boundary::Exit);
    }
    pub fn markdown<'a>(
        &mut self,
        item: &str,
        path: &[u32],
        items: impl IntoIterator<Item = &'a markdown::Item>,
    ) {
        let mut items = items.into_iter().enumerate().peekable();
        let mut after_image = false;
        while let Some((index, node)) = items.next() {
            let together = std::mem::replace(&mut after_image, node.is_image())
                || items.peek().is_some_and(|(_, next)| next.is_image());
            let mut key = path.to_vec();
            key.push(index as u32);
            match node {
                markdown::Item::Heading(_, text) | markdown::Item::Paragraph(text) => {
                    self.rendered(item, &key, text)
                }
                markdown::Item::CodeBlock {
                    source,
                    reader_source,
                    ..
                } => self.indexed(item, &key, source.clone(), reader_source.prefixes()),
                markdown::Item::Quote(items) => self.markdown(item, &key, items),
                markdown::Item::List { start, bullets } => {
                    for (index, bullet) in bullets.iter().enumerate() {
                        let mut key = key.clone();
                        key.push(index as u32);
                        let (items, done) = match bullet {
                            markdown::Bullet::Point { items } => (items, None),
                            markdown::Bullet::Task { items, done } => (items, Some(*done)),
                        };
                        let mut marker = start.map_or_else(
                            || "-".to_owned(),
                            |start| format!("{}.", start + index as u64),
                        );
                        if let Some(done) = done {
                            marker.push_str(if done { " [x]" } else { " [ ]" });
                        }
                        self.enter(item, &key, Kind::ListItem(marker));
                        self.markdown(item, &key, items);
                        self.exit();
                    }
                }
                markdown::Item::Table { columns, rows } => {
                    self.enter(
                        item,
                        &key,
                        Kind::Table {
                            columns: columns.len(),
                            rows: rows.len() + 1,
                        },
                    );
                    for (column, header) in columns.iter().enumerate() {
                        let mut cell = key.clone();
                        cell.extend([0, column as u32]);
                        self.enter(item, &cell, Kind::Cell { row: 0, column });
                        self.markdown(item, &cell, &header.header);
                        self.exit();
                    }
                    for (row, cells) in rows.iter().enumerate() {
                        for (column, nodes) in cells.cells.iter().enumerate() {
                            let mut cell = key.clone();
                            cell.extend([row as u32 + 1, column as u32]);
                            self.enter(
                                item,
                                &cell,
                                Kind::Cell {
                                    row: row + 1,
                                    column,
                                },
                            );
                            self.markdown(item, &cell, nodes);
                            self.exit();
                        }
                    }
                    self.exit();
                }
                markdown::Item::Image { .. } => {
                    if let Some(caption) = node.caption(together) {
                        key.push(1);
                        self.rendered(item, &key, caption);
                    }
                }
                markdown::Item::Rule => {}
            }
        }
    }
    #[cfg(test)]
    pub fn finish(self) -> Arc<Catalog> {
        self.finish_reusing(None)
    }
    pub fn finish_reusing(self, previous: Option<&Catalog>) -> Arc<Catalog> {
        let positions = self
            .read
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.identity, index))
            .collect();
        #[cfg(test)]
        let plain_bytes = self.read.blocks.iter().map(|block| block.plain.len()).sum();
        let prefix_hashes = self
            .read
            .blocks
            .iter()
            .map(|block| {
                if let Some(prefixes) = self.prefixes.get(&block.identity) {
                    return (block.identity, prefixes.clone());
                }
                if let Some(previous) = previous
                    && previous
                        .text(block.identity)
                        .is_some_and(|plain| Arc::ptr_eq(&plain, &block.plain))
                    && let Some(prefixes) = previous.prefix_hashes.get(&block.identity)
                {
                    return (block.identity, prefixes.clone());
                }
                let mut hash = blake3::Hasher::new();
                let mut prefixes = vec![*hash.finalize().as_bytes()];
                for chunk in block.plain.as_bytes().chunks_exact(PREFIX_STRIDE) {
                    hash.update(chunk);
                    prefixes.push(*hash.finalize().as_bytes());
                }
                (block.identity, Arc::new(prefixes))
            })
            .collect();
        Arc::new(Catalog(Some(Box::new(CatalogData {
            read: self.read,
            positions,
            #[cfg(test)]
            plain_bytes,
            prefix_hashes,
            owners: self.owners,
        }))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_catalog_last_owner_retires_plain_prefixes_and_descriptors_off_ui() {
        let plain: Arc<str> = "actual retained selection body λ\n".repeat(32_768).into();
        let source = super::super::super::reader_source::Source::new(&plain);
        let prefixes = source.prefixes();
        let weak_plain = Arc::downgrade(&plain);
        let weak_prefixes = Arc::downgrade(&prefixes);
        let mut builder = Catalog::builder();
        builder.indexed("retained-item", &[0], plain.clone(), prefixes.clone());
        let catalog = builder.finish();
        let widget_owner = catalog.clone();
        drop(catalog);
        drop(plain);
        drop(prefixes);
        drop(source);
        super::super::super::preparation::retirement_barrier();
        assert!(weak_plain.upgrade().is_some());
        assert!(weak_prefixes.upgrade().is_some());
        let held = super::super::super::preparation::hold_retirement();
        drop(widget_owner);
        assert!(
            weak_plain.upgrade().is_some(),
            "retained widget's final catalog cannot free full plain text on UI"
        );
        assert!(
            weak_prefixes.upgrade().is_some(),
            "actual prefix table survives until its raw catalog is reclaimed"
        );
        drop(held);
        super::super::super::preparation::retirement_barrier();
        assert!(weak_plain.upgrade().is_none());
        assert!(weak_prefixes.upgrade().is_none());
    }

    #[test]
    fn worker_prepared_prefix_checkpoints_are_adopted_without_body_hashing() {
        let plain: Arc<str> = "prepared λ paragraph ".repeat(100_000).into();
        let source = super::super::super::reader_source::Source::new(&plain);
        let prefixes = source.prefixes();
        let mut builder = Catalog::builder();
        builder.indexed("source", &[0], plain.clone(), prefixes.clone());
        let catalog = builder.finish();
        let identity = logical_identity("source", &[0]);
        assert!(Arc::ptr_eq(&catalog.prefix_hashes[&identity], &prefixes));
        let mut reference = Catalog::builder();
        reference.plain("source", &[0], plain.clone());
        let reference = reference.finish();
        for byte in [0, 4095, 8192, plain.len()] {
            if plain.is_char_boundary(byte) {
                let point = Endpoint { identity, byte };
                assert_eq!(catalog.fingerprint(point), reference.fingerprint(point));
            }
        }
    }
    #[test]
    fn unchanged_logical_blocks_reuse_validation_hashes_but_rewrites_do_not() {
        let first: Arc<str> = "historical source ".repeat(100000).into();
        let mut builder = Catalog::builder();
        builder.plain("history", &[0], first.clone());
        let original = builder.finish();
        let mut builder = Catalog::builder();
        builder.plain("history", &[0], first);
        builder.plain("tail", &[0], Arc::from("new streamed tail"));
        let next = builder.finish_reusing(Some(&original));
        let identity = logical_identity("history", &[0]);
        assert!(Arc::ptr_eq(
            &original.prefix_hashes[&identity],
            &next.prefix_hashes[&identity]
        ));
        let mut builder = Catalog::builder();
        builder.plain("history", &[0], Arc::from("rewritten source"));
        let rewritten = builder.finish_reusing(Some(&next));
        assert!(!Arc::ptr_eq(
            &next.prefix_hashes[&identity],
            &rewritten.prefix_hashes[&identity]
        ));
    }
}
