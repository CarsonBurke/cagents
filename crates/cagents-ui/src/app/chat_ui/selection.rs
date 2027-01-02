//! One selection across the transcript's independently shaped prose widgets.
//! Operations discover the current widget tree, including retained exchanges;
//! endpoints use widget identities so reflow never changes what was selected.
use super::selectable_prose::State as Prose;
use super::*;
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use iced::{Event, Point, Rectangle, Size, Vector};
use std::any::Any;
use std::ops::Range;
use std::{cell::RefCell, rc::Rc};
use unicode_segmentation::UnicodeSegmentation;

mod boundary;
mod document;
pub(super) use boundary::{Kind, wrap};
pub(super) use cagents_ui_transcript::chat_ui::virtualized::logical_identity;
pub(super) use document::CatalogData;
pub(super) use document::{Bookmark, Catalog, Source};

// Ctrl+A and Ctrl+C go to whichever selection, this or a rendered Markdown
// scope's, a press or focus last landed in.
use crate::input_trace::Press;
use crate::text_selection::{document::edge_delta, keyboard_owner};

#[cfg(test)]
pub(super) fn transcript<'a>(
    content: impl Into<Element<'a, Message>>,
    target: Target,
    subagent: Option<&'a str>,
) -> Element<'a, Message> {
    Element::new(Selection {
        catalog: None,
        request: None,
        requested: std::cell::Cell::new(false),
        bookmark: None,
        menu_link: None,
        content: content.into(),
        context: Some((target, subagent.map(Cow::Borrowed))),
        click_clock: iced::time::Instant::now,
    })
}

/// The current document and whether a catalog worker is already running.
#[derive(Clone, Copy)]
pub(super) struct RequestContext {
    pub document: find_navigation::DocumentEpoch,
    pub building: bool,
}

#[derive(Clone)]
pub struct Prepared {
    pub(super) job: u64,
    pub(super) catalog: Option<Arc<Catalog>>,
}

#[derive(Clone)]
pub struct CopyRequest {
    /// The transcript it was made in: a subagent's, or else the chat's own.
    scope: Option<String>,
    document: find_navigation::DocumentEpoch,
    pub(super) intent: text_copy::Intent,
    range: CopyRange,
    highlighted: Vec<Highlighted>,
    pub(super) purpose: Purpose,
}

/// Mounted text a copy was asked for, as it read then. A selection's saved
/// prefixes say nothing of the text between its first and last blocks.
#[derive(Clone)]
struct Highlighted {
    identity: u64,
    /// Where in its block `plain` starts.
    start: usize,
    plain: Arc<str>,
    /// What of the block is selected.
    range: Range<usize>,
}

impl Highlighted {
    /// What of `range` is in the mounted part of its block, which may be a
    /// window onto a long one. Text no catalog lists is never copied, so
    /// there is nothing of it to remember.
    fn of(block: &Block, range: &Range<usize>) -> Option<Self> {
        let range = range.start.max(block.start)..range.end.min(block.start + block.plain.len());
        (block.logical && !range.is_empty()).then(|| Self {
            identity: block.identity,
            start: block.start,
            plain: block.plain.clone(),
            range,
        })
    }

    /// Whether it reads otherwise in `catalog`, or is gone from it, as when
    /// its row was folded away.
    fn changed(&self, catalog: &Catalog) -> bool {
        catalog.text(self.identity).is_none_or(|text| {
            let then = self
                .plain
                .get(self.range.start - self.start..self.range.end - self.start);
            text.get(self.range.clone()) != then
        })
    }
}

/// What selected text is wanted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Copy,
    /// To offer to a middle click, as text selected elsewhere is on Linux.
    Primary,
    /// To write about, in the chat's own message.
    Quote,
}

#[derive(Clone)]
enum CopyRange {
    All,
    Between(Bookmark),
    FromStart(Bookmark),
}

impl CopyRequest {
    /// The text `bookmark` has selected in the `document` of `scope`, for
    /// `purpose`.
    pub(super) fn of(
        bookmark: Bookmark,
        scope: Option<String>,
        document: find_navigation::DocumentEpoch,
        purpose: Purpose,
    ) -> Option<Self> {
        let range = bookmark.range()?;
        Some(Self {
            scope,
            document,
            intent: match purpose {
                Purpose::Copy | Purpose::Quote => text_copy::Intent::begin(),
                Purpose::Primary => text_copy::Intent::begin_primary(),
            },
            range,
            highlighted: Vec::new(),
            purpose,
        })
    }

    /// This request as it stands in the `document` now shown of `scope`,
    /// which may have changed since. None where the text it is for can't be
    /// told there, or another transcript is shown.
    pub(super) fn still_for(
        mut self,
        scope: Option<&str>,
        document: find_navigation::DocumentEpoch,
    ) -> Option<Self> {
        if self.scope.as_deref() != scope {
            return None;
        }
        if let CopyRange::Between(bookmark) | CopyRange::FromStart(bookmark) = &self.range
            && bookmark.unverified_in(document)
        {
            return None;
        }
        if self.document == document {
            self.highlighted.clear();
        }
        Some(self)
    }

    pub(super) fn copy(
        self,
        target: Target,
        catalog: impl FnOnce() -> Arc<Catalog> + Send + 'static,
    ) -> Task<Message> {
        let purpose = self.purpose;
        iced::Task::future(async move {
            let intent = self.intent;
            if !intent.is_current() {
                return None;
            }
            let current = intent.clone();
            let text = tokio::task::spawn_blocking(move || {
                if !current.is_current() {
                    return None;
                }
                let catalog = catalog();
                if self.highlighted.iter().any(|text| text.changed(&catalog)) {
                    return None;
                }
                let (anchor, end) = match self.range {
                    CopyRange::All => catalog.endpoints()?,
                    CopyRange::Between(bookmark) if !bookmark.changed(&catalog) => {
                        bookmark.anchor.zip(bookmark.end)?
                    }
                    CopyRange::FromStart(bookmark) if !bookmark.changed(&catalog) => {
                        (catalog.endpoints()?.0, bookmark.end?)
                    }
                    CopyRange::Between(_) | CopyRange::FromStart(_) => return None,
                };
                catalog.copy(anchor, end).filter(|text| !text.is_empty())
            })
            .await
            .ok()
            .flatten()?;
            Some((intent, text))
        })
        .then(move |ready| match (ready, purpose) {
            (Some((intent, text)), Purpose::Copy) => intent.write_literal(text),
            (Some((intent, text)), Purpose::Primary) => intent.write_primary(text),
            (Some((_, text)), Purpose::Quote) => {
                cosmic::task::message(action(Action::QuoteWords(target, text)))
            }
            (None, _) => Task::none(),
        })
    }
}

/// The link the menu over a conversation's text was opened on, if any.
pub(super) type MenuLink = Rc<RefCell<Option<OfferedLink>>>;

/// A link that a menu is for.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct OfferedLink {
    target: Target,
    address: markdown::Uri,
    /// Whether the menu is for what is selected too.
    with_selection: bool,
}

/// An entry of the menu over a conversation's text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuEntry<'a> {
    Open(&'a OfferedLink),
    CopyLink(&'a OfferedLink),
    Take(Target, Purpose),
}

impl widget::menu::Action for MenuEntry<'_> {
    type Message = Message;

    fn message(&self) -> Message {
        action(match *self {
            // What a click on the link sends, so it is checked and opened alike.
            Self::Open(link) => Action::OpenSharedDocument(link.target, link.address.clone()),
            Self::CopyLink(link) => Action::CopyLink(link.target, link.address.clone()),
            Self::Take(target, purpose) => Action::TakeSelection(target, purpose),
        })
    }
}

/// `transcript`, with a menu for the link it is opened on, for what is selected
/// in it, or else for the paragraph it is opened on.
pub(super) fn with_menu<'a>(
    transcript: Element<'a, Message>,
    target: Target,
    bookmark: Rc<RefCell<Bookmark>>,
    link: MenuLink,
) -> Element<'a, Message> {
    crate::interaction::context_menu_beneath(transcript, move || {
        use widget::menu::Item;
        let link = link.borrow();
        let mut entries = Vec::new();
        if let Some(link) = link.as_ref() {
            let (open, copy) = if crate::app::file_ui::names_file(&link.address) {
                ("Open file", "Copy path")
            } else {
                ("Open link", "Copy link")
            };
            entries.push(Item::Button(open, None, MenuEntry::Open(link)));
            entries.push(Item::Button(copy, None, MenuEntry::CopyLink(link)));
        }
        let of_text = link.as_ref().is_none_or(|link| link.with_selection);
        if of_text && bookmark.borrow().range().is_some() {
            if !entries.is_empty() {
                entries.push(Item::Divider);
            }
            let take = |purpose| MenuEntry::Take(target, purpose);
            entries.push(Item::Button("Copy", None, take(Purpose::Copy)));
            entries.push(Item::Button(
                "Quote in your message",
                None,
                take(Purpose::Quote),
            ));
        }
        widget::menu::items(&HashMap::new(), entries)
    })
}

