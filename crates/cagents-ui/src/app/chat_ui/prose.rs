//! The transcript's Markdown, drawn into widgets that own what they show.
//!
//! iced's own `markdown::view` ties every element to the parsed items it was
//! built from. That is fine for a view rebuilt from scratch on every frame, but
//! it is exactly what stops a finished exchange from being kept between frames:
//! a retained element cannot borrow from a cache that the next refresh is free
//! to change. Everything here is built from shared, immutable pieces instead -
//! the styled spans iced already caches per paragraph behind an `Arc`, and the
//! highlighted spans this module caches per fenced block - so the result can
//! outlive the borrow it was built under.
//!
//! The layout follows iced's defaults item for item, so moving an answer onto
//! this renderer changes what it costs, not what it looks like. The
//! deliberate differences are the shell's own surfaces: a fenced block is one
//! paragraph rather than one text widget per line, and it, an image's
//! alternative text and a wide table use the transcript's sunken surface and
//! scrollbar rather than iced's stock ones.

use super::*;
use iced::widget::text::Span;

/// How a link in an answer reaches the surface.
#[cfg(test)]
fn link(target: Target, uri: markdown::Uri) -> Message {
    action(Action::OpenSharedDocument(target, uri))
}

pub(super) use syntax_fences::{CodeBlock, Highlight};

/// The theme's colours that Markdown settings carry into what they build.
///
/// A row or block built once per fingerprint keeps these until its
/// fingerprint changes, so the fingerprint has to hold them: an accent change,
/// or a switch between two dark app themes, leaves `dark` as it was (#3583).
pub(super) fn inks(style: &markdown::Style) -> impl std::hash::Hash + use<> {
    let rgba = |color: iced::Color| color.into_rgba8();
    let highlight = &style.inline_code_highlight;
    (
        rgba(style.link_color),
        style.inline_code_color.map(rgba),
        match highlight.background {
            iced::Background::Color(color) => Some(rgba(color)),
            iced::Background::Gradient(_) => None,
        },
        rgba(highlight.border.color),
    )
}

/// Everything about `settings` that changes how kept rows are painted or
/// wrapped: the theme's inks, and the fonts and sizes.
pub(super) fn appearance(settings: &markdown::Settings) -> impl std::hash::Hash + use<> {
    (
        inks(&settings.style),
        settings.text_size.0.to_bits(),
        settings.code_size.0.to_bits(),
        settings.style.font,
        design::typography_epoch(),
    )
}

/// An item's parsed Markdown as an element that owns what it draws.
pub(super) fn view(
    cached: &CachedItem,
    settings: markdown::Settings,
    target: Target,
    find: Option<&str>,
) -> Element<'static, Message> {
    view_on(cached, settings, target, find, design::base)
}

/// As [`view`], over a card or container surface whose background is `surface`
/// so overflowing table fades blend cleanly into it.
pub(super) fn view_on(
    cached: &CachedItem,
    settings: markdown::Settings,
    target: Target,
    find: Option<&str>,
    surface: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'static, Message> {
    if cached.placeholder {
        return widget::text::caption("Loading message…").into();
    }
    renderer(cached, target, find, surface).items(cached.markdown.iter(), settings)
}

/// The path an item's own Markdown is drawn from, which its logical
/// identities are bound under (see [`prose_document::Data::bind`]).
pub(super) const ROOT: [u32; 1] = [0];

/// What draws `cached`'s own Markdown, from its root.
fn renderer(
    cached: &CachedItem,
    target: Target,
    find: Option<&str>,
    surface: fn(&cosmic::Theme) -> iced::Color,
) -> Renderer {
    Renderer {
        document: cached.document.clone().expect("prepared prose document"),
        root_path: ROOT.len(),
        target,
        palette: cached.fences.palette(cosmic::theme::is_dark()),
        presentation: cached.presentation,
        flow_revision: cached.flow_revision,
        flow_cache: cached.flow_cache.clone(),
        reader_memory: cached.reader_memory.clone(),
        reader_context: cached.reader_context.clone(),
        figures: cached.figures.clone(),
        item: cached
            .item
            .as_ref()
            .map_or_else(
                || format!("unbound-{}", cached.revision),
                |item| item.id.clone(),
            )
            .into(),
        path: ROOT.to_vec(),
        dark: cosmic::theme::is_dark(),
        find: find.map(|_| find_navigation::render_revision(target)),
        surface,
    }
}

/// Markdown the item carries beside its own body, such as a message an
/// agent sent, drawn as the body is and with its fences highlighted from the
/// item's cache.
pub(super) fn content_view(
    cached: &CachedItem,
    content: &markdown::Content,
    settings: markdown::Settings,
    target: Target,
    find: Option<&str>,
    surface: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'static, Message> {
    Renderer {
        document: cached
            .coordination
            .as_ref()
            .and_then(|value| value.document(content))
            .expect("prepared coordinated document")
            .clone(),
        root_path: 2,
        target,
        palette: cached.fences.palette(cosmic::theme::is_dark()),
        presentation: cached.presentation,
        flow_revision: cached.flow_revision,
        flow_cache: cached.flow_cache.clone(),
        reader_memory: cached.reader_memory.clone(),
        reader_context: cached.reader_context.clone(),
        figures: cached.figures.clone(),
        item: cached
            .item
            .as_ref()
            .map_or_else(
                || format!("unbound-{}", cached.revision),
                |item| item.id.clone(),
            )
            .into(),
        path: vec![
            1,
            cached
                .coordination
                .as_ref()
                .and_then(|coordinated| {
                    coordinated
                        .contents()
                        .position(|candidate| std::ptr::eq(candidate, content))
                })
                .unwrap_or_default() as u32,
        ],
        dark: cosmic::theme::is_dark(),
        find: find.map(|_| find_navigation::render_revision(target)),
        surface,
    }
    .items(content.iter(), settings)
}

#[cfg(test)]
pub(super) fn items_for_test(
    cached: &CachedItem,
    items: &[markdown::Item],
    target: Target,
) -> Element<'static, Message> {
    renderer_for_test(cached, items, target).items(
        items.iter(),
        design::markdown_settings(&cosmic::Theme::dark(), design::text_transcript()),
    )
}

#[cfg(test)]
fn renderer_for_test(cached: &CachedItem, items: &[markdown::Item], target: Target) -> Renderer {
    Renderer {
        document: prose_document::Document::from_items(items, preparation::retire_document),
        root_path: 1,
        target,
        palette: cached.fences.palette(cosmic::theme::is_dark()),
        presentation: cached.presentation,
        flow_revision: cached.flow_revision,
        flow_cache: cached.flow_cache.clone(),
        reader_memory: cached.reader_memory.clone(),
        reader_context: cached.reader_context.clone(),
        figures: cached.figures.clone(),
        item: cached
            .item
            .as_ref()
            .map_or_else(
                || format!("unbound-{}", cached.revision),
                |item| item.id.clone(),
            )
            .into(),
        path: vec![0],
        dark: true,
        find: None,
        surface: design::base,
    }
}

#[derive(Clone)]
struct Renderer {
    document: prose_document::Document,
    root_path: usize,
    flow_cache: flow_layout::Cache,
    reader_memory: scroll::Memory,
    reader_context: Option<String>,
    figures: images::figure::Shared,
    item: Arc<str>,
    path: Vec<u32>,
    find: Option<u64>,
    target: Target,
    palette: syntax_fences::Palette,
    /// The item's [presentation](CachedItem::presentation).
    presentation: u64,
    /// The item's [flow revision](CachedItem::flow_revision).
    flow_revision: u64,
    dark: bool,
    surface: fn(&cosmic::Theme) -> iced::Color,
}

/// The most pictures a table shows as pictures rather than as cells, each of
/// which is built whether or not it is in view.
const TABLE_PICTURES: usize = 24;

/// Whether a table is only a way to put pictures beside each other: a heading
/// over each, and one picture in every cell that isn't empty. A picture with a
/// title has text of its own, whose place among the headings is a table's.
fn holds_pictures(
    columns: &[markdown::Column],
    rows: &[markdown::Row],
    measures: &[table_layout::Measure],
) -> bool {
    use markdown::Item;
    let is_picture = |cell: &Vec<Item>| matches!(cell.as_slice(), [Item::Image { title, .. }] if title.is_empty());
    columns.len() > 1
        && columns.len().saturating_mul(rows.len()) <= TABLE_PICTURES
        // A formula in the heading needs the table's minimum column
        // width, which a grid of pictures would discard.
        && !measures.iter().any(|measure| measure.minimum > 0)
        && !columns
            .iter()
            .any(|column| column.header.iter().any(markdown::shows_image))
        && rows.iter().all(|row| {
            row.cells.len() == columns.len()
                && row
                    .cells
                    .iter()
                    .all(|cell| cell.is_empty() || is_picture(cell))
        })
        && rows.iter().flat_map(|row| &row.cells).any(is_picture)
}