/// Use the current logical catalog when available. A cold widget reads
/// mounted prose and asks the app to index the rest on a worker.
pub(super) fn transcript_virtualized<'a>(
    content: impl Into<Element<'a, Message>>,
    target: Target,
    subagent: Option<Cow<'a, str>>,
    catalog: Option<Arc<Catalog>>,
    request: Option<RequestContext>,
    bookmark: Rc<RefCell<Bookmark>>,
    menu_link: MenuLink,
) -> Element<'a, Message> {
    Element::new(Selection {
        content: content.into(),
        context: Some((target, subagent)),
        catalog,
        request,
        requested: std::cell::Cell::new(false),
        bookmark: Some(bookmark),
        menu_link: Some(menu_link),
        click_clock: iced::time::Instant::now,
    })
}

/// A widget test can supply a complete catalog without running an app task.
#[cfg(test)]
pub(super) fn transcript_catalogued<'a>(
    content: impl Into<Element<'a, Message>>,
    target: Target,
    subagent: Option<&'a str>,
    catalog: Arc<Catalog>,
    bookmark: Rc<RefCell<Bookmark>>,
) -> Element<'a, Message> {
    transcript_virtualized(
        content,
        target,
        subagent.map(Cow::Borrowed),
        Some(catalog),
        None,
        bookmark,
        MenuLink::default(),
    )
}

struct Selection<'a> {
    catalog: Option<Arc<Catalog>>,
    request: Option<RequestContext>,
    requested: std::cell::Cell<bool>,
    bookmark: Option<Rc<RefCell<Bookmark>>>,
    /// Where the menu over this finds the link it is opened on.
    menu_link: Option<MenuLink>,
    content: Element<'a, Message>,
    context: Option<(Target, Option<Cow<'a, str>>)>,
    click_clock: fn() -> iced::time::Instant,
}