impl Renderer {
    fn logical_descendants(&self, _items: &[markdown::Item]) -> virtualized::LogicalRanges {
        self.descendants(false)
    }
    fn descendants(&self, chunk: bool) -> virtualized::LogicalRanges {
        self.descendants_at(&self.path, chunk)
    }
    /// [`Self::descendants`] of the node at `path`, a path from the same
    /// root as this renderer's.
    fn descendants_at(&self, path: &[u32], chunk: bool) -> virtualized::LogicalRanges {
        self.document.logical_ranges(
            &self.item,
            &path[..self.root_path],
            &path[self.root_path..],
            chunk,
        )
    }
    fn stats(&self) -> prose_document::Stats {
        self.document.stats(&self.path[self.root_path..])
    }
    fn child(&self, index: u32) -> Self {
        let mut path = self.path.clone();
        path.push(index);
        Self {
            document: self.document.clone(),
            root_path: self.root_path,
            flow_cache: self.flow_cache.clone(),
            item: self.item.clone(),
            path,
            find: self.find,
            target: self.target,
            reader_memory: self.reader_memory.clone(),
            reader_context: self.reader_context.clone(),
            figures: self.figures.clone(),
            palette: self.palette.clone(),
            presentation: self.presentation,
            flow_revision: self.flow_revision,
            dark: self.dark,
            surface: self.surface,
        }
    }
    fn node(&self) -> prose_document::Node<'_> {
        self.document
            .node(&self.path[self.root_path..])
            .expect("immutable renderer path")
    }
    fn item_at(&self, index: usize, settings: markdown::Settings) -> Element<'static, Message> {
        let prose_document::Node::Item(item) = self.node() else {
            unreachable!("item path")
        };
        self.item(item, index, settings)
    }
    /// What the block or row at this renderer's path is kept by, before
    /// anything it adds of its own: its own content, which the document
    /// fingerprinted off the UI thread, the highlighting of the fences in
    /// it, and how it is drawn, colours included. Nothing else in the
    /// answer enters it, so a streaming answer builds only the block that
    /// grew again rather than every block shown (#7161).
    #[cfg(test)]
    fn block_revision(&self, settings: &markdown::Settings) -> crate::fingerprint::Hasher {
        self.node_revision(&self.style_revision(settings))
    }
    /// [`Self::block_revision`] from `style`, the [`Self::style_revision`]
    /// its siblings share, so a long list or table hashes that once.
    fn node_revision(&self, style: &crate::fingerprint::Hasher) -> crate::fingerprint::Hasher {
        self.node_revision_at(&self.path, style)
    }
    /// [`Self::node_revision`] of the node at `path`, a path from the same
    /// root as this renderer's.
    fn node_revision_at(
        &self,
        path: &[u32],
        style: &crate::fingerprint::Hasher,
    ) -> crate::fingerprint::Hasher {
        use std::hash::Hash;
        let path = &path[self.root_path..];
        let mut revision = style.clone();
        self.document.fingerprint(path).hash(&mut revision);
        self.document.fences(path, |fence| {
            self.palette.fingerprint(fence).hash(&mut revision)
        });
        revision
    }
    /// How every block under this renderer is drawn, whatever it holds.
    fn style_revision(&self, settings: &markdown::Settings) -> crate::fingerprint::Hasher {
        use std::hash::Hash;
        let mut revision = crate::fingerprint::hasher();
        (
            // What its links, copy buttons and scroll memory act on.
            self.target,
            self.presentation,
            // The full-context layouts its paragraphs and fences draw from.
            self.flow_revision,
            settings.text_size.0.to_bits(),
            settings.style.font,
            &self.find,
            self.dark,
            inks(&settings.style),
            // Names the scroll memory its code blocks and tables keep.
            &self.reader_context,
        )
            .hash(&mut revision);
        revision
    }

    fn items_at(&self, settings: markdown::Settings) -> Element<'static, Message> {
        let prose_document::Node::Items(items) = self.node() else {
            unreachable!("items path")
        };
        self.items(items.iter(), settings)
    }
    fn logical(&self, _text: Arc<str>, start: usize) -> selectable_prose::Logical {
        self.logical_identity(start)
    }
    fn logical_identity(&self, start: usize) -> selectable_prose::Logical {
        selectable_prose::Logical::new(selection::logical_identity(&self.item, &self.path), start)
            .of(&self.item)
    }
    fn items<'a>(
        &self,
        items: impl ExactSizeIterator<Item = &'a markdown::Item>,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        if items.len() <= 4 && self.stats().inline() {
            let mut children = Vec::with_capacity(items.len());
            let mut drawn = 0;
            for (index, item) in items.enumerate() {
                if index < drawn {
                    continue;
                }
                let together = self.pictures_from(index);
                drawn = index + together;
                let withheld = self.withheld(index, together);
                let block = if together > 1 {
                    self.pictures(index, together, settings)
                } else {
                    self.child(index as u32).item(item, index, settings)
                };
                // What draws nothing leaves no gap.
                if withheld && let Some(above) = children.pop() {
                    children.push(widget::column::with_children(vec![above, block]).into());
                } else {
                    children.push(block);
                }
            }
            return widget::column::with_children(children)
                .spacing(settings.spacing.0)
                .into();
        }
        let style = self.style_revision(&settings);
        // One builder for every row, which makes a block's renderer only when
        // the column mounts it. A long answer has thousands of blocks and
        // is described again for each streamed chunk, so describing one must
        // not copy a renderer or allocate (#7231).
        let build: virtualized::Shared<'static, Message> = {
            let parent = self.clone();
            std::rc::Rc::new(move |index, revision| {
                let parent = parent.clone();
                retained::kept(revision, move || {
                    let together = parent.pictures_from(index);
                    let block = if together > 1 {
                        parent.pictures(index, together, settings)
                    } else {
                        parent.child(index as u32).item_at(index, settings)
                    };
                    let withheld = parent.withheld(index, together);
                    widget::container(block)
                        .padding(iced::Padding::ZERO.top(if index == 0 || withheld {
                            0.0
                        } else {
                            settings.spacing.0
                        }))
                        .into()
                })
            })
        };
        let mut path = self.path.clone();
        path.push(0);
        let mut rows: Vec<virtualized::Row<'static, Message>> = Vec::with_capacity(items.len());
        let mut after_picture = false;
        for (index, item) in items.enumerate() {
            use std::hash::{Hash, Hasher};
            *path.last_mut().expect("the block's index") = index as u32;
            let key = selection::logical_identity(&self.item, &path);
            let mut revision = self.node_revision_at(&path, &style);
            // A block showing an image draws again once its preview is
            // decoded, released or found missing.
            if markdown::shows_image(item) {
                self.figures.version().hash(&mut revision);
            }
            let revision = revision.finish();
            let estimate = self
                .document
                .stats(&path[self.root_path..])
                .estimate(settings)
                + if index == 0 { 0.0 } else { settings.spacing.0 };
            // Pictures drawn together are one row, the first one's.
            let picture = item.is_image();
            if std::mem::replace(&mut after_picture, picture)
                && picture
                && let Some(row) = rows.last_mut()
            {
                let mut together = crate::fingerprint::hasher();
                (row.revision, revision).hash(&mut together);
                row.revision = together.finish();
                row.estimate = row.estimate.max(estimate);
                row.descendants =
                    std::mem::take(&mut row.descendants).and(self.descendants_at(&path, false));
                continue;
            }
            let logical_len = match item {
                markdown::Item::Paragraph(text) | markdown::Item::Heading(_, text) => {
                    Some(text.len())
                }
                markdown::Item::CodeBlock { code, .. } => Some(code.len()),
                _ => None,
            };
            let mut row = virtualized::Row::shared(key, revision, estimate, &build, index);
            row.anchor = true;
            if logical_len.is_none() {
                row.descendants = self.descendants_at(&path, false);
            }
            row.logical = logical_len.map(|len| virtualized::LogicalRange {
                identity: key,
                bytes: 0..len,
                chunk: false,
            });
            rows.push(row);
        }
        virtualized::column(rows, Default::default())
    }

    /// How many of this renderer's items from `index` on are pictures drawn
    /// together: the ones that follow each other with no text between.
    fn pictures_from(&self, index: usize) -> usize {
        let mut path = self.path[self.root_path..].to_vec();
        path.push(0);
        (index..)
            .take_while(|&index| {
                *path.last_mut().expect("the item's index") = index as u32;
                matches!(
                    self.document.node(&path),
                    Some(prose_document::Node::Item(item)) if item.is_image()
                )
            })
            .count()
    }

    /// Whether the `count` pictures from `first` on all draw nothing.
    fn withheld(&self, first: usize, count: usize) -> bool {
        count > 0
            && (first..first + count).all(|index| {
                matches!(
                    self.child(index as u32).node(),
                    prose_document::Node::Item(markdown::Item::Image {
                        url,
                        place: markdown::Place::Beneath,
                        ..
                    }) if !matches!(self.figures.look(url), images::figure::Look::Picture(_))
                )
            })
    }

    /// The `count` pictures from `first` on, beside each other where there is
    /// room, each named above, as a table's heading names its column. While one of them has no preview, its line
    /// and the others go one above the other, so those stay large.
    fn pictures(
        &self,
        first: usize,
        count: usize,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let mut least = Some(0.0_f32);
        let mut places = Vec::new();
        let mut pictures = Vec::with_capacity(count);
        for index in first..first + count {
            let renderer = self.child(index as u32);
            let prose_document::Node::Item(item) = renderer.node() else {
                unreachable!("picture path")
            };
            let markdown::Item::Image { url, place, .. } = item else {
                unreachable!("picture path")
            };
            let drawn = renderer.image(item, true, settings);
            let look = self.figures.look(url);
            let size = match (place, look) {
                (_, images::figure::Look::Picture(size)) => size,
                (markdown::Place::Beneath, _) => {
                    places.push(drawn);
                    continue;
                }
                (markdown::Place::Written, images::figure::Look::Coming) => None,
                (markdown::Place::Written | markdown::Place::Instead, _) => {
                    least = None;
                    pictures.push(drawn);
                    continue;
                }
            };
            least = least.map(|least| least.max(picture_grid::least_width(size)));
            pictures.push(drawn);
        }
        if places.is_empty() {
            return picture_grid::grid(pictures, least, step::GAP_M);
        }
        if !pictures.is_empty() {
            places.push(picture_grid::grid(pictures, least, step::GAP_M));
        }
        widget::column::with_children(places).into()
    }

    /// The image `item` at this renderer's path, `together` with others or
    /// not, with its caption above, which is selectable and found as the
    /// answer's other text. One a link or a path names is drawn only once
    /// there is a picture.
    fn image(
        &self,
        item: &markdown::Item,
        together: bool,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let markdown::Item::Image {
            url,
            title,
            alt,
            place,
            ..
        } = item
        else {
            unreachable!("image path")
        };
        if *place == markdown::Place::Written {
            self.figures.written(url);
        }
        let caption = item.caption(together);
        let text = |text: &markdown::Text, settings: markdown::Settings| {
            paragraph(
                settings,
                text,
                self.target,
                self.find.map(|_| ""),
                Some(self.child(1).logical_identity(0)),
                Some(&self.flow_cache),
            )
        };
        let shown = matches!(self.figures.look(url), images::figure::Look::Picture(_));
        if !shown && *place != markdown::Place::Written {
            let mark = self.figures.place(self.target, url);
            return match caption {
                Some(link) => {
                    widget::column::with_children(vec![text(link, settings), mark]).into()
                }
                None => mark,
            };
        }
        let name = alt.plain();
        // The line for an image not shown names its file where the caption
        // above already has its name.
        let named = if !shown && title.is_empty() && caption.is_some() {
            images::preview::file_name(url)
        } else {
            &*name
        };
        let figure = self.figures.view(self.target, url, named);
        let caption = match caption {
            Some(caption) => text(
                caption,
                markdown::Settings {
                    text_size: design::text_caption().into(),
                    style: markdown::Style {
                        font: design::chat_font(),
                        ..settings.style
                    },
                    ..settings
                },
            ),
            // The text above names it, but not which of several it is.
            None if together && !name.trim().is_empty() => {
                design::caption(name.trim().to_owned()).into()
            }
            None => return figure,
        };
        widget::column::with_children(vec![caption, figure])
            .spacing(step::GAP_XS)
            .into()
    }

    fn item(
        &self,
        item: &markdown::Item,
        index: usize,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        use markdown::Item;
        match item {
            Item::Heading(level, text) => heading(
                settings,
                *level,
                text,
                index,
                self.target,
                self.find.map(|_| ""),
                Some(self.logical_identity(0)),
                Some(&self.flow_cache),
            ),
            Item::Paragraph(text) => {
                let logical = Some(self.logical_identity(0));
                let find = self.find.map(|_| "");
                if text.display_formula().is_some() {
                    let identity = selection::logical_identity(&self.item, &self.path);
                    display_math_block(
                        settings,
                        text,
                        self.target,
                        find,
                        logical,
                        Some((
                            self.reader_memory.clone(),
                            self.reader_context.clone(),
                            identity,
                        )),
                    )
                } else {
                    paragraph(
                        settings,
                        text,
                        self.target,
                        find,
                        logical,
                        Some(&self.flow_cache),
                    )
                }
            }
            Item::CodeBlock {
                language,
                code,
                source,
                reader_source,
                ..
            } => self.code_block(settings, language.as_deref(), code, source, reader_source),
            Item::List { start, bullets } => self.list(settings, *start, bullets),
            Item::Quote(items) => iced::widget::row![
                iced::widget::rule::vertical(4),
                self.items(items.iter(), settings),
            ]
            .height(Length::Shrink)
            .spacing(settings.spacing.0)
            .into(),
            Item::Rule => iced::widget::rule::horizontal(2).into(),
            Item::Table { columns, rows } => self.table(settings, columns, rows),
            Item::Image { .. } => self.image(item, false, settings),
        }
    }

    fn list(
        &self,
        settings: markdown::Settings,
        start: Option<u64>,
        bullets: &[markdown::Bullet],
    ) -> Element<'static, Message> {
        let nested = markdown::Settings {
            spacing: settings.spacing * 0.6,
            ..settings
        };
        let digits = start.map(|start| {
            ((start + bullets.len() as u64).max(1) as f32)
                .log10()
                .ceil()
        });
        let style = self.style_revision(&settings);
        let rows = bullets
            .iter()
            .enumerate()
            .map(|(index, bullet)| {
                let renderer = self.child(index as u32);
                let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                    bullet;
                let descendants = renderer.logical_descendants(items);
                let key = selection::logical_identity(&self.item, &renderer.path);
                let revision = {
                    use std::hash::{Hash, Hasher};
                    let mut revision = renderer.node_revision(&style);
                    // A number's width allows for the list's last one.
                    (start, digits.map(f32::to_bits)).hash(&mut revision);
                    revision.finish()
                };
                let mut descriptor = virtualized::Row::new(
                    key,
                    revision,
                    renderer.stats().estimate(nested) + settings.spacing.0 * 0.75,
                    None,
                    move || {
                        let prose_document::Node::Bullet(bullet) = renderer.node() else {
                            unreachable!("bullet path")
                        };
                        let (items, task): (_, Option<Element<'static, Message>>) = match bullet {
                            markdown::Bullet::Point { items } => (items, None),
                            markdown::Bullet::Task { items, done } => (
                                items,
                                Some(
                                    widget::container(
                                        crate::text_selection::markdown_blocks::task(
                                            settings, *done,
                                        ),
                                    )
                                    .center_y(
                                        iced::widget::text::LineHeight::default()
                                            .to_absolute(settings.text_size),
                                    )
                                    .into(),
                                ),
                            ),
                        };
                        let number: Option<Element<'static, Message>> = start.map(|start| {
                            iced::widget::text(format!("{}.", index as u64 + start))
                                .font(settings.style.font)
                                .size(settings.text_size)
                                .align_x(iced::alignment::Horizontal::Right)
                                .width(
                                    settings.text_size
                                        * ((digits.unwrap_or(1.0) / 2.0).ceil() + 1.0),
                                )
                                .into()
                        });
                        let marker = match (number, task) {
                            (Some(number), Some(task)) => iced::widget::row![number, task]
                                .spacing(settings.spacing.0)
                                .into(),
                            (Some(marker), None) | (None, Some(marker)) => marker,
                            (None, None) => iced::widget::text("•")
                                .font(settings.style.font)
                                .size(settings.text_size)
                                .into(),
                        };
                        let mut prefix = start.map_or_else(
                            || "-".to_owned(),
                            |start| format!("{}.", index as u64 + start),
                        );
                        if let markdown::Bullet::Task { done, .. } = bullet {
                            prefix.push_str(if *done { " [x]" } else { " [ ]" });
                        }
                        widget::container(
                            iced::widget::row![
                                marker,
                                selection::wrap(
                                    renderer.items(items.iter(), nested),
                                    selection::Kind::ListItem(prefix)
                                )
                            ]
                            .spacing(settings.spacing.0),
                        )
                        .padding(iced::Padding::ZERO.bottom(settings.spacing.0 * 0.75))
                        .into()
                    },
                );
                descriptor.descendants = descendants;
                descriptor.anchor = true;
                descriptor
            })
            .collect();
        widget::container(virtualized::column(rows, Default::default()))
            .padding(if start.is_none() {
                iced::Padding::ZERO
                    .left(settings.spacing.0)
                    .right(settings.spacing.0)
            } else {
                iced::Padding::ZERO
            })
            .into()
    }

    fn table(
        &self,
        settings: markdown::Settings,
        columns: &[markdown::Column],
        rows: &[markdown::Row],
    ) -> Element<'static, Message> {
        // One whose pictures all stay on the web is links, and stays compact.
        let shows = |item: &markdown::Item| {
            matches!(item, markdown::Item::Image { url, .. }
                if self.figures.look(url) != images::figure::Look::Absent)
        };
        let measured = self.document.columns(&self.path[self.root_path..]);
        if holds_pictures(columns, rows, measured)
            && rows.iter().flat_map(|row| &row.cells).flatten().any(shows)
        {
            return self.picture_table(settings, columns, rows);
        }
        // Columns are sized from their text, measured with the document, so
        // independently mounted rows agree without shaping every hidden cell,
        // and fitted to the table's width as it is laid out.
        let padding = [settings.spacing.0 / 2.0, settings.spacing.0];
        let unmeasured;
        let measures = if measured.len() == columns.len() {
            measured
        } else {
            // Not expected; columns then want about the width they all had
            // before they were measured.
            unmeasured = vec![
                table_layout::Measure {
                    line: 1_800,
                    word: 720,
                    minimum: 0,
                };
                columns.len()
            ];
            &unmeasured
        };
        let widths = table_layout::Columns::new(measures, settings.text_size.0, 2.0 * padding[1]);
        let alignments: Arc<[_]> = columns.iter().map(alignment).collect::<Vec<_>>().into();
        let style = {
            use std::hash::Hash;
            let mut style = self.style_revision(&settings);
            for alignment in alignments.iter() {
                std::mem::discriminant(alignment).hash(&mut style);
            }
            // A streamed row can widen a column and narrow the others, which
            // changes how every row wraps, so its measured height with them.
            measures.hash(&mut style);
            style
        };
        let last_row = rows.len();
        let descriptors = (0..=last_row)
            .map(|row| {
                use std::hash::{Hash, Hasher};
                let renderer = self.child(row as u32);
                let has_divider = row < last_row;
                let mut revision = renderer.node_revision(&style);
                has_divider.hash(&mut revision);
                let revision = revision.finish();
                let style = style.clone();
                let key = selection::logical_identity(&self.item, &renderer.path);
                let descendants = renderer.descendants(false);
                let row_estimate = renderer.stats().estimate(settings) + settings.spacing.0;
                let estimate = row_estimate
                    + if has_divider {
                        design::BORDER_WIDTH
                    } else {
                        0.0
                    };
                let alignments = alignments.clone();
                let widths = widths.clone();
                let mut descriptor =
                    virtualized::Row::new(key, revision, estimate, None, move || {
                        let descriptors = alignments
                            .iter()
                            .enumerate()
                            .map(|(column, alignment)| {
                                let renderer = renderer.child(column as u32);
                                let key =
                                    selection::logical_identity(&renderer.item, &renderer.path);
                                let alignment = *alignment;
                                let prose_document::Node::Items(_items) = renderer.node() else {
                                    unreachable!("cell path")
                                };
                                let descendants = renderer.descendants(true);
                                let mut revision = renderer.node_revision(&style);
                                column.hash(&mut revision);
                                let widths = widths.clone();
                                let mut descriptor = virtualized::Row::new(
                                    key,
                                    revision.finish(),
                                    widths.width(column),
                                    None,
                                    move || {
                                        widths.cell(
                                            column,
                                            widget::container(selection::wrap(
                                                renderer.items_at(settings),
                                                selection::Kind::Cell { row, column },
                                            ))
                                            .width(Length::Fill)
                                            .align_x(alignment)
                                            .padding(padding),
                                        )
                                    },
                                );
                                descriptor.descendants = descendants;
                                descriptor
                            })
                            .collect();
                        let line = virtualized::row(descriptors, row_estimate, Default::default());
                        if has_divider {
                            widget::column::with_children(vec![line, step::hairline_divider()])
                                .width(Length::Fill)
                                .into()
                        } else {
                            line
                        }
                    });
                descriptor.descendants = descendants;
                descriptor.anchor = true;
                descriptor
            })
            .collect();
        let table = widths.body(virtualized::column(descriptors, Default::default()));
        let rail = design::SCROLLBAR_GUTTER + settings.spacing.0 / 2.0;
        let table = scroll::block(
            crate::interaction::overflow_fade_x_with_rail(
                iced::widget::scrollable(selection::wrap(
                    table,
                    selection::Kind::Table {
                        columns: columns.len(),
                        rows: rows.len() + 1,
                    },
                ))
                .direction(iced::widget::scrollable::Direction::Horizontal(
                    design::scrollbar(),
                ))
                .id(scroll::block_id(
                    self.target,
                    self.reader_context.as_deref(),
                    selection::logical_identity(&self.item, &self.path),
                ))
                .spacing(settings.spacing.0 / 2.0),
                self.surface,
                rail,
            ),
            self.reader_memory.clone(),
            self.reader_context.clone(),
            selection::logical_identity(&self.item, &self.path),
            false,
        );
        widths.fitted(table)
    }

    /// A table [`holds_pictures`] is of: each row's pictures beside each other
    /// where there is room, else one above the other, each beneath its
    /// column's heading. It is selected and copied as the table it is.
    fn picture_table(
        &self,
        settings: markdown::Settings,
        columns: &[markdown::Column],
        rows: &[markdown::Row],
    ) -> Element<'static, Message> {
        let grids = rows.iter().enumerate().map(|(row, cells)| {
            let mut least = Some(0.0_f32);
            let pictures = cells
                .cells
                .iter()
                .zip(columns)
                .enumerate()
                .map(|(column, (cell, heading))| {
                    let heading = if row == 0 {
                        // The one the reader selects and finds.
                        selection::wrap(
                            self.child(0).child(column as u32).items_at(settings),
                            selection::Kind::Cell { row: 0, column },
                        )
                    } else {
                        let name = heading.header.iter().find_map(|item| match item {
                            markdown::Item::Paragraph(text) => Some(text.plain()),
                            _ => None,
                        });
                        design::caption(name.as_deref().unwrap_or_default().to_owned()).into()
                    };
                    let mut place = widget::column::with_capacity(2)
                        .push(heading)
                        .spacing(step::GAP_XS);
                    if let [item @ markdown::Item::Image { url, .. }] = cell.as_slice() {
                        let picture = self.child(row as u32 + 1).child(column as u32).child(0);
                        // One not shown has a line that needs the whole width.
                        least = match self.figures.look(url) {
                            images::figure::Look::Picture(size) => {
                                least.map(|least| least.max(picture_grid::least_width(size)))
                            }
                            images::figure::Look::Coming => {
                                least.map(|least| least.max(picture_grid::least_width(None)))
                            }
                            images::figure::Look::Absent => None,
                        };
                        place = place.push(selection::wrap(
                            picture.image(item, false, settings),
                            selection::Kind::Cell {
                                row: row + 1,
                                column,
                            },
                        ));
                    }
                    place.into()
                })
                .collect();
            picture_grid::grid(pictures, least, step::GAP_M)
        });
        selection::wrap(
            widget::column::with_children(grids.collect::<Vec<_>>()).spacing(step::GAP_M),
            selection::Kind::Table {
                columns: columns.len(),
                rows: rows.len() + 1,
            },
        )
    }

    /// A fenced block on the sunken surface commands and outputs use, drawn
    /// from its cached spans in the palette the editor's syntax theme chose
    /// for the current appearance.
    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&str>,
        code: &Arc<str>,
        source: &Arc<str>,
        reader_source: &super::reader_source::Source,
    ) -> Element<'static, Message> {
        let highlight = self.palette.get(language, code).cloned();
        let text = code_text_with_lines(
            source.clone(),
            self.document.code_lines(&self.path[self.root_path..]),
            highlight,
            settings.code_size,
            CodeBlock::FONT,
            self.target,
            self.find.map(|_| ""),
            Some(self.logical(Arc::from(""), 0)),
            Some(self.flow_cache.clone()),
            Some(reader_source.clone()),
        );
        step::code_frame(
            scroll::block_source(
                crate::interaction::overflow_fade_x_with_rail(
                    widget::scrollable(scroll::minimum_width(
                        widget::container(text).padding(design::with_horizontal_rail(
                            iced::Padding::from([step::GAP_S, step::GAP_M]),
                        )),
                        self.reader_memory.reader_width_for(
                            self.reader_context.as_deref(),
                            selection::logical_identity(&self.item, &self.path),
                            reader_source,
                        ),
                    ))
                    .direction(iced::widget::scrollable::Direction::Horizontal(
                        design::scrollbar(),
                    ))
                    .id(scroll::block_id(
                        self.target,
                        self.reader_context.as_deref(),
                        selection::logical_identity(&self.item, &self.path),
                    )),
                    design::sunken,
                    design::SCROLLBAR_GUTTER,
                ),
                self.reader_memory.clone(),
                self.reader_context.clone(),
                selection::logical_identity(&self.item, &self.path),
                false,
                Some(reader_source.clone()),
            ),
            Some(
                language
                    .and_then(syntax_fences::fence_language)
                    .unwrap_or("Code")
                    .to_owned(),
            ),
            Some(Action::CopySharedCode(self.target, code.clone())),
            super::text_copy::CopyState::Ready,
        )
    }
}