impl Selection<'_> {
    /// Whether what is selected is still the text it was selected in, as far
    /// as the mounted text tells. `within` bounds how much of a block is read.
    fn standing(&self, state: &State, read: &Read, within: usize) -> Standing {
        // A catalog has settled it before this, at layout.
        let (Some(bookmark), Some(request), None) = (&self.bookmark, self.request, &self.catalog)
        else {
            return Standing::Holds;
        };
        let saved = *bookmark.borrow();
        if saved
            .document
            .is_none_or(|document| document == request.document)
        {
            return Standing::Holds;
        }
        let mut standing = Standing::Holds;
        for (point, prefix) in [
            // A drag that turns round anchors at the other side of the word
            // it began with, taken from the press and not from this text. The
            // side saved still tells whether that word can be trusted.
            (state.anchor.and(saved.anchor), saved.anchor_prefix),
            // An end the pointer hit just now is in the text now shown.
            (
                state.end.filter(|_| state.end == saved.end),
                saved.end_prefix,
            ),
        ] {
            let Some(point) = point else {
                continue;
            };
            match prefix.zip(read.mounted_fingerprint(point, within)) {
                Some((then, now)) if then != now => return Standing::Changed,
                Some(_) => {}
                None => standing = Standing::Unchecked,
            }
        }
        standing
    }

    /// Highlights what is selected, and saves it. This is the one place that
    /// decides when a highlight goes: once nothing is selected, or the text
    /// under it is known to have changed. While that can't be told, as when an
    /// end is out of view and the catalog is behind a streaming answer, the
    /// rows keep what they highlight. Returns the ranges highlighted, where
    /// they are known, and whether any row changed.
    fn show_selection(
        &mut self,
        state: &mut State,
        read: &Read,
        within: usize,
        content: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
    ) -> (Option<Ranges>, bool) {
        let reset = std::mem::take(&mut state.reset);
        let standing = self.standing(state, read, within);
        let ranges = matches!(standing, Standing::Holds)
            .then(|| state.ranges(read))
            .flatten();
        // A mounted read may be missing the offscreen end of a selection.
        // Only a complete, nonempty catalog can invalidate such an endpoint.
        let complete = read
            .catalog
            .as_ref()
            .map_or(!read.mounted_logical, |catalog| !catalog.is_empty());
        if matches!(standing, Standing::Changed) || !state.selects() || ranges.is_none() && complete
        {
            state.forget();
        }
        self.save_bookmark(state, read, !matches!(standing, Standing::Unchecked));
        if ranges.is_none() && state.selects() && self.catalog.is_none() && !reset {
            return (None, false);
        }
        let mut apply = Apply {
            ranges: ranges.as_deref().unwrap_or(&[]),
            index: 0,
            changed: 0,
        };
        self.content
            .as_widget_mut()
            .operate(content, layout, renderer, &mut apply);
        let changed = apply.changed > 0;
        (ranges, changed)
    }

    /// Makes way for a selection that takes over nothing from the last one:
    /// not its fingerprints, nor what rows highlight for it.
    fn start_over(&self, state: &mut State) {
        if let Some(bookmark) = &self.bookmark {
            *bookmark.borrow_mut() = Bookmark::default();
        }
        state.reset = true;
    }

    /// Saves what is selected. The ends not `checked` in the text now shown
    /// stay saved as of the document they were last known in.
    fn save_bookmark(&self, state: &State, read: &Read, checked: bool) {
        let Some(bookmark) = &self.bookmark else {
            return;
        };
        let mut bookmark = bookmark.borrow_mut();
        let fingerprint = |point: Option<Endpoint>, previous, prefix: Option<[u8; 32]>| {
            let point = point?;
            if Some(point) == previous && prefix.is_some() {
                return prefix;
            }
            self.catalog
                .as_ref()
                .and_then(|catalog| catalog.fingerprint(point))
                .or_else(|| read.mounted_fingerprint(point, usize::MAX))
        };
        *bookmark = Bookmark {
            anchor: state.anchor,
            end: state.end,
            anchor_prefix: fingerprint(state.anchor, bookmark.anchor, bookmark.anchor_prefix),
            end_prefix: fingerprint(state.end, bookmark.end, bookmark.end_prefix),
            document: if checked {
                self.request.map(|request| request.document)
            } else {
                bookmark.document
            },
            pending: state.pending,
        };
    }

    fn request_catalog(&self, shell: &mut Shell<'_, Message>) {
        if let Some((target, _)) = &self.context
            && self.request.is_some_and(|request| !request.building)
            && self.catalog.is_none()
            && !self.requested.replace(true)
        {
            shell.publish(action(Action::SelectionRequested(*target, None)));
        }
    }

    /// The menu a key opens: on the link that has the keyboard, or else on the
    /// last of what is selected with it.
    fn menu_at_keyboard(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
    ) -> Option<KeyedMenu> {
        let mut read = self.read(None, true);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut read);
        if let Some((at, link)) = read.keyed_link.take() {
            return Some(KeyedMenu {
                at,
                link: Some(link),
            });
        }
        let state = tree.state.downcast_ref::<State>();
        if !state.focused || (state.pending.is_none() && state.anchor == state.end) {
            return None;
        }
        let on_screen = read
            .blocks
            .iter()
            .rev()
            .filter(|block| !block.painted.is_empty())
            .find_map(|block| block.visible);
        Some(KeyedMenu {
            // Scrolled out of view, it is still what the menu is for.
            at: on_screen.unwrap_or_else(|| layout.bounds()).center(),
            link: None,
        })
    }

    /// Has the menu about to open offer `link`, and what is selected with it
    /// if `with_selection`.
    fn offer_link(&self, link: Option<(Target, markdown::Uri)>, with_selection: bool) {
        if let Some(offered) = &self.menu_link {
            *offered.borrow_mut() = link.map(|(target, address)| OfferedLink {
                target,
                address,
                with_selection,
            });
        }
    }

    /// Selects what a menu opened at `cursor` is about: what is selected, if
    /// it was opened on that, or else the paragraph there. Opened beside the
    /// text it is for what is selected. On a link it is for that link, and
    /// leaves what is selected as it is.
    fn select_for_menu(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        shell: &mut Shell<'_, Message>,
        visible: Rectangle,
    ) {
        self.offer_link(None, false);
        let state = tree.state.downcast_mut::<State>();
        if state.dragging {
            return;
        }
        let mut read = self.read(cursor.position(), true);
        read.host_clip = Some(visible);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut read);
        let Some(block) = read.endpoint(true) else {
            return;
        };
        let hit = block.start + block.hit;
        let identity = block.identity;
        // The far half of the last letter selected, and the space after it,
        // hit its end. A line break's end is the start of the next line.
        let holds = |range: &Range<usize>| {
            !range.is_empty()
                && (range.contains(&hit)
                    || range.end == hit && !block.plain[..block.hit].ends_with('\n'))
        };
        let inside = match state.ranges(&read) {
            Some(ranges) => read
                .blocks
                .iter()
                .zip(ranges.iter())
                .any(|(other, range)| std::ptr::eq(other, block) && holds(range)),
            // What is selected can't be placed yet, but it is highlighted.
            None => holds(&block.painted),
        };
        if block.link.is_some() {
            self.offer_link(block.link.clone(), inside);
            return;
        }
        let range = block.paragraph();
        if inside || state.pending.is_some() || range.is_empty() {
            return;
        }
        let at = |byte| Endpoint { identity, byte };
        let (start, end) = (at(range.start), at(range.end));
        self.start_over(state);
        state.anchor = Some(start);
        state.end = Some(end);
        state.initial = Some((start, end));
        state.unit = Unit::Paragraph;
        state.link = None;
        state.focused = true;
        keyboard_owner::claim(state.identity);
        self.request_catalog(shell);
        let (_, changed) = self.show_selection(
            state,
            &read,
            usize::MAX,
            &mut tree.children[0],
            layout,
            renderer,
        );
        if changed {
            shell.request_redraw();
        }
    }

    fn read(&self, pointer: Option<Point>, selecting: bool) -> Read {
        let mut read = Read::with_catalog(
            pointer,
            if selecting {
                self.catalog.clone()
            } else {
                None
            },
        );
        read.mounted_logical = self.request.is_some();
        read
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Endpoint {
    identity: u64,
    byte: usize,
}

/// What is known of a selection in the text now shown.
#[derive(Clone, Copy)]
enum Standing {
    Holds,
    /// An end is in text that isn't mounted, or too long to read here.
    Unchecked,
    Changed,
}

struct State {
    identity: u64,
    context: Option<(Target, Option<String>)>,
    /// What rows highlight is not of what is selected now.
    reset: bool,
    anchor: Option<Endpoint>,
    end: Option<Endpoint>,
    dragging: bool,
    /// The press a drag began with.
    press: Option<Press>,
    pending: Option<PendingSelection>,
    focused: bool,
    link: Option<(Target, markdown::Uri)>,
    pointer: Option<Point>,
    origin: Option<Point>,
    moved: bool,
    modifiers: keyboard::Modifiers,
    click: Option<mouse::Click>,
    unit: Unit,
    initial: Option<(Endpoint, Endpoint)>,
    next_scroll: Option<iced::time::Instant>,
    /// The menu a key is opening.
    menu_by_key: Option<KeyedMenu>,
}

/// A menu opened by a key.
struct KeyedMenu {
    at: Point,
    /// The link it is for, or else it is for what is selected.
    link: Option<(Target, markdown::Uri)>,
}

#[derive(Clone, Copy)]
pub(super) enum PendingSelection {
    All,
    FromStart,
}

#[derive(Clone, Copy, Default)]
enum Unit {
    #[default]
    Character,
    Word,
    Paragraph,
}

impl Unit {
    fn range(self, text: &str, byte: usize) -> Range<usize> {
        let byte = text.floor_char_boundary(byte);
        match self {
            Self::Character => byte..byte,
            Self::Word => text
                .split_word_bound_indices()
                .find(|(start, word)| *start <= byte && byte < start + word.len())
                .map(|(start, word)| start..start + word.len())
                .or_else(|| {
                    (byte == text.len())
                        .then(|| text.split_word_bound_indices().next_back())
                        .flatten()
                        .map(|(start, word)| start..start + word.len())
                })
                .unwrap_or(byte..byte),
            Self::Paragraph => {
                let start = text[..byte].rfind('\n').map_or(0, |newline| newline + 1);
                let end = text[byte..]
                    .find('\n')
                    .map_or(text.len(), |newline| byte + newline + 1);
                start..end
            }
        }
    }
}

impl State {
    fn selects(&self) -> bool {
        self.pending.is_some() || self.anchor.is_some()
    }

    /// Leaves nothing selected, and no gesture under way.
    fn forget(&mut self) {
        self.anchor = None;
        self.end = None;
        self.initial = None;
        self.pending = None;
        self.dragging = false;
        self.link = None;
    }

    fn use_catalog_endpoints(&mut self, catalog: &Catalog) {
        let endpoints = catalog.endpoints();
        self.anchor = endpoints.map(|(anchor, _)| anchor);
        self.end = endpoints.map(|(_, end)| end);
        self.pending = None;
    }

    fn ranges(&self, read: &Read) -> Option<Ranges> {
        if matches!(self.pending, Some(PendingSelection::All)) {
            return Some(Ranges {
                lo: (0, 0),
                hi: (read.blocks.len().saturating_sub(1), 0),
                blocks: read
                    .blocks
                    .iter()
                    .map(|block| block.start..block.start + block.plain.len())
                    .collect(),
                logical: None,
            });
        }
        let anchor = match self.pending {
            Some(PendingSelection::FromStart) => {
                let first = read.blocks.first()?;
                Some(Endpoint {
                    identity: first.identity,
                    byte: first.start,
                })
            }
            _ => self.anchor,
        };
        read.ranges(anchor?, self.end?)
    }

    fn extend(&mut self, read: &Read, block: &Block) {
        let range = block.hit_range(self.unit);
        let low = Endpoint {
            identity: block.identity,
            byte: range.start,
        };
        let high = Endpoint {
            identity: block.identity,
            byte: range.end,
        };
        if let Some((start, end)) = self.initial {
            let index = |point: Endpoint| {
                if let Some(catalog) = &read.catalog {
                    catalog
                        .position(point.identity)
                        .map(|index| (index, point.byte))
                } else {
                    read.blocks
                        .iter()
                        .position(|block| block.local_byte(point).is_some())
                        .map(|index| (index, point.byte))
                }
            };
            let backward = if low.identity == start.identity {
                low.byte < start.byte
            } else {
                match index(low).zip(index(start)) {
                    Some((low, start)) => low < start,
                    // Out of view, and in no catalog yet, the start is still
                    // on the side the drag left it.
                    None => self.anchor == Some(end),
                }
            };
            if backward {
                self.anchor = Some(end);
                self.end = Some(low);
            } else {
                self.anchor = Some(start);
                self.end = Some(high);
            }
        } else {
            self.end = Some(high);
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            identity: keyboard_owner::identity(),
            context: None,
            reset: false,
            anchor: None,
            end: None,
            dragging: false,
            press: None,
            pending: None,
            focused: false,
            link: None,
            pointer: None,
            origin: None,
            moved: false,
            modifiers: keyboard::Modifiers::empty(),
            click: None,
            unit: Unit::Character,
            initial: None,
            next_scroll: None,
            menu_by_key: None,
        }
    }
}

impl operation::Focusable for State {
    fn is_focused(&self) -> bool {
        self.focused
    }
    fn focus(&mut self) {
        self.focused = true;
        keyboard_owner::claim(self.identity);
    }
    fn unfocus(&mut self) {
        self.focused = false;
        self.dragging = false;
        self.link = None;
    }
    /// The conversation's text takes the keyboard from a click, to be
    /// copied. Tab goes to the controls in it.
    fn is_focus_stop(&self) -> bool {
        false
    }
}

struct Frame {
    identity: u64,
    kind: Kind,
    first_block: usize,
}
#[derive(Clone)]
struct ListMarker {
    marker: String,
    indent: usize,
    content_indent: usize,
    first: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Cell {
    table: u64,
    row: usize,
    column: usize,
}
struct Table {
    columns: usize,
    rows: usize,
    cells: HashMap<(usize, usize), usize>,
    first_block: usize,
    last_block: usize,
    has_text: bool,
    lists: Vec<ListMarker>,
}
impl Table {
    /// Whether `ranges` runs over the whole table and it holds no text, which
    /// a copy gives as its empty cells.
    fn empty_within(&self, ranges: &Ranges) -> bool {
        !self.has_text && ranges.lo.0 < self.first_block && self.last_block <= ranges.hi.0
    }
}
struct Ranges {
    blocks: Vec<Range<usize>>,
    lo: (usize, usize),
    hi: (usize, usize),
    logical: Option<(Endpoint, Endpoint)>,
}
impl std::ops::Deref for Ranges {
    type Target = [Range<usize>];
    fn deref(&self) -> &Self::Target {
        &self.blocks
    }
}

struct Block {
    identity: u64,
    /// Whether `identity` is the one a catalog lists it by.
    logical: bool,
    start: usize,
    plain: Arc<str>,
    block: Option<Arc<str>>,
    /// What parts of `plain` copy as instead; see [`markdown::Inlines`].
    copies: Option<Arc<markdown::Inlines>>,
    #[cfg(test)]
    bounds: Rectangle,
    visible: Option<Rectangle>,
    hit: usize,
    /// What its row highlights now.
    painted: Range<usize>,
    link: Option<(Target, markdown::Uri)>,
    lists: Vec<ListMarker>,
    cell: Option<Cell>,
}

struct LogicalText {
    identity: u64,
    plain: Arc<str>,
    copies: Option<Arc<markdown::Inlines>>,
}

impl Block {
    fn hit_range(&self, unit: Unit) -> Range<usize> {
        if let Some(block) = &self.block {
            return unit.range(block, self.start + self.hit);
        }
        let range = unit.range(&self.plain, self.hit);
        self.start + range.start..self.start + range.end
    }

    /// The paragraph hit, without the line break after it; empty where it
    /// holds nothing to read.
    fn paragraph(&self) -> Range<usize> {
        let (text, offset) = match &self.block {
            Some(block) => (block, 0),
            None => (&self.plain, self.start),
        };
        let mut range = self.hit_range(Unit::Paragraph);
        let words = text[range.start - offset..range.end - offset].trim_end();
        range.end = range.start + words.len();
        range
    }

    fn local_byte(&self, endpoint: Endpoint) -> Option<usize> {
        (self.identity == endpoint.identity).then_some(())?;
        let byte = endpoint.byte.checked_sub(self.start)?;
        self.plain.is_char_boundary(byte).then_some(byte)
    }

    /// `plain[range]` as Copy gives it.
    fn copied(&self, range: Range<usize>) -> String {
        match &self.copies {
            Some(copies) => copies.copy(&self.plain, range),
            None => self.plain[range].to_owned(),
        }
    }
}

// Native row positions and clip extents can round on opposite sides of one
// f32 addition. Admit only the adjacent representable boundary, never a pixel
// tolerance or a genuinely clipped/offscreen caret row.
fn enclosed_caret_row(bounds: Rectangle, clip: Rectangle, translation: Vector) -> bool {
    let bottom = bounds.y + bounds.height;
    // Compare in the original native layout frame. At a large scroll offset,
    // one representable layout step is larger than a screen-coordinate step.
    let clip_top = clip.y + translation.y;
    let clip_bottom = (clip.y + clip.height) + translation.y;
    bounds.x.is_finite()
        && translation.x.is_finite()
        && translation.y.is_finite()
        && bounds.width.is_finite()
        && bounds.width >= 0.0
        && bounds.y.is_finite()
        && bounds.height.is_finite()
        && bottom.is_finite()
        && clip.x.is_finite()
        && clip.y.is_finite()
        && clip.height.is_finite()
        && clip_top.is_finite()
        && clip_bottom.is_finite()
        && clip.width.is_finite()
        && clip.width > 0.0
        && bounds.height > 0.0
        && clip.height > 0.0
        && bottom > clip_top
        && bounds.y < clip_bottom
        && bounds.y >= clip_top.next_down()
        && bottom <= clip_bottom.next_up()
}

// A native scrollable rounds its rendered translation to a whole pixel.
// The final rendered bucket owns its terminal caret even if that rounding
// leaves a fraction of the source row below the viewport. This is not an
// assertion about the opaque unrounded scroll offset.
#[derive(Clone, Copy)]
struct RenderedEnd {
    viewport: Rectangle,
    content: Rectangle,
    offset: Vector,
}
impl RenderedEnd {
    fn contains_caret(self, row: Rectangle, clip: Rectangle, translation: Vector) -> bool {
        let travel = (self.content.height - self.viewport.height).max(0.0);
        let content_bottom = self.content.y + self.content.height;
        let row_bottom = row.y + row.height;
        let clip_top = clip.y + translation.y;
        let clip_bottom = (clip.y + clip.height) + translation.y;
        // The viewport is before this scrollable's own translation. Bring its
        // end into the same original layout frame as the current content row.
        let viewport_bottom = (self.viewport.y + self.viewport.height) + self.offset.y;
        travel.is_finite()
            && travel > 0.0
            && self.offset.x.is_finite()
            && self.offset.y.is_finite()
            && self.offset.y > 0.0
            && self.offset.y == travel.round()
            && translation.x.is_finite()
            && translation.y.is_finite()
            && enclosed_caret_row(self.viewport, self.viewport, Vector::ZERO)
            && enclosed_caret_row(row, self.content, Vector::ZERO)
            && enclosed_caret_row(clip, clip, Vector::ZERO)
            && clip_top.is_finite()
            && clip_bottom.is_finite()
            && viewport_bottom.is_finite()
            && row_bottom >= content_bottom.next_down()
            && row_bottom <= content_bottom.next_up()
            && row.y >= clip_top.next_down()
            && row_bottom > clip_top
            && row.y < clip_bottom
            // An ancestor must preserve this scrollable's native end edge;
            // an outer viewport hiding that edge cannot grant an endpoint.
            && viewport_bottom <= clip_bottom.next_up()
    }
}

struct Read {
    catalog: Option<Arc<Catalog>>,
    mounted_logical: bool,
    blocks: Vec<Block>,
    pointer: Option<Point>,
    /// The link that has the keyboard, and where it is on screen.
    keyed_link: Option<(Point, (Target, markdown::Uri))>,
    // Only an active drag supplies raw boundary intent. Ordinary hit testing
    // and endpoint candidate choice keep their clipped pointer.
    drag_pointer: Option<Point>,
    translation: Vector,
    pending: Option<(Vector, Rectangle, Rectangle)>,
    clip: Option<Rectangle>,
    // The host viewport constrains only the terminal exception, preserving
    // ordinary clipped hit testing and endpoint candidate behavior.
    host_clip: Option<Rectangle>,
    rendered_end: Option<RenderedEnd>,
    frames: Vec<Frame>,
    tables: HashMap<u64, Table>,
    table_order: Vec<u64>,
}

impl Read {
    fn new(pointer: Option<Point>) -> Self {
        Self {
            catalog: None,
            mounted_logical: false,
            blocks: Vec::new(),
            pointer,
            keyed_link: None,
            drag_pointer: None,
            translation: Vector::ZERO,
            pending: None,
            clip: None,
            host_clip: None,
            rendered_end: None,
            frames: Vec::new(),
            tables: HashMap::new(),
            table_order: Vec::new(),
        }
    }

    fn with_catalog(pointer: Option<Point>, catalog: Option<Arc<Catalog>>) -> Self {
        Self {
            catalog,
            ..Self::new(pointer)
        }
    }
    fn terminal_caret_end(&self, prose: &Prose, bounds: Rectangle) -> Option<usize> {
        let logical = prose.logical.as_ref().filter(|_| prose.logical_active)?;
        let pointer = self.drag_pointer?;
        let pointer_y = pointer.y + self.translation.y;
        let clip = match self.host_clip {
            Some(host) => self.clip?.intersection(&host)?,
            None => self.clip?,
        };
        if !prose.empty_line_caret()
            || !matches!(prose.plain.as_ref(), "\n" | "\r\n")
            || !pointer.x.is_finite()
            || !pointer_y.is_finite()
            || pointer_y < bounds.y + bounds.height
            || !(enclosed_caret_row(bounds, clip, self.translation)
                || self
                    .rendered_end
                    .is_some_and(|end| end.contains_caret(bounds, clip, self.translation)))
        {
            return None;
        }
        let source = match &self.catalog {
            Some(catalog) => catalog.text(logical.identity),
            None => logical
                .block
                .as_ref()
                .map(selectable_prose::BlockSource::get),
        }?;
        let end = logical.start.checked_add(prose.plain.len())?;
        (end == source.len() && source.get(logical.start..end) == Some(prose.plain.as_ref()))
            .then_some(prose.plain.len())
    }

    fn list_markers(&self) -> Vec<ListMarker> {
        let mut lists = Vec::new();
        let mut indent = 0;
        for frame in &self.frames {
            if let Kind::ListItem(marker) = &frame.kind {
                // Checkbox text is content, not the Markdown list marker width.
                let width = marker.split_whitespace().next().unwrap_or_default().len() + 1;
                lists.push(ListMarker {
                    marker: marker.clone(),
                    indent,
                    content_indent: indent + width,
                    first: frame.first_block == self.blocks.len(),
                });
                indent += width;
            }
        }
        lists
    }

    fn endpoint(&self, inside: bool) -> Option<&Block> {
        let point = self.pointer?;
        let distance = |bounds: Rectangle| {
            let dx = (bounds.x - point.x)
                .max(0.0)
                .max(point.x - bounds.x - bounds.width);
            let dy = (bounds.y - point.y)
                .max(0.0)
                .max(point.y - bounds.y - bounds.height);
            dx * dx + dy * dy
        };
        self.blocks
            .iter()
            .filter(|block| block.visible.is_some())
            .filter(|block| !inside || block.visible.is_some_and(|visible| visible.contains(point)))
            .min_by(|a, b| distance(a.visible.unwrap()).total_cmp(&distance(b.visible.unwrap())))
    }

    /// The fingerprint at `point`, where its block is mounted and `point` is
    /// among its first `within` bytes.
    fn mounted_fingerprint(&self, point: Endpoint, within: usize) -> Option<[u8; 32]> {
        if point.byte >= within {
            return None;
        }
        self.blocks
            .iter()
            .filter(|block| block.identity == point.identity)
            .find_map(|block| {
                let source = block
                    .block
                    .as_deref()
                    .or_else(|| (block.start == 0).then_some(block.plain.as_ref()))?;
                document::mounted_fingerprint(source, point.byte)
            })
    }

    fn ranges(&self, anchor: Endpoint, end: Endpoint) -> Option<Ranges> {
        if let Some(catalog) = &self.catalog {
            catalog.bounds(anchor, end)?;
            return Some(Ranges {
                lo: (0, 0),
                hi: (self.blocks.len().saturating_sub(1), 0),
                blocks: self
                    .blocks
                    .iter()
                    .map(|block| catalog.range(anchor, end, block.identity))
                    .collect(),
                logical: Some((anchor, end)),
            });
        }
        let locate = |point: Endpoint| {
            self.blocks
                .iter()
                .enumerate()
                .find_map(|(index, block)| Some((index, block.local_byte(point)?)))
        };
        let anchor = locate(anchor)?;
        let end = locate(end)?;
        let (lo, hi) = if anchor <= end {
            (anchor, end)
        } else {
            (end, anchor)
        };
        Some(Ranges {
            lo,
            hi,
            logical: None,
            blocks: self
                .blocks
                .iter()
                .enumerate()
                .map(|(index, block)| {
                    if index < lo.0 || index > hi.0 {
                        0..0
                    } else {
                        let start = if index == lo.0 { lo.1 } else { 0 };
                        let end = if index == hi.0 {
                            hi.1
                        } else {
                            block.plain.len()
                        };
                        block.start + start..block.start + end
                    }
                })
                .collect(),
        })
    }

    // One pass over selected prose, independent of the number of tables.
    fn table_values(&self, ranges: &Ranges) -> HashMap<u64, HashMap<(usize, usize), String>> {
        let mut tables: HashMap<u64, HashMap<(usize, usize), String>> = HashMap::new();
        let mut previous_lists = HashSet::new();
        for (block, range) in self.blocks.iter().zip(ranges.iter()) {
            if range.is_empty() {
                continue;
            }
            if let Some(cell) = block.cell {
                let value = tables
                    .entry(cell.table)
                    .or_default()
                    .entry((cell.row, cell.column))
                    .or_default();
                let parents = &self.tables[&cell.table].lists;
                let lists = &block.lists[parents.len()..];
                let first = range.start == 0 && lists.iter().any(|list| list.first);
                if !value.is_empty() {
                    value.push_str(if first && previous_lists.contains(&cell) {
                        "\n"
                    } else {
                        "\n\n"
                    });
                }
                let indent = parents.last().map_or(0, |list| list.content_indent);
                value.push_str(&Self::list_text(
                    &block.copied(range.clone()),
                    lists,
                    range.start == 0,
                    indent,
                ));
                if lists.is_empty() {
                    previous_lists.remove(&cell);
                } else {
                    previous_lists.insert(cell);
                }
            }
        }
        tables
    }

    fn list_text(text: &str, lists: &[ListMarker], beginning: bool, base_indent: usize) -> String {
        if !beginning || lists.is_empty() {
            return text.to_owned();
        }
        let mut result = String::new();
        for list in lists.iter().filter(|list| list.first) {
            if !result.is_empty() {
                result.push('\n');
            }
            result.push_str(&" ".repeat(list.indent.saturating_sub(base_indent)));
            result.push_str(&list.marker);
            result.push(' ');
        }
        let indent = lists
            .last()
            .unwrap()
            .content_indent
            .saturating_sub(base_indent);
        if result.is_empty() {
            result.push_str(&" ".repeat(indent));
        }
        for (index, line) in text.split('\n').enumerate() {
            if index > 0 {
                result.push('\n');
                result.push_str(&" ".repeat(indent));
            }
            result.push_str(line);
        }
        result
    }

    /// What is selected, where that is text of one block alone: exactly the
    /// text highlighted. An end that only touches the block before or after
    /// takes nothing from it. A selection that leaves a table's cell is the
    /// table's to tell, since it takes the break between cells too.
    fn copied_alone(&self, ranges: &Ranges) -> Option<String> {
        let mut taken = self
            .blocks
            .iter()
            .zip(ranges.iter())
            .filter(|(_, range)| !range.is_empty());
        let (block, range) = taken.next()?;
        let alone = taken.next().is_none()
            && (block.cell.is_none() || ranges.lo.0 == ranges.hi.0)
            && !self.tables.values().any(|table| table.empty_within(ranges));
        alone.then(|| block.copied(range.clone()))
    }

    fn copy(&self, ranges: &Ranges) -> String {
        if let Some(catalog) = &self.catalog {
            return ranges
                .logical
                .and_then(|(anchor, end)| catalog.copy(anchor, end))
                .unwrap_or_default();
        }
        // Markers and indentation tell blocks apart, so they are restored
        // only where a selection takes from several.
        if let Some(text) = self.copied_alone(ranges) {
            return text;
        }
        let values = self.table_values(ranges);
        let mut result = String::new();
        let mut emitted = false;
        let mut previous_list = false;
        let mut append = |text: String, lists: &[ListMarker], beginning: bool| {
            let first_item = beginning && lists.iter().any(|list| list.first);
            if emitted {
                result.push_str(if first_item && !lists.is_empty() && previous_list {
                    "\n"
                } else {
                    "\n\n"
                });
            }
            result.push_str(&Self::list_text(&text, lists, beginning, 0));
            emitted = true;
            previous_list = !lists.is_empty();
        };
        let mut tables = self.table_order.iter().peekable();
        for (index, (block, range)) in self.blocks.iter().zip(ranges.iter()).enumerate() {
            while let Some(&&identity) = tables.peek() {
                let table = &self.tables[&identity];
                if table.first_block > index {
                    break;
                }
                tables.next();
                if let Some(values) = values.get(&identity) {
                    let beginning = ranges.lo.0 < table.first_block
                        || (ranges.lo.0 == table.first_block && ranges.lo.1 == 0);
                    append(
                        self.copy_table(identity, ranges, values),
                        &table.lists,
                        beginning,
                    );
                } else if table.empty_within(ranges) {
                    append(
                        self.copy_table(identity, ranges, &HashMap::new()),
                        &table.lists,
                        true,
                    );
                }
            }
            if !range.is_empty() && block.cell.is_none() {
                append(block.copied(range.clone()), &block.lists, range.start == 0);
            }
        }
        result
    }

    fn copy_table(
        &self,
        identity: u64,
        ranges: &Ranges,
        values: &HashMap<(usize, usize), String>,
    ) -> String {
        let Some(table) = self.tables.get(&identity) else {
            return String::new();
        };
        if table.columns == 0 || table.rows == 0 {
            return String::new();
        }
        let coordinate = |cell: Cell| cell.row * table.columns + cell.column;
        let lo_cell = self.blocks[ranges.lo.0]
            .cell
            .filter(|cell| cell.table == identity);
        let hi_cell = self.blocks[ranges.hi.0]
            .cell
            .filter(|cell| cell.table == identity);
        let first = lo_cell.map_or(0, coordinate);
        let last = if let Some(cell) = hi_cell {
            let end = coordinate(cell);
            if ranges.hi.1 == 0
                && table.cells.get(&(cell.row, cell.column)).copied() == Some(ranges.hi.0)
            {
                let Some(previous) = end.checked_sub(1) else {
                    return String::new();
                };
                previous
            } else {
                end
            }
        } else {
            table.rows * table.columns - 1
        };
        if first > last {
            return String::new();
        }
        if first == last {
            return values
                .get(&(first / table.columns, first % table.columns))
                .cloned()
                .unwrap_or_default();
        }
        let mut result = String::new();
        for coordinate in first..=last {
            let row = coordinate / table.columns;
            let column = coordinate % table.columns;
            if coordinate != first {
                result.push(if column == 0 { '\n' } else { '\t' });
            }
            let value = if table.cells.contains_key(&(row, column)) {
                values
                    .get(&(row, column))
                    .map(String::as_str)
                    .unwrap_or_default()
            } else {
                ""
            };
            if value.contains(['\t', '\n', '\r', '"']) {
                result.push('"');
                result.push_str(&value.replace('"', "\"\""));
                result.push('"');
            } else {
                result.push_str(value);
            }
        }
        result
    }
}

impl Operation for Read {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let previous = self.translation;
        let clip = self.clip;
        let rendered_end = self.rendered_end;
        if let Some((translation, bounds, content)) = self.pending.take() {
            // Replace even when the nested scrollable is not at its end, so
            // an enclosing scrollable can never authorize a nested row.
            self.rendered_end = Some(RenderedEnd {
                viewport: bounds,
                content,
                offset: translation,
            });
            let bounds = Rectangle {
                x: bounds.x - self.translation.x,
                y: bounds.y - self.translation.y,
                ..bounds
            };
            self.clip = Some(self.clip.map_or(bounds, |clip| {
                clip.intersection(&bounds).unwrap_or_default()
            }));
            self.translation += translation;
        }
        operate(self);
        self.translation = previous;
        self.clip = clip;
        self.rendered_end = rendered_end;
    }

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        self.pending = Some((translation, bounds, content));
    }

    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
            policy.visit = false;
            return;
        }
        if let Some(enter) = state.downcast_ref::<boundary::Enter>() {
            if let Kind::Table { columns, rows } = &enter.kind {
                self.table_order.push(enter.identity);
                let lists = self.list_markers();
                self.tables.insert(
                    enter.identity,
                    Table {
                        columns: *columns,
                        rows: *rows,
                        cells: HashMap::new(),
                        first_block: self.blocks.len(),
                        last_block: self.blocks.len(),
                        has_text: false,
                        lists,
                    },
                );
            }
            if let Kind::Cell { row, column } = &enter.kind
                && let Some(table) = self
                    .frames
                    .iter()
                    .rev()
                    .find_map(|frame| {
                        matches!(frame.kind, Kind::Table { .. }).then_some(frame.identity)
                    })
                    .and_then(|identity| self.tables.get_mut(&identity))
            {
                table.cells.insert((*row, *column), self.blocks.len());
            }
            self.frames.push(Frame {
                identity: enter.identity,
                kind: enter.kind.clone(),
                first_block: self.blocks.len(),
            });
            return;
        }
        if state.is::<boundary::Exit>() {
            if let Some(frame) = self.frames.pop()
                && let Some(table) = self.tables.get_mut(&frame.identity)
            {
                table.last_block = self.blocks.len();
            }
            return;
        }
        let native_bounds = bounds;
        let bounds = Rectangle {
            x: bounds.x - self.translation.x,
            y: bounds.y - self.translation.y,
            ..bounds
        };
        let (name, start, plain, block, copies, hit, painted, link, mounted, empty_caret) =
            if let Some(prose) = state.downcast_mut::<Prose>() {
                prose.managed = true;
                if let Some((line, link)) = prose.keyed_link() {
                    let at = bounds.position() + (line.center() - Point::ORIGIN);
                    let at = self
                        .clip
                        .and_then(|clip| clipped_pointer(Some(at), clip))
                        .unwrap_or(at);
                    self.keyed_link = Some((at, link));
                }
                prose.logical_active =
                    (self.catalog.is_some() || self.mounted_logical) && prose.logical.is_some();
                let logical = prose.logical.as_ref().filter(|_| prose.logical_active);
                let position = self
                    .clip
                    .map_or(self.pointer, |clip| clipped_pointer(self.pointer, clip))
                    .map(|point| point - Vector::new(bounds.x, bounds.y));
                let catalogued = logical.and_then(|logical| {
                    let catalog = self.catalog.as_ref()?;
                    Some((
                        catalog.text(logical.identity)?,
                        catalog.copies(logical.identity),
                    ))
                });
                let base = logical.map_or(0, |logical| logical.start);
                let start = if catalogued.is_some() { 0 } else { base };
                let block = if catalogued.is_some() {
                    None
                } else {
                    logical
                        .and_then(|logical| logical.block.as_ref())
                        .map(selectable_prose::BlockSource::get)
                };
                let (plain, copies) =
                    catalogued.unwrap_or_else(|| (prose.plain.clone(), prose.inlines.clone()));
                (
                    logical.map_or((prose.identity, false), |logical| (logical.identity, true)),
                    start,
                    plain,
                    block,
                    copies,
                    position.map_or(0, |point| {
                        self.terminal_caret_end(prose, native_bounds)
                            .unwrap_or_else(|| prose.hit(point))
                            + base
                            - start
                    }),
                    base + prose.anchor.min(prose.end)..base + prose.anchor.max(prose.end),
                    position
                        .filter(|_| self.pointer.is_some_and(|point| bounds.contains(point)))
                        .and_then(|point| prose.target.zip(prose.link(point))),
                    true,
                    prose.empty_line_caret(),
                )
            } else if let Some(logical) = state.downcast_ref::<LogicalText>() {
                (
                    (logical.identity, true),
                    0,
                    logical.plain.clone(),
                    None,
                    logical.copies.clone(),
                    0,
                    0..0,
                    None,
                    false,
                    false,
                )
            } else {
                return;
            };
        let (identity, logical) = name;
        let lists = self.list_markers();
        let mut table = None;
        let mut cell = None;
        for frame in &self.frames {
            match &frame.kind {
                Kind::ListItem(_) => {}
                Kind::Table { .. } => {
                    table = Some(frame.identity);
                    cell = None;
                }
                Kind::Cell { row, column } => {
                    cell = table.map(|table| Cell {
                        table,
                        row: *row,
                        column: *column,
                    })
                }
            }
        }
        if !plain.is_empty() {
            for frame in &self.frames {
                if let Some(table) = self.tables.get_mut(&frame.identity) {
                    table.has_text = true;
                }
            }
        }
        // An empty physical line has zero natural horizontal extent, but
        // its logical caret can be selected throughout the clipped row band.
        // This changes hit geometry only, never native scroll content width.
        let hit_bounds = if empty_caret {
            self.clip.map_or(
                Rectangle {
                    width: 1.0,
                    ..bounds
                },
                |clip| Rectangle {
                    x: clip.x,
                    width: clip.width,
                    ..bounds
                },
            )
        } else {
            bounds
        };
        self.blocks.push(Block {
            identity,
            logical,
            start,
            block,
            lists,
            cell,
            plain,
            copies,
            #[cfg(test)]
            bounds,
            visible: mounted
                .then(|| {
                    self.clip
                        .map_or(Some(hit_bounds), |clip| hit_bounds.intersection(&clip))
                })
                .flatten(),
            hit,
            painted,
            link,
        });
    }
}