fn heading(
    settings: markdown::Settings,
    level: markdown::HeadingLevel,
    text: &markdown::Text,
    index: usize,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<&flow_layout::Cache>,
) -> Element<'static, Message> {
    use markdown::HeadingLevel;
    widget::container(paragraph(
        markdown::Settings {
            text_size: match level {
                HeadingLevel::H1 => settings.h1_size,
                HeadingLevel::H2 => settings.h2_size,
                HeadingLevel::H3 => settings.h3_size,
                HeadingLevel::H4 => settings.h4_size,
                HeadingLevel::H5 => settings.h5_size,
                HeadingLevel::H6 => settings.h6_size,
            },
            style: heading_style(settings, level),
            ..settings
        },
        text,
        target,
        find,
        logical,
        flow_cache,
    ))
    .padding(iced::Padding::ZERO.top(if index > 0 {
        settings.text_size.0 / 2.0
    } else {
        0.0
    }))
    .into()
}

/// The style a heading's text is set in.
///
/// The three largest levels are told from a paragraph by their size. The
/// scale is compact, so the three smallest are the body's own size, and
/// without a weight of their own a `####` heading read as one more line of
/// the paragraph under it.
fn heading_style(settings: markdown::Settings, level: markdown::HeadingLevel) -> markdown::Style {
    use markdown::HeadingLevel;
    match level {
        HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3 => settings.style,
        HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => markdown::Style {
            font: iced::Font {
                weight: iced::font::Weight::Semibold,
                ..settings.style.font
            },
            ..settings.style
        },
    }
}