#[cfg(test)]
pub(super) fn mounted_text_point(
    ui: &mut iced::runtime::UserInterface<'_, Message, cosmic::Theme, cosmic::Renderer>,
    renderer: &cosmic::Renderer,
) -> Option<Point> {
    let mut read = Read::new(None);
    ui.operate(renderer, &mut read);
    read.blocks.iter().find_map(|block| {
        block
            .visible
            .filter(|_| block.plain.contains("scoring the submission"))
            .map(|bounds| bounds.center())
    })
}

struct Apply<'a> {
    ranges: &'a [Range<usize>],
    index: usize,
    changed: usize,
}

struct DragScroll {
    delta: f32,
    visited: bool,
    changed: bool,
    bottom_id: Option<Id>,
}
impl Operation for DragScroll {
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
            policy.visit = false;
        }
    }
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.visited {
            visit(self);
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if self.visited {
            return;
        }
        self.visited = true;
        let top =
            (translation.y + self.delta).clamp(0.0, (content.height - bounds.height).max(0.0));
        self.changed = (top - translation.y).abs() > f32::EPSILON;
        if self.changed {
            let delta = top - translation.y;
            state.scroll_by(
                operation::scrollable::AbsoluteOffset {
                    x: 0.0,
                    y: if id.is_some() && id == self.bottom_id.as_ref() {
                        -delta
                    } else {
                        delta
                    },
                },
                bounds,
                content,
            );
        }
    }
}

fn clipped_pointer(pointer: Option<Point>, viewport: Rectangle) -> Option<Point> {
    pointer.map(|point| {
        Point::new(
            point.x.clamp(viewport.x, viewport.x + viewport.width),
            point
                .y
                .clamp(viewport.y, viewport.y + (viewport.height - 0.01).max(0.0)),
        )
    })
}
impl Operation for Apply<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
            policy.visit = false;
            return;
        }
        let Some(prose) = state.downcast_mut::<Prose>() else {
            return;
        };
        let mut range = self.ranges.get(self.index).cloned().unwrap_or(0..0);
        if let Some(logical) = prose.logical.as_ref().filter(|_| prose.logical_active) {
            range = range
                .start
                .saturating_sub(logical.start)
                .min(prose.plain.len())
                ..range
                    .end
                    .saturating_sub(logical.start)
                    .min(prose.plain.len());
        }
        self.index += 1;
        if (prose.anchor, prose.end) != (range.start, range.end) {
            prose.anchor = range.start;
            prose.end = range.end;
            // Propagated through each exchange's update shell, which also
            // invalidates its retained layout. Only changed exchanges reflow.
            prose.dirty = true;
            self.changed += 1;
            operation::invalidate_layout();
        }
    }
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Selection<'_> {
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        let bookmark = self
            .bookmark
            .as_ref()
            .map(|bookmark| *bookmark.borrow())
            .unwrap_or_default();
        tree::State::new(State {
            anchor: bookmark.anchor,
            end: bookmark.end,
            pending: bookmark.pending,
            context: self
                .context
                .as_ref()
                .map(|(target, subagent)| (*target, subagent.as_deref().map(str::to_owned))),
            ..State::default()
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        if state
            .context
            .as_ref()
            .map(|(target, subagent)| (*target, subagent.as_deref()))
            != self
                .context
                .as_ref()
                .map(|(target, subagent)| (*target, subagent.as_deref()))
        {
            let bookmark = self
                .bookmark
                .as_ref()
                .map(|bookmark| *bookmark.borrow())
                .unwrap_or_default();
            *state = State {
                context: self
                    .context
                    .as_ref()
                    .map(|(target, subagent)| (*target, subagent.as_deref().map(str::to_owned))),
                reset: true,
                anchor: bookmark.anchor,
                end: bookmark.end,
                pending: bookmark.pending,
                ..State::default()
            };
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let state = tree.state.downcast_mut::<State>();
        if let Some(bookmark) = &self.bookmark {
            let saved = *bookmark.borrow();
            if self
                .request
                .is_some_and(|request| saved.unverified_in(request.document))
                || self
                    .catalog
                    .as_ref()
                    .is_some_and(|catalog| saved.changed(catalog))
            {
                state.forget();
                self.start_over(state);
            }
        }
        if let Some(pending) = state.pending
            && let Some(catalog) = self.catalog.as_ref()
        {
            match pending {
                PendingSelection::All => state.use_catalog_endpoints(catalog),
                PendingSelection::FromStart => {
                    state.anchor = catalog.endpoints().map(|(anchor, _)| anchor);
                    state.pending = None;
                }
            }
        }
        let selecting = state.selects();
        if selecting || state.reset {
            // A reset with nothing selected, as on opening a chat or showing
            // a subagent whose tree was not kept, only clears what the
            // mounted rows highlight and marks them managed. It needs no
            // catalog, which for a long answer is its whole document (#7496).
            let mut read = self.read(None, selecting);
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
                &mut read,
            );
            // This runs for every chunk of an answer, so it reads no more of
            // a long block than the catalog's first checkpoint.
            let (_, changed) = self.show_selection(
                state,
                &read,
                document::PREFIX_STRIDE,
                &mut tree.children[0],
                Layout::new(&node),
                renderer,
            );
            if changed {
                return self.content.as_widget_mut().layout(
                    &mut tree.children[0],
                    renderer,
                    limits,
                );
            }
        }
        node
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();
        operation.focusable(None, layout.bounds(), state);
        let mut menu = crate::interaction::MenuPlace::default();
        operation.custom(None, layout.bounds(), &mut menu);
        if menu.wanted {
            let keyed = self.menu_at_keyboard(tree, layout, renderer);
            menu.at = keyed.as_ref().map(|keyed| keyed.at);
            tree.state.downcast_mut::<State>().menu_by_key = keyed;
            operation.custom(None, layout.bounds(), &mut menu);
        }
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        // The right click a key makes to open the menu is for what has the
        // keyboard. Nothing under it hears it: a press would take the keyboard
        // from the link, and a picture there would open a menu of its own.
        // What is there hears that the pointer left instead, which closes the
        // card of a pull request the pointer rests on: the menu is in front of
        // the text now, and has Escape.
        if let Some(menu) = state.menu_by_key.take()
            && cursor.position() == Some(menu.at)
        {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => {
                    state.menu_by_key = Some(menu);
                    self.content.as_widget_mut().update(
                        &mut tree.children[0],
                        &Event::Mouse(mouse::Event::CursorLeft),
                        layout,
                        mouse::Cursor::Unavailable,
                        renderer,
                        clipboard,
                        shell,
                        viewport,
                    );
                    return;
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)) => {
                    self.offer_link(menu.link, true);
                    return;
                }
                _ => {}
            }
        }
        if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) = event {
            state.modifiers = *modifiers;
        }
        if let Some(pointer) = cursor.position() {
            state.pointer = Some(pointer);
        }
        let released_elsewhere = state.dragging
            && matches!(
                event,
                Event::Window(iced::window::Event::RedrawRequested(_))
            )
            && state.press.is_some_and(|press| press.has_ended());
        if released_elsewhere || matches!(event, Event::Window(iced::window::Event::Unfocused)) {
            // A release outside the application, or one that an overlay
            // takes, may never reach this tree.
            // Preserve the selected text, but do not resume the old gesture
            // when the pointer returns to the window.
            state.dragging = false;
            state.link = None;
            state.next_scroll = None;
        }
        let press = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        );
        let motion = matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }));
        let release = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
        );
        let command = match event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            }) if state.focused
                && keyboard_owner::owns(state.identity)
                && modifiers.command()
                && !shell.is_event_captured() =>
            {
                crate::interaction::latin_key(key, *physical_key)
                    .filter(|key| matches!(key, 'c' | 'a'))
            }
            _ => None,
        };
        // The rest of what was selected before is asked for with the frame that
        // shows it. A pane about to be shown again is told of other events
        // first, and what it says to those goes nowhere.
        if (state.anchor.is_some() || state.pending.is_some())
            && matches!(
                event,
                Event::Window(iced::window::Event::RedrawRequested(_))
            )
        {
            self.request_catalog(shell);
        }
        let mut captured = false;
        let mut finished = false;
        let visible = layout.bounds().intersection(viewport).unwrap_or_default();
        if state
            .pointer
            .is_some_and(|point| edge_delta(point, visible) == 0.0)
        {
            state.next_scroll = None;
        }
        let mut autoscrolled = false;
        if let Event::Window(iced::window::Event::RedrawRequested(now)) = event
            && state.dragging
            && state.next_scroll.is_none_or(|next| *now >= next)
            && let Some(pointer) = state.pointer
        {
            let elapsed = state.next_scroll.map_or(0.016, |next| {
                now.saturating_duration_since(next - std::time::Duration::from_millis(16))
                    .as_secs_f32()
                    .min(0.05)
            });
            let delta = edge_delta(pointer, visible) * (elapsed / 0.016);
            if delta != 0.0 {
                let mut scroll = DragScroll {
                    delta,
                    visited: false,
                    changed: false,
                    bottom_id: self
                        .context
                        .as_ref()
                        .map(|(target, _)| card_control_id(target.card, "chat-transcript")),
                };
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut scroll,
                );
                autoscrolled = scroll.changed;
                state.next_scroll = Some(*now + std::time::Duration::from_millis(16));
            }
        }
        // Every press reaches this widget, wherever it lands. One the
        // transcript cannot take, as on a subagent's tab or another pane,
        // only clears its selection, which needs no catalog (#7496).
        let takes_press = cursor.is_over(layout.bounds())
            && cursor.is_over(*viewport)
            && !shell.is_event_captured();
        if press || (state.dragging && (motion || release)) || command.is_some() {
            let mut read = self.read(
                if state.dragging && !press {
                    clipped_pointer(cursor.position(), visible)
                } else {
                    cursor.position()
                },
                !press || takes_press,
            );
            read.host_clip = Some(visible);
            read.drag_pointer = (state.dragging && !press)
                .then(|| cursor.position())
                .flatten();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut read,
            );
            if press {
                let from_start = state.pending.take().is_some() && state.modifiers.shift();
                state.focused = takes_press && read.endpoint(true).is_some();
                state.dragging = state.focused;
                state.press = Some(Press::begin(mouse::Button::Left));
                if state.focused {
                    self.request_catalog(shell);
                    let block = read.endpoint(true).unwrap();
                    keyboard_owner::claim(state.identity);
                    let point = cursor.position().unwrap();
                    state.origin = Some(point);
                    state.moved = false;
                    state.next_scroll = None;
                    let click = mouse::Click::new_at(
                        point,
                        mouse::Button::Left,
                        state.click,
                        (self.click_clock)(),
                    );
                    state.click = Some(click);
                    // With Command or Ctrl held too, it opens the link it is on.
                    let opens_link = state.modifiers.command() && block.link.is_some();
                    if state.modifiers.shift()
                        && (state.anchor.is_some() || from_start)
                        && !opens_link
                    {
                        if from_start {
                            state.pending = Some(PendingSelection::FromStart);
                        }
                        state.unit = Unit::Character;
                        state.initial = None;
                        state.end = Some(Endpoint {
                            identity: block.identity,
                            byte: block.start + block.hit,
                        });
                        state.link = None;
                    } else {
                        self.start_over(state);
                        state.unit = match click.kind() {
                            mouse::click::Kind::Single => Unit::Character,
                            mouse::click::Kind::Double => Unit::Word,
                            mouse::click::Kind::Triple => Unit::Paragraph,
                        };
                        let range = block.hit_range(state.unit);
                        let start = Endpoint {
                            identity: block.identity,
                            byte: range.start,
                        };
                        let end = Endpoint {
                            identity: block.identity,
                            byte: range.end,
                        };
                        state.anchor = Some(start);
                        state.end = Some(end);
                        state.initial = Some((start, end));
                        state.link = matches!(state.unit, Unit::Character)
                            .then(|| block.link.clone())
                            .flatten();
                    }
                } else {
                    state.link = None;
                    state.anchor = None;
                    state.end = None;
                }
                captured = state.focused;
            } else if state.dragging {
                state.moved |= state
                    .origin
                    .zip(cursor.position())
                    .is_some_and(|(origin, pointer)| origin.distance(pointer) > 3.0);
                if let Some(block) = read.endpoint(false) {
                    state.extend(&read, block);
                }
                if release {
                    finished = true;
                    state.dragging = false;
                    state.next_scroll = None;
                    if !state.moved
                        && state.anchor == state.end
                        && let Some((target, link)) = state.link.take()
                        && read.endpoint(true).is_some_and(|block| {
                            // A worker reparse may republish the same URI in
                            // another allocation during this gesture. Compare
                            // destination bytes only at explicit activation.
                            block
                                .link
                                .as_ref()
                                .is_some_and(|(current_target, current)| {
                                    *current_target == target
                                        && (Arc::ptr_eq(current, &link)
                                            || current.as_ref() == link.as_ref())
                                })
                        })
                    {
                        shell.publish(action(Action::OpenSharedDocument(target, link)));
                    }
                }
                captured = true;
            } else if command == Some('a') {
                if let Some(catalog) = self.catalog.as_ref() {
                    state.use_catalog_endpoints(catalog);
                } else if self.request.is_some() {
                    state.anchor = None;
                    state.end = None;
                    state.pending = Some(PendingSelection::All);
                    self.request_catalog(shell);
                } else {
                    state.anchor = read.blocks.first().map(|block| Endpoint {
                        identity: block.identity,
                        byte: block.start,
                    });
                    state.end = read.blocks.last().map(|block| Endpoint {
                        identity: block.identity,
                        byte: block.start + block.plain.len(),
                    });
                }
                captured = state.pending.is_some() || state.anchor.is_some();
            }
            let (ranges, changed) = self.show_selection(
                state,
                &read,
                usize::MAX,
                &mut tree.children[0],
                layout,
                renderer,
            );
            let wanted = if command == Some('c') {
                Some(Purpose::Copy)
            } else {
                (finished && state.anchor != state.end).then_some(Purpose::Primary)
            };
            if let Some(purpose) = wanted {
                if let Some(request) = self.request {
                    if let Some((target, scope)) = &self.context
                        && let Some(bookmark) = &self.bookmark
                        && let Some(mut copy) = CopyRequest::of(
                            *bookmark.borrow(),
                            scope.as_deref().map(str::to_owned),
                            request.document,
                            purpose,
                        )
                    {
                        // All of a conversation still being read is whatever
                        // it holds by the time it has been.
                        copy.highlighted = ranges
                            .iter()
                            .filter(|_| state.pending.is_none())
                            .flat_map(|ranges| read.blocks.iter().zip(ranges.iter()))
                            .filter_map(|(block, range)| Highlighted::of(block, range))
                            .collect();
                        shell.publish(action(Action::SelectionRequested(*target, Some(copy))));
                        captured = true;
                    }
                } else if let Some(ranges) = &ranges {
                    let text = read.copy(ranges);
                    if !text.is_empty() {
                        let kind = if purpose == Purpose::Primary {
                            iced::advanced::clipboard::Kind::Primary
                        } else {
                            text_copy::invalidate();
                            iced::advanced::clipboard::Kind::Standard
                        };
                        clipboard.write(kind, text);
                        captured = true;
                    }
                }
            }
            if changed {
                shell.request_redraw();
            }
        }
        let wheel_animating = matches!(
            event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        ) && tree.state.downcast_ref::<State>().dragging
            && {
                struct Animating(bool);
                impl Operation for Animating {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        if !self.0 {
                            visit(self);
                        }
                    }
                    fn scrollable(
                        &mut self,
                        _: Option<&Id>,
                        _: Rectangle,
                        _: Rectangle,
                        _: Vector,
                        state: &mut dyn operation::Scrollable,
                    ) {
                        self.0 |= state.is_wheel_animating();
                    }
                }
                let mut check = Animating(false);
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut check,
                );
                check.0
            };
        let menu_opens = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right))
        );
        // Let changed prose invalidate its retained exchange through its own
        // shell before consuming the event at the transcript boundary.
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        // A menu of what is there itself has taken the release.
        if menu_opens && takes_press && !shell.is_event_captured() {
            self.select_for_menu(tree, layout, cursor, renderer, shell, visible);
        }
        if (autoscrolled
            || wheel_animating
            || matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })))
            && tree.state.downcast_ref::<State>().dragging
        {
            // Scrollables update their native offsets above. Hit-test again
            // in that coordinate space even when the pointer stayed still.
            let mut read = self.read(
                clipped_pointer(tree.state.downcast_ref::<State>().pointer, visible),
                true,
            );
            read.host_clip = Some(visible);
            read.drag_pointer = tree.state.downcast_ref::<State>().pointer;
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut read,
            );
            let state = tree.state.downcast_mut::<State>();
            if let Some(block) = read.endpoint(false) {
                state.extend(&read, block);
                state.moved = true;
            }
            let (_, changed) = self.show_selection(
                state,
                &read,
                usize::MAX,
                &mut tree.children[0],
                layout,
                renderer,
            );
            if changed {
                shell.invalidate_layout();
                shell.request_redraw();
            }
        }
        if captured {
            shell.capture_event();
        }
        let state = tree.state.downcast_ref::<State>();
        if state.dragging
            && state
                .pointer
                .is_some_and(|point| edge_delta(point, visible) != 0.0)
        {
            shell.request_redraw_at(state.next_scroll.unwrap_or_else(|| {
                iced::time::Instant::now() + std::time::Duration::from_millis(16)
            }));
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>> {
        // One opened under the drag would take the release that ends it.
        if tree.state.downcast_ref::<State>().dragging {
            return None;
        }
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod menu_tests;
#[cfg(test)]
pub(in crate::app) mod tests;