fn leaf_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
) -> Element<'static, Message> {
    if let Some(logical) = logical {
        selectable_prose::logical_text(spans, size, font, target, find, logical)
    } else {
        selectable_prose::text(spans, size, font, target, find)
    }
}

/// Read-only code shares one source, and only styles/shapes bounded mounted
/// ranges. The logical block keeps source newlines intact for selection/copy.
pub(super) fn code_text(
    text: Arc<str>,
    highlight: Option<Highlight>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<flow_layout::Cache>,
    reader_source: Option<reader_source::Source>,
) -> Element<'static, Message> {
    code_text_with_lines(
        text,
        None,
        highlight,
        size,
        font,
        target,
        find,
        logical,
        flow_cache,
        reader_source,
    )
}

fn code_text_with_lines(
    text: Arc<str>,
    lines: Option<virtualized::LineRanges>,
    highlight: Option<Highlight>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<flow_layout::Cache>,
    reader_source: Option<reader_source::Source>,
) -> Element<'static, Message> {
    if text.len() <= CodeBlock::PARAGRAPH {
        let spans = highlight
            .map(|highlight| highlight.all(&text))
            .filter(|spans| !spans.is_empty())
            .unwrap_or_else(|| vec![Span::new(text.to_string())].into());
        return leaf_text(spans, size, font, target, find, logical);
    }
    let find = find.map(|_| find_navigation::render_revision(target));
    let ranges = lines.unwrap_or_else(|| virtualized::LineRanges::new(&text));
    let line_height = iced::widget::text::LineHeight::default()
        .to_absolute(size)
        .0;
    use std::hash::{Hash, Hasher};
    let mut revision = crate::fingerprint::hasher();
    (
        Arc::as_ptr(&text) as *const u8 as usize,
        &find,
        font,
        size.0.to_bits(),
    )
        .hash(&mut revision);
    let line_source = logical
        .as_ref()
        .map(|logical| (logical.identity, logical.start));
    virtualized::lines(
        ranges,
        revision.finish(),
        line_height,
        line_source,
        move |range| {
            let logical = logical.clone().map(|mut logical| {
                logical.start += range.start;
                logical.block = Some(text.clone());
                logical
            });
            // Keep the real LF/CRLF bytes even for blank physical lines.
            // A spacer cannot represent their caret or selection endpoints.
            if matches!(&text[range.clone()], "\n" | "\r\n") {
                return cosmic::widget::container(leaf_text(
                    vec![Span::new(text[range].to_owned())].into(),
                    size,
                    font,
                    target,
                    find.map(|_| ""),
                    logical,
                ))
                .height(line_height)
                .into();
            }
            code_line(
                text.clone(),
                highlight.clone(),
                range,
                size,
                font,
                target,
                find,
                logical,
                flow_cache.clone(),
                reader_source.clone(),
            )
        },
    )
}

fn code_line(
    text: Arc<str>,
    highlight: Option<Highlight>,
    range: std::ops::Range<usize>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<u64>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<flow_layout::Cache>,
    reader_source: Option<reader_source::Source>,
) -> Element<'static, Message> {
    if range.len() > 2048
        && let (Some(cache), Some(source)) = (flow_cache, reader_source)
    {
        // The worker shapes the complete physical line with its original
        // ligatures, Bidi context and tab stops; display projection may cull
        // glyphs but never introduces an artificial source boundary.
        use std::hash::{Hash, Hasher};
        let mut key = crate::fingerprint::hasher();
        (
            "code-line",
            logical.as_ref().map(|logical| logical.identity),
            logical
                .as_ref()
                .map_or(range.start, |logical| logical.start),
        )
            .hash(&mut key);
        let flow = cache.code_entry(key.finish(), text, range, highlight, source);
        return selectable_prose::flow_source_optional(
            size,
            font,
            target,
            find.map(|_| ""),
            logical,
            flow,
        );
    }
    let styled = match highlight {
        Some(highlight) => highlight.spans(&text, range),
        None => vec![Span::new(text[range].to_owned())].into(),
    };
    leaf_text(styled, size, font, target, find.map(|_| ""), logical)
}

/// A bounded visual chunk. Copy and selection keep the original logical
/// paragraph, so splitting here introduces no whitespace into clipboard text.
#[cfg(test)]
pub(super) fn chunk_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    const BYTES: usize = 2048;
    const LINES: usize = 40;
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + BYTES).min(text.len());
        use unicode_segmentation::UnicodeSegmentation;
        let boundary = text[start..]
            .grapheme_indices(true)
            .map(|(at, _)| start + at)
            .chain(std::iter::once(text.len()))
            .take_while(|at| *at <= end)
            .last()
            .unwrap_or(start);
        if boundary > start {
            end = boundary;
        } else {
            end = start + text[start..].graphemes(true).next().map_or(0, str::len);
        }
        if let Some((line, _)) = text[start..end].match_indices('\n').nth(LINES - 1) {
            end = start + line + 1;
        }
        // Prefer a source whitespace boundary near the cap. A giant token is
        // still bounded and wraps with the same glyph fallback as short prose.
        if end < text.len()
            && let Some((at, grapheme)) = text[start..end]
                .grapheme_indices(true)
                .rev()
                .find(|(_, grapheme)| grapheme.chars().all(char::is_whitespace))
        {
            let boundary = start + at + grapheme.len();
            if boundary >= start + BYTES / 2 {
                end = boundary;
            }
        }
        ranges.push(start..end);
        start = end;
    }
    ranges
}

pub(super) fn paragraph(
    settings: markdown::Settings,
    text: &markdown::Text,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<&flow_layout::Cache>,
) -> Element<'static, Message> {
    // Display math is centered when it fits (down to `DISPLAY_MIN_SCALE`) and
    // scrolls horizontally when wider than that floor.
    if text.display_formula().is_some() {
        return display_math_block(settings, text, target, find, logical, None);
    }
    paragraph_text(settings, text, target, find, logical, flow_cache)
}

fn display_math_block(
    settings: markdown::Settings,
    text: &markdown::Text,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    remember: Option<(scroll::Memory, Option<String>, u64)>,
) -> Element<'static, Message> {
    let room = std::rc::Rc::new(std::cell::Cell::new(f32::INFINITY));
    let shown = selectable_prose::display_math_text(
        text.spans(settings.style),
        text.inlines(),
        settings.text_size,
        settings.style.font,
        target,
        find,
        logical,
        room.clone(),
    );
    let inner: Element<'static, Message> = Element::new(DisplayMathBox {
        content: shown,
        room: room.clone(),
        outer: false,
    });
    let mut scroller = iced::widget::scrollable(inner)
        .direction(iced::widget::scrollable::Direction::Horizontal(
            design::scrollbar(),
        ))
        .width(Length::Fill);
    let content: Element<'static, Message> = match remember {
        Some((memory, context, identity)) => {
            scroller = scroller.id(scroll::block_id(target, context.as_deref(), identity));
            scroll::block(scroller, memory, context, identity, false)
        }
        None => scroller.into(),
    };
    Element::new(DisplayMathBox {
        content,
        room,
        outer: true,
    })
}

/// Outer/inner pair around a display-math horizontal `scrollable`:
/// - `outer == true` records the column's available width into `room` before
///   the scrollable removes the horizontal bound for its child;
/// - `outer == false` centers formulas that fit within `room` (zero scroll
///   travel, no bottom gutter) and reserves [`design::SCROLLBAR_GUTTER`] below
///   over-wide formulas so the horizontal scrollbar never overlaps the math.
struct DisplayMathBox {
    content: Element<'static, Message>,
    room: std::rc::Rc<std::cell::Cell<f32>>,
    outer: bool,
}

impl DisplayMathBox {
    fn child_layout<'a>(&self, layout: iced::advanced::Layout<'a>) -> iced::advanced::Layout<'a> {
        layout
            .children()
            .next()
            .expect("DisplayMathBox has one child")
            .with_virtual_offset(layout.virtual_offset())
    }
}

impl iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer> for DisplayMathBox {
    fn size(&self) -> iced::Size<Length> {
        if self.outer {
            iced::Size::new(Length::Fill, Length::Shrink)
        } else {
            iced::Size::new(Length::Shrink, Length::Shrink)
        }
    }

    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::stateless()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::None
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        if self.outer {
            self.room.set(limits.max().width);
            let child =
                self.content
                    .as_widget_mut()
                    .layout(&mut tree.children[0], renderer, limits);
            let size = limits.resolve(Length::Fill, Length::Shrink, child.size());
            return iced::advanced::layout::Node::with_children(size, vec![child]);
        }
        let child =
            self.content
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, &limits.loose());
        let available = self.room.get();
        let size = child.size();
        if !available.is_finite() {
            return iced::advanced::layout::Node::with_children(size, vec![child]);
        }
        if size.width <= available + 0.5 {
            let x = ((available - size.width) / 2.0).max(0.0);
            let moved = child.move_to(iced::Point::new(x, 0.0));
            iced::advanced::layout::Node::with_children(
                iced::Size::new(available, size.height),
                vec![moved],
            )
        } else {
            iced::advanced::layout::Node::with_children(
                iced::Size::new(size.width, size.height + design::SCROLLBAR_GUTTER),
                vec![child],
            )
        }
    }

    fn operate(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        let child = self.child_layout(layout);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], child, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        let child = self.child_layout(layout);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            self.child_layout(layout),
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            self.child_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>>
    {
        let child = self.child_layout(layout);
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            child,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(self.child_layout(layout), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            self.child_layout(layout),
            renderer,
            destinations,
        );
    }
}

fn paragraph_text(
    settings: markdown::Settings,
    text: &markdown::Text,
    target: Target,
    find: Option<&str>,
    logical: Option<selectable_prose::Logical>,
    flow_cache: Option<&flow_layout::Cache>,
) -> Element<'static, Message> {
    if text.display_formula().is_none()
        && text.len() > 2048
        && let Some(cache) = flow_cache
        && let Some(logical) = logical.clone()
    {
        let flow = cache.markdown_entry(logical.identity, text.clone(), settings.style);
        return selectable_prose::flow_source(
            settings.text_size,
            settings.style.font,
            target,
            find,
            logical,
            flow,
        );
    }
    selectable_prose::labelled_text(
        text.spans(settings.style),
        text.inlines(),
        settings.text_size,
        settings.style.font,
        target,
        find,
        logical,
    )
}

/// A table column's alignment as the layout takes it.
///
/// iced hands the alignment over as `pulldown_cmark`'s own type without
/// re-exporting it, and naming it would make the parser a dependency of this
/// crate for the sake of one match; its variant names are the contract.
fn alignment(column: &markdown::Column) -> iced::alignment::Horizontal {
    match format!("{:?}", column.alignment).as_str() {
        "Center" => iced::alignment::Horizontal::Center,
        "Right" => iced::alignment::Horizontal::Right,
        _ => iced::alignment::Horizontal::Left,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block is kept apart from its row, so it needs the accent too: a
    /// rebuilt row would otherwise reuse a block's old link colours (#3583).
    #[test]
    fn a_new_accent_builds_each_block_again() {
        use cosmic::cosmic_theme::palette::Srgba;
        use std::hash::Hasher;
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: "A [link](https://example.com) and `code`.".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let renderer = renderer_for_test(
            &cached,
            &[],
            Target {
                card: CardId::new(),
                generation: 0,
            },
        );
        let revision = |accent: Srgba| {
            let mut theme = cosmic::Theme::dark().cosmic().clone();
            theme.accent.base = accent;
            theme.accent_text = Some(accent);
            let theme = cosmic::Theme::system(Arc::new(theme));
            renderer
                .block_revision(&design::markdown_settings(&theme, design::TEXT_TRANSCRIPT))
                .finish()
        };
        let blue = Srgba::new(0.2, 0.4, 0.9, 1.0);
        assert_eq!(revision(blue), revision(blue));
        assert_ne!(revision(blue), revision(Srgba::new(0.9, 0.5, 0.1, 1.0)));
    }

    /// While an answer streams, each update installs a new revision of it.
    /// A block or row is kept by its own content, so only the block that
    /// grew is built, laid out and diffed again; the rest stay as they were
    /// (#7161). A new syntax theme still draws its fences again.
    #[test]
    fn a_streamed_append_keys_anew_only_the_block_it_grew() {
        use std::hash::Hasher;
        let theme = crate::settings::SyntaxTheme::Auto;
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let head = "First paragraph.\n\n```rust\nfn main() { let x = 1; }\n```\n\n\
                    - one\n- [x] two\n\n> quoted\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\n";
        // The top-level blocks, a bullet, a table row and a table cell.
        let paths: [&[u32]; 9] = [
            &[0],
            &[1],
            &[2],
            &[3],
            &[4],
            &[5],
            &[2, 1],
            &[4, 1],
            &[4, 1, 0],
        ];
        let keys = |cached: &CachedItem| {
            let root = renderer(cached, target, None, design::base);
            paths
                .iter()
                .map(|path| {
                    let mut renderer = root.clone();
                    renderer.path.extend_from_slice(path);
                    renderer.block_revision(&settings).finish()
                })
                .collect::<Vec<_>>()
        };
        let mut cached = CachedItem::updated(
            &ItemContent::Text {
                text: format!("{head}The last"),
                thinking: false,
                phase: chat::Phase::Final,
            },
            theme,
            None,
            false,
            true,
            None,
        );
        assert_eq!(cached.markdown.items().len(), 6);
        let before = keys(&cached);
        let revision = cached.revision;
        cached.extend(&format!("{head}The last paragraph grows"), true, theme);
        assert_ne!(cached.revision, revision, "the item has a new revision");
        let after = keys(&cached);
        assert_eq!(after[..5], before[..5], "earlier blocks keep their keys");
        assert_eq!(after[6..], before[6..], "and so do their rows and cells");
        assert_ne!(after[5], before[5], "the grown paragraph is keyed anew");

        // A block's links, copy buttons and scroll memory act on its card and
        // the item's handles, so a kept block never outlives either.
        let elsewhere = Target {
            card: CardId::new(),
            generation: 0,
        };
        let mut moved = renderer(&cached, elsewhere, None, design::base);
        moved.path.push(0);
        assert_ne!(moved.block_revision(&settings).finish(), after[0]);
        let presented_anew = CachedItem::new(
            &ItemContent::Text {
                text: format!("{head}The last paragraph grows"),
                thinking: false,
                phase: chat::Phase::Final,
            },
            theme,
        );
        assert_ne!(keys(&presented_anew)[0], after[0]);

        cached.rehighlight(crate::settings::SyntaxTheme::SolarizedDark);
        let recoloured = keys(&cached);
        assert_ne!(recoloured[1], after[1], "a recoloured fence is drawn again");
        assert_eq!(recoloured[0], after[0], "text without a fence is kept");
        assert_eq!(recoloured[2..], after[2..]);

        // A full-context layout arriving for the item is drawn by every
        // block, as a kept block lays out from the one it was built with.
        cached.flow_revision = CachedItem::next_revision();
        let reflowed = keys(&cached);
        assert!(
            reflowed
                .iter()
                .zip(&recoloured)
                .all(|(new, old)| new != old),
            "a layout that arrives builds the blocks again"
        );
    }

    #[test]
    fn ordered_tasks_keep_native_numbers_checked_state_and_copied_markers() {
        use iced::advanced::{Layout, layout, widget::Tree};
        use iced_accessibility::accesskit::{Role, Toggled};

        let source = "8. [x] Finished\n9. [ ] Pending\n   1. [x] Nested finished\n   2. Ordinary nested item\n\n- [ ] Unordered pending\n- Ordinary bullet\n";
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            for width in [360.0, 900.0] {
                let mut element = view(
                    &cached,
                    design::markdown_settings(&theme, design::TEXT_TRANSCRIPT),
                    target,
                    None,
                );
                let mut tree = Tree::new(element.as_widget());
                let renderer = crate::app::tests::headless_renderer();
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 1200.0)),
                );
                let accessible = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    iced::mouse::Cursor::Unavailable,
                );
                let nodes: Vec<_> = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .collect();
                assert_eq!(
                    nodes
                        .iter()
                        .filter(|node| node.node().role() == Role::CheckBox)
                        .map(|node| node.node().toggled())
                        .collect::<Vec<_>>(),
                    [
                        Some(Toggled::True),
                        Some(Toggled::False),
                        Some(Toggled::True),
                        Some(Toggled::False)
                    ],
                    "ordered, nested and unordered tasks retain their real native checkbox states"
                );
                for marker in ["8.", "9.", "1.", "2.", "•"] {
                    assert!(
                        nodes.iter().any(|node| node.node().label() == Some(marker)),
                        "numbering and ordinary list markers remain visible: {marker}"
                    );
                }
            }
        }

        // Native app defaults come from the desktop interface font; Markdown
        // carries its own explicit font. Make that mismatch deliberate rather
        // than letting the usual default SansSerif mask a missing marker font.
        use iced::advanced::{renderer::Headless, text::Paragraph as _, widget::tree::Tag};
        type Paragraph = <cosmic::Renderer as iced::advanced::text::Renderer>::Paragraph;
        type TextState = iced::advanced::widget::text::State<Paragraph>;
        fn markers(tree: &Tree, out: &mut Vec<(String, iced::Font, f32)>) {
            if tree.tag == Tag::of::<TextState>() {
                let state = tree.state.downcast_ref::<TextState>();
                let content = state.paragraph.content();
                if matches!(content, "8." | "9." | "1." | "2." | "•") {
                    out.push((
                        content.to_owned(),
                        state.paragraph.raw().font(),
                        state.paragraph.raw().size().0,
                    ));
                }
            }
            for child in &tree.children {
                markers(child, out);
            }
        }
        let default_font = iced::Font::MONOSPACE;
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cosmic::Renderer::new(
                default_font,
                iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("actual headless renderer with a distinct interface font");
        let mut tree = None;
        for font in [
            iced::Font::DEFAULT,
            iced::Font {
                family: iced::font::Family::Serif,
                ..iced::Font::DEFAULT
            },
        ] {
            let mut settings =
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
            settings.style.font = font;
            assert_ne!(font, default_font, "fixture must expose renderer fallback");
            let mut element = view(&cached, settings, target, None);
            let tree = tree.get_or_insert_with(|| Tree::new(element.as_widget()));
            element.as_widget_mut().diff(tree);
            let _ = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(520.0, 1200.0)),
            );
            let mut actual = Vec::new();
            markers(tree, &mut actual);
            assert_eq!(
                actual
                    .iter()
                    .map(|marker| marker.0.as_str())
                    .collect::<Vec<_>>(),
                ["8.", "9.", "1.", "2.", "•"]
            );
            for (marker, actual_font, size) in actual {
                assert_eq!(
                    actual_font, font,
                    "native marker {marker} follows the prose family"
                );
                assert_eq!(
                    size, settings.text_size.0,
                    "existing marker size remains unchanged"
                );
            }
        }

        let mut builder = selection::Catalog::builder();
        builder.markdown("checklist", &[0], cached.markdown.items());
        let catalog = builder.finish();
        let (start, end) = catalog.endpoints().unwrap();
        let expected = "8. [x] Finished\n9. [ ] Pending\n   1. [x] Nested finished\n   2. Ordinary nested item\n- [ ] Unordered pending\n- Ordinary bullet";
        assert_eq!(catalog.copy(start, end).as_deref(), Some(expected));
        assert_eq!(catalog.copy(end, start).as_deref(), Some(expected));
    }

    #[test]
    fn ordered_wrapped_tasks_align_markers_with_first_line_and_keep_authored_state() {
        use iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use iced::{Event, Point, Rectangle, Size, mouse};
        use iced_accessibility::accesskit::{Role, Toggled};

        let label = "Pending wrapped follow-up: review the wide conversation transcript, then resize to the narrow window and confirm that this deliberately long checklist label wraps onto multiple lines while its number and unchecked box stay aligned with the first line; nested completed tasks and ordinary numbered items must remain readable and unchanged.";
        let source = format!(
            "Ordered checklist\n\n8. [x] Finished\n9. [ ] Pending\n   1. [x] Nested finished\n   2. Ordinary nested item\n\n10. [ ] {label}\n\n- [ ] Unordered pending\n- Ordinary bullet\n\nThe numbered checklist must show both numbering and completion state. Task markers are read-only transcript content.\n"
        );
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let settings = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT);
            let line = iced::widget::text::LineHeight::default()
                .to_absolute(settings.text_size)
                .0 as f64;
            let mut heights = Vec::new();
            for width in [360.0, 900.0] {
                let mut element = view(&cached, settings, target, None);
                let mut tree = Tree::new(element.as_widget());
                let renderer = crate::app::tests::headless_renderer();
                let viewport = Rectangle::with_size(Size::new(width, 1200.0));
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, viewport.size()),
                );
                let accessible = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                let nodes: Vec<_> = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .collect();
                let checks: Vec<_> = nodes
                    .iter()
                    .filter(|node| node.node().role() == Role::CheckBox)
                    .map(|node| node.node().bounds().expect("actual checkbox geometry"))
                    .collect();
                assert_eq!(checks.len(), 5);
                for (index, number, body) in [
                    (0, "8.", "Finished"),
                    (1, "9.", "Pending"),
                    (2, "1.", "Nested finished"),
                    (3, "10.", label),
                ] {
                    let number = nodes
                        .iter()
                        .find(|node| node.node().label() == Some(number))
                        .unwrap()
                        .node()
                        .bounds()
                        .expect("actual ordered number geometry");
                    let text = nodes
                        .iter()
                        .find(|node| node.node().value() == Some(body))
                        .unwrap()
                        .node()
                        .bounds()
                        .expect("actual selectable body geometry");
                    let check = checks[index];
                    assert!(number.x1 <= check.x0 && check.x1 < text.x0);
                    assert!(text.x1 <= f64::from(width) + 0.01);
                    assert!(check.y0 >= text.y0 - 0.01);
                    assert!(check.y1 <= text.y0 + line + 0.01);
                    assert!((number.y0 - text.y0).abs() <= 0.01);
                    if index == 3 {
                        assert!(text.y1 - text.y0 > line, "the label must actually wrap");
                        heights.push(text.y1 - text.y0);
                    }
                }
                assert!(
                    checks[2].x0 > checks[0].x0,
                    "nested task retains its indent"
                );
                // Transcript checkboxes have no edit callback. Exercise the
                // real widget's pointer path and re-read authored state.
                let mut messages = Vec::new();
                for check in checks {
                    let cursor = mouse::Cursor::Available(Point::new(
                        ((check.x0 + check.x1) / 2.0) as f32,
                        ((check.y0 + check.y1) / 2.0) as f32,
                    ));
                    for event in [
                        mouse::Event::ButtonPressed(mouse::Button::Left),
                        mouse::Event::ButtonReleased(mouse::Button::Left),
                    ] {
                        element.as_widget_mut().update(
                            &mut tree,
                            &Event::Mouse(event),
                            Layout::new(&node),
                            cursor,
                            &renderer,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                            &viewport,
                        );
                    }
                }
                let after = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                assert_eq!(
                    after
                        .root()
                        .iter()
                        .chain(after.children())
                        .filter(|node| node.node().role() == Role::CheckBox)
                        .map(|node| node.node().toggled())
                        .collect::<Vec<_>>(),
                    [
                        Some(Toggled::True),
                        Some(Toggled::False),
                        Some(Toggled::True),
                        Some(Toggled::False),
                        Some(Toggled::False)
                    ],
                );
            }
            assert!(
                heights[0] > heights[1],
                "narrower layout adds wrapped lines"
            );
        }
    }

    #[test]
    fn prepared_palette_maps_are_shared_across_views_in_both_appearances() {
        let theme = crate::settings::SyntaxTheme::Auto;
        let body = (0..200)
            .map(|index| format!("```rust\nlet value = {index};\n```\n\n"))
            .collect::<String>();
        let mut cached = CachedItem::new(
            &ItemContent::Text {
                text: body,
                thinking: false,
                phase: chat::Phase::Final,
            },
            theme,
        );
        cached.fences = cached.fences.reusable().publish();
        let prepared = [cached.fences.palette(false), cached.fences.palette(true)];
        for _ in 0..1000 {
            for dark in [false, true] {
                assert!(
                    cached
                        .fences
                        .palette(dark)
                        .ptr_eq(&prepared[usize::from(dark)])
                );
            }
        }
        let retained = prepared[0].watch();
        drop(prepared);
        drop(cached);
        preparation::retirement_barrier();
        assert!(!retained());
    }
    #[test]
    fn huge_inline_paragraph_does_not_materialize_presentation_on_ui_layout() {
        use iced::advanced::{layout, widget::Tree};
        let source =
            "**bold** ordinary *emphasis* [link](https://example.com) `code` ".repeat(4000);
        let content = markdown::Content::parse(&source);
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("paragraph fixture")
        };
        let before = markdown::materialized_bytes();
        let cache = flow_layout::Cache::default();
        let mut element = paragraph(
            design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
            text,
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
            Some(selectable_prose::Logical::new(7, 0)),
            Some(&cache),
        );
        let mut tree = Tree::new(&element);
        element.as_widget_mut().layout(
            &mut tree,
            &crate::app::tests::headless_renderer(),
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, f32::INFINITY)),
        );
        assert_eq!(
            markdown::materialized_bytes(),
            before,
            "UI realization must not copy full plain text or style thousands of inline spans"
        );
    }

    #[test]
    fn admitted_recursive_small_quotes_mount_only_native_viewport_leaves_with_find() {
        use iced::advanced::{layout, widget::Tree};
        use iced::futures::StreamExt;
        fn residents(tree: &Tree) -> (usize, usize) {
            let own = usize::from(
                tree.tag == iced::advanced::widget::tree::Tag::of::<selectable_prose::State>(),
            );
            tree.children
                .iter()
                .fold((1, own), |(widgets, leaves), child| {
                    let (nested, prose) = residents(child);
                    (widgets + nested, leaves + prose)
                })
        }
        let source = prose_document::recursive_quote_fixture(8);
        let source_bytes = source.len();
        let (mut runtime, handle) = view::prepared_runtime_for_test(&[]);
        let target = runtime.target;
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.items.push(Arc::new(chat::Item {
            id: "recursive-small-quotes".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            at: None,
            started_at: None,
        }));
        handle.publish_delta_snapshot_for_test(snapshot);
        let parsed_on_ui = markdown::parser_work_bytes_on_thread();
        let copied_on_ui = markdown::cloned_items();
        runtime.refresh();
        assert!(runtime.cache["recursive-small-quotes"].placeholder);
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let arrivals = runtime.preparation.arrivals(target).expect("a parse");
        let mut parses = runtime.preparation.subscriptions(target);
        assert_eq!(parses.len(), 1);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        let next = |subscription| {
            let recipe = iced::advanced::subscription::into_recipes(subscription)
                .pop()
                .expect("a subscription");
            executor.block_on(async {
                let mut stream = recipe.stream(iced::futures::stream::empty().boxed());
                tokio::time::timeout(Duration::from_secs(10), stream.next())
                    .await
                    .unwrap()
            })
        };
        assert!(
            next(parses.remove(0)).is_none(),
            "an admitted parse leaves its message for the window to fetch"
        );
        let Some(Message::ChatUi(told @ Action::MarkdownPrepared(_))) = next(arrivals) else {
            panic!("the window is told of the finished parse");
        };
        drop(app.handle_chat_ui(told));
        assert!(!app.chat_runtime_mut(target).unwrap().cache["recursive-small-quotes"].placeholder);
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            "FW16_RECURSIVE_NEEDLE".into(),
        ));
        assert_eq!(app.chat_runtime_mut(target).unwrap().find_matches.len(), 1);
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::empty();
        let materialized = markdown::materialized_bytes();
        let rows = virtualized::constructed_rows();
        for _ in 0..2 {
            let runtime = app.chat_runtime_mut(target).unwrap();
            let cached = &runtime.cache["recursive-small-quotes"];
            let mut element = view(
                cached,
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
                target,
                runtime.find.as_deref(),
            );
            tree.diff(&mut element);
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, f32::INFINITY)),
            );
            let (widgets, leaves) = residents(&tree);
            assert!(
                leaves > 0 && leaves < 64,
                "native short-leaf aggregate escaped the viewport: {leaves}"
            );
            assert!(
                widgets < 1500,
                "recursive native widget construction escaped viewport: {widgets}"
            );
        }
        assert!(
            virtualized::constructed_rows() - rows < 100,
            "recursive row factories remain bounded across a rebuild"
        );
        assert!(
            markdown::materialized_bytes() - materialized < source_bytes / 4,
            "only mounted native short leaves may materialize spans"
        );
        assert_eq!(
            markdown::parser_work_bytes_on_thread(),
            parsed_on_ui,
            "real parser subscriptions do not parse on the UI thread"
        );
        assert_eq!(
            markdown::cloned_items(),
            copied_on_ui,
            "native factories retain the admitted immutable graph"
        );
    }

    #[test]
    fn giant_single_list_table_and_heading_keep_only_viewport_widget_trees() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation},
        };
        fn residents(tree: &Tree) -> (usize, usize) {
            let prose = usize::from(
                tree.tag == iced::advanced::widget::tree::Tag::of::<selectable_prose::State>(),
            );
            tree.children
                .iter()
                .fold((1, prose), |(widgets, prose), child| {
                    let (children, leaves) = residents(child);
                    (widgets + children, prose + leaves)
                })
        }
        // Observe mounted State geometry through the same native clipping and
        // scroll translations as UpdateViewport. This does not assert that a
        // giant Flow source has already been shaped by its background worker.
        #[derive(Default)]
        struct Visible {
            translation: iced::Vector,
            pending: Option<(iced::Rectangle, iced::Vector)>,
            clip: Option<iced::Rectangle>,
            states: usize,
        }
        impl Operation for Visible {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let previous = self.translation;
                let clip = self.clip;
                if let Some((bounds, translation)) = self.pending.take() {
                    let bounds = iced::Rectangle {
                        x: bounds.x - self.translation.x,
                        y: bounds.y - self.translation.y,
                        ..bounds
                    };
                    self.clip = Some(self.clip.map_or(bounds, |clip| {
                        clip.intersection(&bounds).unwrap_or_default()
                    }));
                    self.translation += translation;
                }
                visit(self);
                self.translation = previous;
                self.clip = clip;
            }
            fn scrollable(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                bounds: iced::Rectangle,
                _: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.pending = Some((bounds, translation));
            }
            fn custom(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if state.is::<selectable_prose::State>() {
                    let bounds = iced::Rectangle {
                        x: bounds.x - self.translation.x,
                        y: bounds.y - self.translation.y,
                        ..bounds
                    };
                    if self
                        .clip
                        .and_then(|clip| clip.intersection(&bounds))
                        .is_some_and(|visible| visible.width > 0.0 && visible.height > 0.0)
                    {
                        self.states += 1;
                    }
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(720.0, 400.0));
        let limits = layout::Limits::new(iced::Size::ZERO, viewport.size());
        let sources = [
            "- list row with meaningful text\n".repeat(20_000),
            format!(
                "| First | Second |\n| --- | --- |\n{}",
                "| table cell | other cell |\n".repeat(20_000)
            ),
            format!("# {}", "heading-word ".repeat(40_000)),
        ];
        for source in sources {
            let cached = CachedItem::new(
                &ItemContent::Text {
                    text: source,
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                crate::settings::SyntaxTheme::Auto,
            );
            assert_eq!(
                cached.markdown.items().len(),
                1,
                "adversarial single top-level item"
            );
            let target = Target {
                card: CardId::new(),
                generation: 0,
            };
            let mut element = scroll::transcript(
                view(
                    &cached,
                    design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
                    target,
                    None,
                ),
                target,
                None,
                vec![],
                true,
                vec![],
            );
            let mut tree = Tree::new(&element);
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut converged = false;
            for _ in 0..8 {
                let mut observed = virtualized::UpdateViewport::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut observed,
                );
                if !observed.changed {
                    converged = true;
                    break;
                }
                node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
            }
            assert!(converged, "real finite native viewport windows converge");
            let mut visible = Visible {
                clip: Some(viewport),
                ..Visible::default()
            };
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut visible);
            assert!(
                visible.states > 0,
                "finite viewport intersects mounted selectable States"
            );
            let (widgets, prose) = residents(&tree);
            assert!(
                prose > 0,
                "resident bound cannot pass by evicting every State"
            );
            assert!(
                prose < 100,
                "hidden leaf shaping escaped viewport bound: {prose}"
            );
            assert!(
                widgets < 2000,
                "hidden widget construction escaped viewport bound: {widgets}"
            );
        }
    }

    #[test]
    fn physical_code_lines_keep_height_and_horizontal_extent() {
        use iced::advanced::{layout, widget::Tree};
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let size: iced::Pixels = 14.0.into();
        let limits = layout::Limits::new(
            iced::Size::ZERO,
            iced::Size::new(f32::INFINITY, f32::INFINITY),
        );
        for source in [
            "a".repeat(6000),
            format!("{}e\u{301}{}", "a".repeat(2047), "z".repeat(4000)),
            format!("{}👩‍💻{}", "a".repeat(2047), "z".repeat(4000)),
            format!("{}\t{}", "a".repeat(2047), "z".repeat(4000)),
            format!("{}العربية עברית{}", "a".repeat(2047), "z".repeat(4000)),
            "line\n".repeat(1000),
            "first\n\nthird\n".repeat(400),
            "first\r\nsecond\r\n".repeat(400),
        ] {
            let mut reference = leaf_text(
                vec![Span::new(source.clone())].into(),
                size,
                CodeBlock::FONT,
                target,
                None,
                None,
            );
            let mut reference_tree = Tree::new(&reference);
            let reference_node =
                reference
                    .as_widget_mut()
                    .layout(&mut reference_tree, &renderer, &limits);
            for logical in [None, Some(selectable_prose::Logical::new(0xabba, 0))] {
                let mut actual = code_text(
                    Arc::from(source.as_str()),
                    None,
                    size,
                    CodeBlock::FONT,
                    target,
                    None,
                    logical,
                    None,
                    None,
                );
                let mut tree = Tree::new(&actual);
                let node = actual.as_widget_mut().layout(&mut tree, &renderer, &limits);
                assert!(
                    (node.size().height - reference_node.size().height).abs() < 1.0,
                    "physical line count changed: {:?} vs {:?}",
                    node.size(),
                    reference_node.size()
                );
                if !source.contains('\n') {
                    assert!(
                        node.size().width > 3000.0 * size.0,
                        "one physical line must extend horizontally: {:?}",
                        node.size()
                    );
                    assert!(
                        (node.size().width / reference_node.size().width - 1.0).abs() < 0.03,
                        "horizontal estimates must preserve physical extent"
                    );
                }
            }
        }
    }

    #[test]
    fn physical_terminal_newline_keeps_exact_native_extent_endpoint_copy_and_accessibility() {
        use iced::advanced::{
            layout,
            widget::{Operation, Tree},
        };
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let identity = selection::logical_identity("code", &[0, 0]);
        for (ending, blank_rows, with_flow) in ["\n", "\r\n"].into_iter().flat_map(|ending| {
            [0, 2]
                .into_iter()
                .flat_map(move |blanks| [false, true].map(move |flow| (ending, blanks, flow)))
        }) {
            let source: Arc<str> =
                format!("{}{}", "x".repeat(4096), ending.repeat(1 + blank_rows)).into();
            let logical = selectable_prose::Logical::new(identity, 0);
            let mut catalog = selection::Catalog::builder();
            catalog.plain("code", &[0, 0], source.clone());
            let catalog = catalog.finish();
            let (first, last) = catalog.endpoints().unwrap();
            assert_eq!(
                catalog.copy(first, last).as_deref(),
                Some(source.as_ref()),
                "physical readers copy every original LF/CRLF source byte"
            );
            let limits = layout::Limits::new(
                iced::Size::ZERO,
                iced::Size::new(f32::INFINITY, f32::INFINITY),
            );
            let mut reference = leaf_text(
                vec![Span::new(source.to_string())].into(),
                14.0.into(),
                CodeBlock::FONT,
                target,
                None,
                Some(logical.clone()),
            );
            let mut reference_tree = Tree::new(&reference);
            let reference_node =
                reference
                    .as_widget_mut()
                    .layout(&mut reference_tree, &renderer, &limits);
            let flow_cache = flow_layout::Cache::default();
            let mut element = code_text(
                source.clone(),
                None,
                14.0.into(),
                CodeBlock::FONT,
                target,
                None,
                Some(logical),
                with_flow.then(|| flow_cache.clone()),
                with_flow.then(|| reader_source::Source::new(&source)),
            );
            let mut tree = Tree::new(&element);
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            if with_flow {
                assert!(
                    flow_cache.complete_fixture(),
                    "the actual code Flow source must shape"
                );
                node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
            }
            assert!(
                (node.size().height - reference_node.size().height).abs() < 1.0,
                "terminal source ending adds no invented visual row"
            );
            struct Caret {
                identity: u64,
                end: usize,
                found: bool,
                last_plain: String,
                ready_flow: bool,
            }
            impl Operation for Caret {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn custom(
                    &mut self,
                    _: Option<&iced::advanced::widget::Id>,
                    bounds: iced::Rectangle,
                    state: &mut dyn std::any::Any,
                ) {
                    if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
                        self.ready_flow |= prose.flow_readiness() == Some(true);
                        if let Some(caret) = prose.logical_byte_bounds(self.identity, self.end) {
                            assert!(bounds.height > 0.0 && caret.height > 0.0);
                            assert!(
                                caret.y + caret.height <= bounds.height + 0.5,
                                "terminal caret remains inside the last real native row"
                            );
                            self.found = true;
                            self.last_plain = prose.plain.to_string();
                        }
                    }
                }
            }
            let mut caret = Caret {
                identity,
                end: source.len(),
                found: false,
                last_plain: String::new(),
                ready_flow: false,
            };
            element.as_widget_mut().operate(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &mut caret,
            );
            assert!(
                caret.found,
                "source-end caret resolves on a real mounted physical row"
            );
            assert_eq!(
                caret.last_plain,
                if blank_rows == 0 {
                    source.as_ref()
                } else {
                    ending
                },
                "terminal physical row retains its original newline bytes"
            );
            assert_eq!(
                caret.ready_flow, with_flow,
                "the Flow variant uses actual current geometry"
            );
            let accessible = element.as_widget().a11y_nodes(
                iced::advanced::Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            assert!(
                accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .any(|node| node.node().value() == Some(caret.last_plain.as_str())),
                "the actual terminal physical row exposes its exact source to accessibility"
            );
        }
    }

    #[test]
    fn long_carriage_return_sources_keep_actual_flow_admission_without_inline_body_copy() {
        use iced::advanced::{
            layout,
            widget::{Operation, Tree},
        };
        let renderer = crate::app::tests::headless_renderer();
        for prefix in ["", "x"] {
            let source: Arc<str> = format!("{prefix}{}\n", "\r".repeat(65_536)).into();
            let cache = flow_layout::Cache::default();
            let mut element = code_text(
                source.clone(),
                None,
                14.0.into(),
                CodeBlock::FONT,
                Target {
                    card: CardId::new(),
                    generation: 0,
                },
                None,
                Some(selectable_prose::Logical::new(0xabba, 0)),
                Some(cache),
                Some(reader_source::Source::new(&source)),
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    iced::Size::ZERO,
                    iced::Size::new(f32::INFINITY, f32::INFINITY),
                ),
            );
            #[derive(Default)]
            struct Probe {
                pending: usize,
                plain_bytes: usize,
            }
            impl Operation for Probe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn custom(
                    &mut self,
                    _: Option<&iced::advanced::widget::Id>,
                    _: iced::Rectangle,
                    state: &mut dyn std::any::Any,
                ) {
                    if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
                        self.pending += usize::from(prose.flow_readiness() == Some(false));
                        self.plain_bytes += prose.plain.len();
                    }
                }
            }
            let mut probe = Probe::default();
            element.as_widget_mut().operate(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &mut probe,
            );
            assert_eq!(
                probe.pending, 1,
                "long carriage-return source retains actual Flow admission"
            );
            assert_eq!(
                probe.plain_bytes, 0,
                "an unprepared CR source is never materialized into inline UI spans"
            );
        }
    }

    #[test]
    fn chunk_boundaries_preserve_complete_graphemes() {
        use unicode_segmentation::UnicodeSegmentation;
        for seam in ["e\u{301}", "👩‍💻", "🇨🇦", "\r\n", " \u{301}"] {
            let source = format!(
                "{}{seam}{}",
                "a".repeat(if seam.starts_with(' ') { 1500 } else { 2047 }),
                "z".repeat(4096)
            );
            let boundaries: HashSet<_> = source
                .grapheme_indices(true)
                .map(|(at, _)| at)
                .chain(std::iter::once(source.len()))
                .collect();
            let ranges = chunk_ranges(&source);
            assert_eq!(
                ranges
                    .iter()
                    .map(|range| &source[range.clone()])
                    .collect::<String>(),
                source
            );
            for range in ranges {
                assert!(boundaries.contains(&range.start) && boundaries.contains(&range.end));
            }
        }
    }

    #[test]
    fn wide_table_only_shapes_cells_near_horizontal_viewport() {
        use iced::advanced::{layout, widget::Tree};
        let source = format!(
            "|{}|\n|{}|\n|{}|",
            "cell|".repeat(10000),
            "---|".repeat(10000),
            "value|".repeat(10000)
        );
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: source,
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let mut element = view(
            &cached,
            design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
        );
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(&element);
        let before = virtualized::constructed_rows();
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, f32::INFINITY)),
        );
        assert!(
            virtualized::constructed_rows() - before < 100,
            "wide rows must not instantiate all cells"
        );
    }

    #[test]
    fn long_inline_uri_shares_worker_source_through_native_hit_and_scoped_action() {
        use iced::advanced::{layout, widget::Tree};
        let uri = format!("https://example.test/{}#L22", "destination".repeat(100_000));
        let expected = uri.clone();
        let (content, data) = std::thread::spawn(move || {
            let content = markdown::Content::parse(&format!("[x]({uri})"));
            let data = prose_document::Data::snapshot(&content);
            (content, data)
        })
        .join()
        .unwrap();
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("short linked paragraph")
        };
        assert_eq!(
            text.len(),
            1,
            "a large destination must preserve the native short reader"
        );
        let canonical = text.spans(settings.style)[0].link.as_ref().unwrap().clone();
        assert_eq!(canonical.as_ref(), expected);
        let document = prose_document::Document::new(data, preparation::retire_document);
        let markdown::Item::Paragraph(snapshot) = &document.items()[0] else {
            panic!("worker snapshot")
        };
        assert!(Arc::ptr_eq(
            snapshot.spans(settings.style)[0].link.as_ref().unwrap(),
            &canonical
        ));
        let target = Target {
            card: CardId::new(),
            generation: 17,
        };
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::empty();
        for _ in 0..3 {
            let mut element = paragraph(settings, text, target, None, None, None);
            tree.diff(&mut element);
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(720.0, 100.0)),
            );
            let state = tree.state.downcast_ref::<selectable_prose::State>();
            assert!(
                Arc::ptr_eq(
                    state.spans.as_ref().unwrap()[0].link.as_ref().unwrap(),
                    &canonical
                ),
                "native styled spans share the canonical URI rather than cloning its bytes"
            );
            let hit = (0..30)
                .find_map(|x| state.link(iced::Point::new(x as f32, 10.0)))
                .expect("actual native glyph link hit");
            assert!(Arc::ptr_eq(&hit, &canonical));
            let Message::ChatUi(Action::OpenSharedDocument(found, source)) = link(target, hit)
            else {
                panic!("shared reader action")
            };
            assert_eq!(found, target);
            assert!(
                Arc::ptr_eq(&source, &canonical),
                "action retains the same complete destination through explicit activation"
            );
            assert_eq!(source.as_ref(), expected);
        }
    }

    #[test]
    fn markdown_images_without_a_preview_link_their_scoped_source() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};
        use iced_accessibility::accesskit::Role;

        let long_uri = format!(
            "https://example.test/{}#L22",
            "image-destination".repeat(70_000)
        );
        let long_source = format!("![shared image]({long_uri})");
        // A local image not loaded yet, a web image without alternative text,
        // which is named by its address, and a very long web address.
        for (source, uri, name) in [
            (
                "![diagram](docs/diagram.png \"Architecture\")",
                "docs/diagram.png",
                "diagram",
            ),
            (
                "![](https://example.com/image.png)",
                "https://example.com/image.png",
                "https://example.com/image.png",
            ),
            (long_source.as_str(), long_uri.as_str(), "shared image"),
        ] {
            let target = Target {
                card: CardId::new(),
                generation: 17,
            };
            let cached = CachedItem::new(
                &ItemContent::Text {
                    text: source.to_owned(),
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                crate::settings::SyntaxTheme::Auto,
            );
            assert!(matches!(
                cached.markdown.items(),
                [markdown::Item::Image { .. }]
            ));
            let settings =
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
            let mut element = view(&cached, settings, target, None);
            let renderer = crate::app::tests::headless_renderer();
            let mut tree = Tree::new(element.as_widget());
            let viewport = Rectangle::with_size(Size::new(520.0, 1000.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let nodes: Vec<_> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .collect();
            let button = nodes
                .iter()
                .find(|node| {
                    node.node().role() == Role::Button && node.node().label() == Some(name)
                })
                .expect("the image's source link is named for the image");
            let bounds = button.node().bounds().unwrap();
            let cursor = mouse::Cursor::Available(Point::new(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            ));
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            assert!(
                matches!(messages.as_slice(), [Message::ChatUi(Action::OpenSharedDocument(found, path))]
                if *found == target && path.as_ref() == uri),
                "source action must retain its card/generation and exact URI"
            );
            let markdown::Item::Image { url, .. } = &cached.markdown.items()[0] else {
                unreachable!()
            };
            let Message::ChatUi(Action::OpenSharedDocument(_, shared)) = &messages[0] else {
                unreachable!()
            };
            assert!(
                Arc::ptr_eq(url, shared),
                "the actual image button action shares its full prepared destination"
            );
            let origin = Some(PathBuf::from("/producing/worktree/.chat"));
            let captured =
                super::super::view::capture_document_link(messages.remove(0), target, &origin);
            assert!(
                matches!(captured, Message::ChatUi(Action::OpenDocumentFrom(found, Some(path), raw))
                if found == target && path == Path::new("/producing/worktree/.chat") && raw == uri),
                "the native source action must retain its rendered origin across later selection changes"
            );
        }
    }

    #[test]
    fn pictures_with_a_formula_above_them_keep_the_measured_columns() {
        for (label, grid) in [("Before", true), ("$x^2 + y^2$", false)] {
            let source =
                format!("| {label} | After |\n| --- | --- |\n| ![Old](/b.png) | ![New](/a.png) |");
            let content = markdown::Content::parse(&source);
            let document = prose_document::Document::snapshot(&content, drop);
            let markdown::Item::Table { columns, rows } = &document.items()[0] else {
                panic!("picture table")
            };
            assert_eq!(
                holds_pictures(columns, rows, document.columns(&[0])),
                grid,
                "{label}"
            );
        }
    }

    #[test]
    fn pictures_that_follow_each_other_go_beside_each_other_where_there_is_room() {
        use cosmic::iced::advanced::{Layout, layout, widget::Tree};
        use cosmic::iced::{Size, mouse};
        let pair = "![Before](/b.png)\n\n![After](/a.png)";
        let table = "| Before | After |\n| --- | --- |\n| ![Old](/b.png) | ![New](/a.png) |";
        let web = table.replace("(/", "(https://example.test/");
        let long = "A paragraph before the pictures.\n\n".repeat(6);
        let phone = Some((390, 844));
        for (source, size, width, beside) in [
            (
                format!("Done.\n\n{pair}\n\nNot checked."),
                None,
                900.0,
                true,
            ),
            (format!("{long}{pair}\n\nNot checked."), None, 900.0, true),
            (
                "![Before](/b.png) ![After](/a.png)".to_owned(),
                None,
                900.0,
                true,
            ),
            (
                "![Before](/b.png \"Before\")\n\n![After](/a.png \"After\")".to_owned(),
                None,
                900.0,
                true,
            ),
            // A phone's screenshots are legible narrower than a desktop's.
            (format!("Done.\n\n{pair}"), phone, 720.0, true),
            (
                "[Before](/b.png) | [After](/a.png)".to_owned(),
                phone,
                720.0,
                true,
            ),
            (format!("Done.\n\n{pair}"), Some((1440, 900)), 720.0, true),
            (format!("Done.\n\n{pair}"), Some((1440, 900)), 700.0, false),
            (format!("{long}{pair}"), None, 700.0, false),
            // A table of pictures is there to put them beside each other.
            (format!("Done.\n\n{table}"), Some((1440, 900)), 900.0, true),
            (format!("Done.\n\n{table}"), Some((1440, 900)), 700.0, false),
            (format!("{long}{table}"), None, 700.0, false),
            (format!("Done.\n\n{table}"), phone, 700.0, true),
            // Nothing is downloaded, so these are links in a table.
            (format!("Done.\n\n{web}"), None, 400.0, true),
            (
                "![Before](/b.png)\n\nThen:\n\n![After](/a.png)".to_owned(),
                None,
                900.0,
                false,
            ),
        ] {
            let cached = CachedItem::new(
                &ItemContent::Text {
                    text: source.clone(),
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                crate::settings::SyntaxTheme::Auto,
            );
            if let Some(size) = size {
                cached.figures.show_for_test("/b.png", size);
                cached.figures.show_for_test("/a.png", size);
            }
            let settings =
                design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
            let target = Target {
                card: CardId::new(),
                generation: 5,
            };
            let mut element = view(&cached, settings, target, None);
            let renderer = crate::app::tests::headless_renderer();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 2000.0)),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let place = |name: &str| {
                accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .find(|node| {
                        node.node().label() == Some(name) || node.node().value() == Some(name)
                    })
                    .and_then(|node| node.node().bounds())
                    .unwrap_or_else(|| panic!("{name} in {source:?}"))
            };
            let (before, after) = (place("Before"), place("After"));
            let apart = if source.contains(&web) { 50.0 } else { 300.0 };
            assert_eq!(
                (before.y0 - after.y0).abs() < 1.0 && after.x0 > before.x0 + apart,
                beside,
                "{source:?} at {width}: {before:?}, {after:?}"
            );
            assert!(beside || after.y0 > before.y0 + 1.0);
        }
    }

    #[test]
    fn fenced_copy_button_retains_the_original_raw_arc_instead_of_its_display_projection() {
        use cosmic::iced::advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation},
        };
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};
        let raw: Arc<str> = "  original λ é *literal*\r\ntrailing\n".repeat(3000).into();
        let display: Arc<str> = "DISPLAY PROJECTION".into();
        let target = Target {
            card: CardId::new(),
            generation: 71,
        };
        let cached = CachedItem::new(
            &ItemContent::Text {
                text: String::new(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let item = markdown::Item::CodeBlock {
            language: None,
            code: raw.clone(),
            source: display.clone(),
            reader_source: Box::new(reader_source::Source::new(&display)),
        };
        let mut element = items_for_test(&cached, &[item], target);
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(640.0, 600.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        // iced::widget::hover forwards native operations to its two real
        // children, but currently does not forward their accessibility nodes.
        // This isolated fence has exactly one focusable native control: Copy.
        // Obtain its actual layout bounds, then click that button through the
        // production event path rather than constructing its Action in a test.
        #[derive(Default)]
        struct Controls(Vec<Rectangle>);
        impl Operation for Controls {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                bounds: Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                self.0.push(bounds);
            }
        }
        let mut controls = Controls::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut controls);
        assert_eq!(
            controls.0.len(),
            1,
            "actual fenced source Copy button is the sole focusable control"
        );
        let bounds = controls.0[0];
        let cursor = mouse::Cursor::Available(Point::new(bounds.center_x(), bounds.center_y()));
        let mut messages = Vec::new();
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        let (actual_target, actual) = messages
            .iter()
            .find_map(|message| match message {
                Message::ChatUi(Action::CopySharedCode(target, text)) => Some((*target, text)),
                _ => None,
            })
            .expect("button emits the shared raw source action");
        assert_eq!(actual_target, target);
        assert!(
            Arc::ptr_eq(actual, &raw),
            "view and button retain the exact immutable source allocation"
        );
        assert_ne!(actual.as_ref(), display.as_ref());
        assert!(actual.ends_with("trailing\n"));
    }

    /// Every heading level is told from body text by its size or its weight.
    #[test]
    fn every_heading_level_differs_from_a_paragraph() {
        use markdown::HeadingLevel;
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        for (level, size) in [
            (HeadingLevel::H1, settings.h1_size),
            (HeadingLevel::H2, settings.h2_size),
            (HeadingLevel::H3, settings.h3_size),
            (HeadingLevel::H4, settings.h4_size),
            (HeadingLevel::H5, settings.h5_size),
            (HeadingLevel::H6, settings.h6_size),
        ] {
            let style = heading_style(settings, level);
            assert!(
                size.0 > settings.text_size.0 || style.font.weight != settings.style.font.weight,
                "{level:?}"
            );
            // A heading keeps the family and the colours of the text around it.
            assert_eq!(style.font.family, settings.style.font.family);
            assert_eq!(style.link_color, settings.style.link_color);
        }
    }

    /// Display math fits centered when narrow enough, shrinks gently down to
    /// `math::DISPLAY_MIN_SCALE`, and scrolls horizontally with a bottom
    /// scrollbar rail when wider than that floor — while keeping whole-box
    /// selection and Find logical byte bounds on the formula box.
    #[test]
    fn over_wide_display_math_scrolls_horizontally_and_keeps_whole_box_find_bounds() {
        use iced::advanced::{layout, widget::Tree};

        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let wide_tex = r"\sum_{i=1}^{n} a_i x^i + \sum_{j=1}^{m} b_j y^j + \sum_{k=1}^{p} c_k z^k = \int_0^\infty f(t)\,dt";
        let md = format!("$$\n{wide_tex}\n$$");
        let content = markdown::Content::parse(&md);
        let markdown::Item::Paragraph(text) = &content.items()[0] else {
            panic!("expected display math paragraph");
        };
        let formula = text.display_formula().expect("display formula").clone();
        let natural = formula.advance() * settings.text_size.0;
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let logical = selectable_prose::Logical::new(42, 0);
        let renderer = crate::app::tests::headless_renderer();

        // Helper laying out `paragraph(...)` at `column_width` and returning
        // (outer_size, inner_content_size, formula_child_position_x, selectable_size, logical_bounds_mid_byte).
        let probe = |column_width: f32| {
            let mut element = paragraph(
                settings,
                text,
                target,
                Some("int_0"),
                Some(logical.clone()),
                None,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(column_width, 400.0)),
            );
            // DisplayMathBox(outer) -> Scrollable -> DisplayMathBox(inner) -> Selectable
            let scroller_node = &node.children()[0];
            let inner_node = &scroller_node.children()[0];
            let selectable_node = &inner_node.children()[0];
            let selectable_tree = &tree.children[0].children[0].children[0];
            let state = selectable_tree
                .state
                .downcast_ref::<selectable_prose::State>();
            let mid_byte = (wide_tex.len() / 2).max(1);
            let mid_bounds = state
                .logical_byte_bounds(42, mid_byte)
                .expect("logical byte bounds inside formula");
            (
                node.size(),
                inner_node.size(),
                selectable_node.bounds().x,
                selectable_node.size(),
                mid_bounds,
            )
        };

        // Regime 1: wider than natural -> centered, zero scroll travel, no bottom gutter.
        let wide_col = natural + 120.0;
        let (outer_w, inner_w, x_w, sel_w, bounds_w) = probe(wide_col);
        assert!((inner_w.width - wide_col).abs() <= 0.5);
        assert!(x_w > 40.0, "expected centered formula, got x={x_w}");
        assert!((outer_w.height - sel_w.height).abs() <= 0.5);
        assert!(
            bounds_w.width > 10.0 && bounds_w.x < 1.0,
            "mid-byte Find bounds should cover the whole formula box: {bounds_w:?}"
        );

        // Regime 2: mild overflow (85% of natural) -> scaled to fit with zero scroll travel.
        let mild_col = natural * 0.85;
        let (outer_m, inner_m, _x_m, sel_m, _) = probe(mild_col);
        assert!(inner_m.width <= mild_col + 0.5);
        assert!(sel_m.width <= mild_col + 0.5);
        assert!((outer_m.height - sel_m.height).abs() <= 0.5);

        // Regime 3: severe overflow (40% of natural) -> clamped at DISPLAY_MIN_SCALE,
        // inner content wider than column so Scrollable scrolls horizontally, and
        // height reserves SCROLLBAR_GUTTER below the formula.
        let narrow_col = natural * 0.4;
        let (outer_n, inner_n, x_n, sel_n, bounds_n) = probe(narrow_col);
        let expected_clamped = formula.fitted_width(narrow_col, settings.text_size.0);
        assert!(
            inner_n.width > narrow_col + 10.0,
            "inner={inner_n:?}, col={narrow_col}"
        );
        assert!(
            (sel_n.width - expected_clamped).abs() <= 2.0,
            "sel_n={} vs expected_clamped={expected_clamped}",
            sel_n.width
        );
        assert_eq!(x_n, 0.0);
        assert!(
            (outer_n.height - (sel_n.height + design::SCROLLBAR_GUTTER)).abs() <= 1.0,
            "expected SCROLLBAR_GUTTER reserved: outer={} vs sel={}",
            outer_n.height,
            sel_n.height
        );
        assert!(
            bounds_n.x < 1.0 && (bounds_n.width - expected_clamped).abs() <= 2.0,
            "Find bounds on over-wide formula should span whole box from x=0: {bounds_n:?}"
        );
    }
}
