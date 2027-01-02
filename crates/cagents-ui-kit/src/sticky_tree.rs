//! A scrollable file tree whose folder rows pin above their descendants.
//!
//! The same row widget is used for drawing and input, so a pinned folder keeps
//! its native button focus, accessibility and click target. Groups are nested
//! by directory depth and only the currently visible rows are mounted.

use std::{borrow::Cow, cell::Cell, collections::HashMap, ops::Range, rc::Rc};

use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::{
    Event, Length, Point, Rectangle, Size, Vector,
    advanced::{
        Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
        widget::{Id, Operation, Tree, operation, tree},
    },
    mouse,
};
use cosmic::widget;
use cosmic::{Element, Renderer, Theme};

use crate::interaction::{ListRowMarker, RowLookup, RowMark};

/// Widget-operation context around the parts of a group whose header pins
/// over its members, for bringing one of them into view.
#[derive(Clone, Copy, Debug)]
pub enum RevealInset {
    /// Around the members, with the header's height.
    Enter(f32),
    /// Around a header while it is pinned: it is in view wherever its list is
    /// scrolled.
    Pinned,
    Exit,
}

impl RevealInset {
    /// What to say around a part of `group` at `part`: its `header`, which is
    /// `height` tall, or its members.
    pub fn around(header: bool, height: f32, part: Rectangle, group: Rectangle) -> Option<Self> {
        if header {
            (part.y > group.y).then_some(Self::Pinned)
        } else {
            Some(Self::Enter(height))
        }
    }
}

#[derive(Clone, Default)]
pub struct Viewport(Rc<Cell<f32>>);

pub struct Row<'a, Message> {
    pub depth: usize,
    pub directory: bool,
    pub element: Element<'a, Message>,
}

/// Build nested groups from display-order rows. A folder is the header for
/// exactly its descendants. Callers bound the rows they pass where needed.
pub fn rows<'a, Message: 'a>(rows: Vec<Row<'a, Message>>, row_height: f32) -> Element<'a, Message> {
    struct Frame<'a, Message> {
        depth: usize,
        header: Element<'a, Message>,
        children: Vec<Element<'a, Message>>,
    }
    let position = Viewport::default();
    let mut root = Vec::new();
    let mut folders: Vec<Frame<'a, Message>> = Vec::new();
    let close = |folders: &mut Vec<Frame<'a, Message>>, root: &mut Vec<Element<'a, Message>>| {
        let frame = folders.pop().expect("open folder");
        let descendants = widget::column::with_children(frame.children).into();
        let group = group(
            frame.header,
            descendants,
            frame.depth,
            row_height,
            position.clone(),
        );
        if let Some(parent) = folders.last_mut() {
            parent.children.push(group);
        } else {
            root.push(group);
        }
    };
    for row in rows {
        while folders
            .last()
            .is_some_and(|folder| folder.depth >= row.depth)
        {
            close(&mut folders, &mut root);
        }
        if row.directory {
            folders.push(Frame {
                depth: row.depth,
                header: row.element,
                children: Vec::new(),
            });
        } else if let Some(folder) = folders.last_mut() {
            folder.children.push(row.element);
        } else {
            root.push(row.element);
        }
    }
    while !folders.is_empty() {
        close(&mut folders, &mut root);
    }
    viewport(widget::column::with_children(root).into(), position)
}

/// How far beyond the visible viewport, above and below, virtualized rows stay
/// mounted.
const CULLED_OVERSCAN: f32 = 480.0;
/// Viewport height assumed before the virtualized tree has observed a draw or
/// event.
const CULLED_FIRST_VIEWPORT: f32 = 1200.0;
/// Rows kept mounted on each side of the focused row so step navigation and
/// focus retention always find adjacent rows built.
const CULLED_FOCUS_NEIGHBOURS: usize = 2;

/// One row's lightweight metadata for [`TreeIndex::from_entries`].
#[derive(Clone, Copy, Debug)]
pub struct TreeEntry {
    pub key: u64,
    pub depth: usize,
    pub directory: bool,
}

/// Precomputed parent/end topology and stable row keys for a fixed-height
/// virtualized sticky tree.
///
/// Built once per snapshot (or on demand when directories are folded) so steady
/// `view()` rebuilds and `layout()` passes stay O(visible + depth) even on
/// tens of thousands of rows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeIndex {
    keys: Vec<u64>,
    depths: Vec<u16>,
    /// Enclosing directory index, or `u32::MAX` for top-level rows.
    parents: Vec<u32>,
    /// For directory rows, exclusive index of the last descendant; `0` for files.
    group_ends: Vec<u32>,
    has_directories: bool,
}

impl TreeIndex {
    /// Builds a flat index (no sticky folders) from stable row keys.
    pub fn flat(keys: Vec<u64>) -> Self {
        Self {
            keys,
            depths: Vec::new(),
            parents: Vec::new(),
            group_ends: Vec::new(),
            has_directories: false,
        }
    }

    /// Builds a tree index from pre-order `(key, depth, directory)` entries in
    /// one O(N) stack pass.
    pub fn from_entries(entries: impl IntoIterator<Item = TreeEntry>) -> Self {
        let iter = entries.into_iter();
        let hint = iter.size_hint().0;
        let mut keys = Vec::with_capacity(hint);
        let mut depths = Vec::with_capacity(hint);
        let mut parents = Vec::with_capacity(hint);
        let mut group_ends = Vec::with_capacity(hint);
        let mut has_directories = false;
        let mut open: Vec<(usize, usize)> = Vec::new();
        for (index, entry) in iter.enumerate() {
            while let Some(&(folder_idx, folder_depth)) = open.last() {
                if folder_depth >= entry.depth {
                    group_ends[folder_idx] = index as u32;
                    open.pop();
                } else {
                    break;
                }
            }
            let parent = open.last().map_or(u32::MAX, |&(idx, _)| idx as u32);
            keys.push(entry.key);
            depths.push(u16::try_from(entry.depth).unwrap_or(u16::MAX));
            parents.push(parent);
            group_ends.push(0);
            if entry.directory {
                has_directories = true;
                open.push((index, entry.depth));
            }
        }
        let n = keys.len();
        for (folder_idx, _) in open {
            group_ends[folder_idx] = n as u32;
        }
        if !has_directories {
            return Self::flat(keys);
        }
        Self {
            keys,
            depths,
            parents,
            group_ends,
            has_directories: true,
        }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn key(&self, index: usize) -> Option<u64> {
        self.keys.get(index).copied()
    }

    fn position_of(&self, key: u64) -> Option<usize> {
        self.keys.iter().position(|candidate| *candidate == key)
    }

    fn depth(&self, index: usize) -> usize {
        self.depths.get(index).copied().map_or(0, usize::from)
    }

    fn parent(&self, index: usize) -> Option<usize> {
        let parent = *self.parents.get(index)?;
        (parent != u32::MAX).then_some(parent as usize)
    }

    fn is_directory(&self, index: usize) -> bool {
        self.group_ends.get(index).copied().unwrap_or(0) != 0
    }

    /// Active pinned ancestor folder headers at `view_top` (pixels below the
    /// top of this widget), ordered shallowest (`depth = 0`) to deepest.
    /// Returns `(row_index, pinned_local_y)`.
    fn pinned_ancestors(&self, view_top: f32, row_height: f32) -> Vec<(usize, f32)> {
        if !self.has_directories || self.keys.is_empty() || view_top <= 0.0 || row_height <= 0.0 {
            return Vec::new();
        }
        let total = self.keys.len() as f32 * row_height;
        if view_top >= total {
            return Vec::new();
        }
        let mut pinned = Vec::new();
        let mut clip_top = view_top;
        let mut depth = 0usize;
        loop {
            let probe_row = (clip_top / row_height).floor() as usize;
            if probe_row >= self.keys.len() {
                break;
            }
            let mut cur = Some(probe_row);
            let mut found = None;
            while let Some(idx) = cur {
                let idx_depth = self.depth(idx);
                if self.is_directory(idx) && idx_depth == depth {
                    found = Some(idx);
                    break;
                }
                if idx_depth < depth {
                    break;
                }
                cur = self.parent(idx);
            }
            let Some(folder) = found else {
                break;
            };
            let group_top = folder as f32 * row_height;
            let group_bottom = self.group_ends[folder] as f32 * row_height;
            if group_bottom <= group_top + row_height {
                break;
            }
            let target = view_top + depth as f32 * row_height;
            let pinned_y = target.max(group_top).min(group_bottom - row_height);
            if pinned_y <= group_top || pinned_y + row_height <= clip_top {
                break;
            }
            pinned.push((folder, pinned_y));
            clip_top = clip_top.max(pinned_y + row_height);
            depth += 1;
        }
        pinned
    }
}

/// Custom operation probe and stand-in marker emitter for virtualized trees
/// whose rows are targeted by a custom marker (such as `FileRowMarker`)
/// rather than [`RowMark`].
pub struct CustomTarget<'a> {
    /// Probes `operation` and returns the target row index if `operation` is
    /// searching for a specific row in this tree.
    pub find: Box<dyn Fn(&mut dyn Operation) -> Option<usize> + 'a>,
    /// Emits a custom stand-in marker before an unmounted row's focusable.
    pub enter: Box<dyn Fn(usize, Rectangle, &mut dyn Operation) + 'a>,
    /// Emits a custom stand-in marker after an unmounted row's focusable.
    pub exit: Box<dyn Fn(usize, Rectangle, &mut dyn Operation) + 'a>,
}

/// Reference to a [`TreeIndex`]: borrowed, owned, or shared via [`Arc`].
pub enum TreeIndexRef<'a> {
    Borrowed(&'a TreeIndex),
    Owned(TreeIndex),
    Shared(std::sync::Arc<TreeIndex>),
}

impl std::ops::Deref for TreeIndexRef<'_> {
    type Target = TreeIndex;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(index) => index,
            Self::Owned(index) => index,
            Self::Shared(index) => index,
        }
    }
}

impl<'a> From<Cow<'a, TreeIndex>> for TreeIndexRef<'a> {
    fn from(index: Cow<'a, TreeIndex>) -> Self {
        match index {
            Cow::Borrowed(index) => Self::Borrowed(index),
            Cow::Owned(index) => Self::Owned(index),
        }
    }
}

impl<'a> From<&'a TreeIndex> for TreeIndexRef<'a> {
    fn from(index: &'a TreeIndex) -> Self {
        Self::Borrowed(index)
    }
}

impl From<TreeIndex> for TreeIndexRef<'_> {
    fn from(index: TreeIndex) -> Self {
        Self::Owned(index)
    }
}

impl From<std::sync::Arc<TreeIndex>> for TreeIndexRef<'_> {
    fn from(index: std::sync::Arc<TreeIndex>) -> Self {
        Self::Shared(index)
    }
}

/// Virtualized fixed-height sticky tree.
///
/// Builds and lays out only the rows within an overscan of the visible
/// viewport, any pinned ancestor folder headers, the focused row with its
/// immediate neighbours, and any row awaited by a focus operation.
pub fn culled_rows<'a, Message: 'a>(
    index: impl Into<TreeIndexRef<'a>>,
    row_height: f32,
    mark: Option<impl Fn(usize) -> RowMark + 'a>,
    build: impl Fn(usize) -> Element<'a, Message> + 'a,
) -> Element<'a, Message> {
    Element::new(CulledTree {
        index: index.into(),
        row_height,
        mark: mark.map(|f| Box::new(f) as Box<dyn Fn(usize) -> RowMark + 'a>),
        custom_target: None,
        build: Box::new(build),
        mounted: Vec::new(),
    })
}

/// Virtualized fixed-height sticky tree with a [`CustomTarget`] stand-in hook
/// for operations that identify rows with a custom marker.
pub fn culled_rows_with_custom_target<'a, Message: 'a>(
    index: impl Into<TreeIndexRef<'a>>,
    row_height: f32,
    custom_target: CustomTarget<'a>,
    build: impl Fn(usize) -> Element<'a, Message> + 'a,
) -> Element<'a, Message> {
    Element::new(CulledTree {
        index: index.into(),
        row_height,
        mark: None,
        custom_target: Some(custom_target),
        build: Box::new(build),
        mounted: Vec::new(),
    })
}

struct CulledTree<'a, Message> {
    index: TreeIndexRef<'a>,
    row_height: f32,
    mark: Option<Box<dyn Fn(usize) -> RowMark + 'a>>,
    custom_target: Option<CustomTarget<'a>>,
    build: Box<dyn Fn(usize) -> Element<'a, Message> + 'a>,
    mounted: Vec<(usize, Element<'a, Message>)>,
}

#[derive(Default)]
struct CulledState {
    /// Keys of `tree.children`, in mounted order.
    mounted: Vec<u64>,
    /// Row indices of `tree.children`, in mounted order (strictly ascending).
    mounted_indices: Vec<usize>,
    /// Own layout nodes for mounted directory rows, so they can be drawn and
    /// hit-tested at either their natural or pinned position.
    directory_nodes: Vec<(usize, layout::Node)>,
    /// Span of local y coordinates covered by the contiguous mounted run.
    covered: Range<f32>,
    /// Last observed `(view_top, view_height)` relative to this widget's top.
    viewport: Cell<Option<(f32, f32)>>,
    /// Currently focused `(row_index, key)`, if any row inside this tree holds
    /// keyboard focus.
    focused: Option<(usize, u64)>,
    /// Row given focus while unmounted; next layout mounts it and transfers
    /// native focus to its button.
    awaited: Option<(usize, u64)>,
    /// `focused` as of the last layout.
    laid_out_focus: Option<(usize, u64)>,
}

impl CulledState {
    fn directory_node(&self, row_idx: usize) -> Option<&layout::Node> {
        self.directory_nodes
            .binary_search_by_key(&row_idx, |(idx, _)| *idx)
            .ok()
            .map(|pos| &self.directory_nodes[pos].1)
    }

    fn has_mounted_index(&self, row_idx: usize) -> bool {
        self.mounted_indices.binary_search(&row_idx).is_ok()
    }
}

/// Stand-in focusable for an unmounted row during widget operations.
struct StandIn<'a> {
    index: usize,
    key: u64,
    awaited: &'a mut Option<(usize, u64)>,
}

impl operation::Focusable for StandIn<'_> {
    fn is_focused(&self) -> bool {
        self.awaited.is_some_and(|(_, key)| key == self.key)
    }

    fn focus(&mut self) {
        *self.awaited = Some((self.index, self.key));
    }

    fn unfocus(&mut self) {
        if self.is_focused() {
            *self.awaited = None;
        }
    }
}

/// Detects whether any widget inside a mounted row currently holds focus.
#[derive(Default)]
struct HasFocus(bool);

impl Operation for HasFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.0 {
            operate(self);
        }
    }

    fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn operation::Focusable) {
        if state.is_focused() {
            self.0 = true;
        }
    }
}

/// Focuses the first focusable control inside a newly mounted awaited row.
#[derive(Default)]
struct FocusFirst(bool);

impl Operation for FocusFirst {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.0 {
            operate(self);
        }
    }

    fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn operation::Focusable) {
        if !self.0 {
            state.focus();
            self.0 = true;
        }
    }
}

fn culled_mounted_pos<Message>(
    mounted: &[(usize, Element<'_, Message>)],
    row_idx: usize,
) -> Option<usize> {
    mounted.binary_search_by_key(&row_idx, |(idx, _)| *idx).ok()
}

fn culled_child_layout<'b>(
    state: &'b CulledState,
    layout: Layout<'b>,
    natural: Layout<'b>,
    row_height: f32,
    row_idx: usize,
    pinned_y: Option<f32>,
) -> Layout<'b> {
    let offset = layout.virtual_offset();
    if let Some(dir_node) = state.directory_node(row_idx) {
        let bounds = layout.bounds();
        let y = pinned_y.unwrap_or(row_idx as f32 * row_height);
        Layout::with_offset(Vector::new(bounds.x, bounds.y + y), dir_node)
            .with_virtual_offset(offset)
    } else {
        natural.with_virtual_offset(offset)
    }
}

fn culled_row_bounds(bounds: Rectangle, row_height: f32, row_idx: usize) -> Rectangle {
    Rectangle {
        x: bounds.x,
        y: bounds.y + row_idx as f32 * row_height,
        width: bounds.width,
        height: row_height,
    }
}

impl<Message> CulledTree<'_, Message> {
    fn window(&self, state: &CulledState) -> (Range<usize>, Vec<usize>) {
        let n = self.index.len();
        if n == 0 || self.row_height <= 0.0 {
            return (0..0, Vec::new());
        }
        let (view_top, view_height) = state.viewport.get().unwrap_or((0.0, CULLED_FIRST_VIEWPORT));
        let start_y = (view_top - CULLED_OVERSCAN).max(0.0);
        let end_y = (view_top + view_height + CULLED_OVERSCAN).max(0.0);
        let first = ((start_y / self.row_height).floor() as usize).min(n);
        let last = ((end_y / self.row_height).ceil() as usize)
            .min(n)
            .max(first);
        let mut rows: Vec<usize> = (first..last).collect();
        for (folder_idx, _) in self.index.pinned_ancestors(view_top, self.row_height) {
            rows.push(folder_idx);
        }
        if let Some((hint, key)) = state.focused {
            let at = if self.index.key(hint) == Some(key) {
                Some(hint)
            } else {
                self.index.position_of(key)
            };
            // If the focused row just left (e.g. was staged), keep its former
            // neighbours mounted for this layout so `RetainRowFocus` can hand
            // focus to its successor even while scrolled away.
            let center = at.unwrap_or_else(|| hint.min(n - 1));
            rows.extend(
                center.saturating_sub(CULLED_FOCUS_NEIGHBOURS)
                    ..(center + CULLED_FOCUS_NEIGHBOURS + 1).min(n),
            );
        }
        if let Some((hint, key)) = state.awaited {
            let at = if self.index.key(hint) == Some(key) {
                Some(hint)
            } else {
                self.index.position_of(key)
            };
            if let Some(at) = at {
                rows.extend(
                    at.saturating_sub(CULLED_FOCUS_NEIGHBOURS)
                        ..(at + CULLED_FOCUS_NEIGHBOURS + 1).min(n),
                );
            }
        }
        rows.sort_unstable();
        rows.dedup();
        (first..last, rows)
    }

    fn pinned_clips(
        &self,
        bounds: Rectangle,
        viewport: &Rectangle,
        pinned: &[(usize, f32)],
    ) -> (Vec<Rectangle>, Rectangle) {
        let mut below = *viewport;
        let mut clips = Vec::with_capacity(pinned.len());
        for &(_, pinned_y) in pinned {
            clips.push(below);
            let header = Rectangle {
                x: bounds.x,
                y: bounds.y + pinned_y,
                width: bounds.width,
                height: self.row_height,
            };
            below = descendants_viewport(below, header);
        }
        (clips, below)
    }
}

impl<Message> Widget<Message, Theme, Renderer> for CulledTree<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<CulledState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(CulledState::default())
    }

    fn children(&self) -> Vec<Tree> {
        Vec::new()
    }

    fn diff(&mut self, _tree: &mut Tree) {
        self.mounted.clear();
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let width = limits.max().width;
        let n = self.index.len();
        let state = tree.state.downcast_mut::<CulledState>();
        if n == 0 {
            self.mounted.clear();
            tree.children.clear();
            state.mounted.clear();
            state.mounted_indices.clear();
            state.directory_nodes.clear();
            state.covered = f32::NEG_INFINITY..f32::INFINITY;
            state.laid_out_focus = state.focused;
            state.awaited = None;
            return layout::Node::new(limits.resolve(
                Length::Fill,
                Length::Shrink,
                Size::new(width, 0.0),
            ));
        }

        let (run, rows) = self.window(state);
        let mut retained: HashMap<u64, Tree> = std::mem::take(&mut state.mounted)
            .into_iter()
            .zip(std::mem::take(&mut tree.children))
            .collect();
        let mut built: HashMap<usize, Element<'_, Message>> =
            std::mem::take(&mut self.mounted).into_iter().collect();

        for &index in &rows {
            let key = self.index.keys[index];
            let child = retained.remove(&key);
            let (row, child) = match (built.remove(&index), child) {
                (Some(row), Some(child)) => (row, child),
                (_, child) => {
                    let mut row = (self.build)(index);
                    let mut child = child.unwrap_or_else(|| Tree::new(row.as_widget()));
                    child.diff(row.as_widget_mut());
                    (row, child)
                }
            };
            self.mounted.push((index, row));
            tree.children.push(child);
        }
        drop((retained, built));

        let row_limits = layout::Limits::new(
            Size::new(width, 0.0),
            Size::new(width, self.row_height.max(1.0)),
        );
        let mut nodes: Vec<layout::Node> = self
            .mounted
            .iter_mut()
            .zip(&mut tree.children)
            .map(|((_, row), child)| row.as_widget_mut().layout(child, renderer, &row_limits))
            .collect();

        let state = tree.state.downcast_mut::<CulledState>();
        state.mounted = rows.iter().map(|&idx| self.index.keys[idx]).collect();
        state.mounted_indices = rows.clone();
        state.laid_out_focus = state.focused;

        // Transfer native focus from a stand-in to the newly mounted button.
        if let Some((_, awaited_key)) = state.awaited.take()
            && let Some(at) = state.mounted.iter().position(|&key| key == awaited_key)
        {
            let mut focus = FocusFirst::default();
            self.mounted[at].1.as_widget_mut().operate(
                &mut tree.children[at],
                Layout::new(&nodes[at]),
                renderer,
                &mut focus,
            );
            state.focused = focus.0.then_some((rows[at], awaited_key));
            state.laid_out_focus = state.focused;
        }

        state.directory_nodes.clear();
        let mut children = Vec::with_capacity(nodes.len());
        for (&index, node) in rows.iter().zip(nodes.drain(..)) {
            let y = index as f32 * self.row_height;
            if self.index.is_directory(index) {
                let size = node.size();
                state.directory_nodes.push((index, node));
                children.push(layout::Node::new(size).move_to((0.0, y)));
            } else {
                children.push(node.move_to((0.0, y)));
            }
        }

        state.covered = if run.start == 0 {
            f32::NEG_INFINITY
        } else {
            run.start as f32 * self.row_height
        }..if run.end == n {
            f32::INFINITY
        } else {
            run.end as f32 * self.row_height
        };

        let total = n as f32 * self.row_height;
        layout::Node::with_children(
            limits.resolve(Length::Fill, Length::Shrink, Size::new(width, total)),
            children,
        )
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let view_top = viewport.y - bounds.y;
        let pinned = self.index.pinned_ancestors(view_top, self.row_height);
        let (clips, below) = self.pinned_clips(bounds, viewport, &pinned);
        let naturals: Vec<Layout<'_>> = layout.children().collect();

        // Update non-pinned descendants first with a cursor clipped below all
        // pinned headers (so clicks on a pinned header still clear focus/hover
        // on descendants without activating them), matching `StickyTree::Group`.
        {
            let row_height = self.row_height;
            let state = tree.state.downcast_ref::<CulledState>();
            let tree_children = &mut tree.children;
            let desc_cursor = if cursor.is_over(below) {
                cursor
            } else {
                mouse::Cursor::Unavailable
            };
            for (pos, ((row_idx, row), child_tree)) in self
                .mounted
                .iter_mut()
                .zip(tree_children.iter_mut())
                .enumerate()
            {
                if pinned.iter().any(|&(idx, _)| idx == *row_idx) {
                    continue;
                }
                let child_layout =
                    culled_child_layout(state, layout, naturals[pos], row_height, *row_idx, None);
                row.as_widget_mut().update(
                    child_tree,
                    event,
                    child_layout,
                    desc_cursor,
                    renderer,
                    clipboard,
                    shell,
                    &below,
                );
            }

            // Update pinned headers deepest-to-shallowest so shallower headers
            // win over deeper ones sliding beneath them, matching nested groups.
            for (pos, &(folder_idx, pinned_y)) in pinned.iter().enumerate().rev() {
                let Some(mounted_pos) = culled_mounted_pos(&self.mounted, folder_idx) else {
                    continue;
                };
                let clip = &clips[pos];
                let child_cursor = if cursor.is_over(*clip) {
                    cursor
                } else {
                    mouse::Cursor::Unavailable
                };
                let child_layout = culled_child_layout(
                    state,
                    layout,
                    naturals[mounted_pos],
                    row_height,
                    folder_idx,
                    Some(pinned_y),
                );
                self.mounted[mounted_pos].1.as_widget_mut().update(
                    &mut tree_children[mounted_pos],
                    event,
                    child_layout,
                    child_cursor,
                    renderer,
                    clipboard,
                    shell,
                    clip,
                );
            }
        }

        let state = tree.state.downcast_ref::<CulledState>();
        state.viewport.set(Some((view_top, viewport.height)));
        let needs_start = (view_top - CULLED_OVERSCAN / 2.0).max(0.0);
        let needs_end = (view_top + viewport.height + CULLED_OVERSCAN / 2.0).min(bounds.height);
        let outrun = needs_start < needs_end
            && (needs_start < state.covered.start || needs_end > state.covered.end);
        let missing_pinned = pinned
            .iter()
            .any(|&(folder_idx, _)| !state.has_mounted_index(folder_idx));
        if outrun
            || missing_pinned
            || state.focused != state.laid_out_focus
            || state.awaited.is_some()
        {
            shell.invalidate_layout();
            shell.request_redraw();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let bounds = layout.bounds();
        if !bounds.intersects(viewport) {
            return mouse::Interaction::None;
        }
        let view_top = viewport.y - bounds.y;
        let pinned = self.index.pinned_ancestors(view_top, self.row_height);
        let (clips, below) = self.pinned_clips(bounds, viewport, &pinned);
        let naturals: Vec<Layout<'_>> = layout.children().collect();
        let state = tree.state.downcast_ref::<CulledState>();

        for (pos, &(folder_idx, pinned_y)) in pinned.iter().enumerate() {
            let Some(mounted_pos) = culled_mounted_pos(&self.mounted, folder_idx) else {
                continue;
            };
            let clip = &clips[pos];
            let header_bounds = Rectangle {
                x: bounds.x,
                y: bounds.y + pinned_y,
                width: bounds.width,
                height: self.row_height,
            };
            if cursor.is_over(*clip) && cursor.is_over(header_bounds) {
                let child_layout = culled_child_layout(
                    state,
                    layout,
                    naturals[mounted_pos],
                    self.row_height,
                    folder_idx,
                    Some(pinned_y),
                );
                return self.mounted[mounted_pos].1.as_widget().mouse_interaction(
                    &tree.children[mounted_pos],
                    child_layout,
                    cursor,
                    clip,
                    renderer,
                );
            }
        }

        if !cursor.is_over(below) {
            return mouse::Interaction::None;
        }
        for (pos, ((row_idx, row), child_tree)) in
            self.mounted.iter().zip(&tree.children).enumerate()
        {
            if pinned.iter().any(|&(idx, _)| idx == *row_idx) {
                continue;
            }
            let child_layout = culled_child_layout(
                state,
                layout,
                naturals[pos],
                self.row_height,
                *row_idx,
                None,
            );
            if !child_layout.bounds().intersects(&below) {
                continue;
            }
            let interaction = row.as_widget().mouse_interaction(
                child_tree,
                child_layout,
                cursor,
                &below,
                renderer,
            );
            if interaction != mouse::Interaction::None {
                return interaction;
            }
        }
        mouse::Interaction::None
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let view_top = viewport.y - bounds.y;
        let state = tree.state.downcast_ref::<CulledState>();
        state.viewport.set(Some((view_top, viewport.height)));
        let pinned = self.index.pinned_ancestors(view_top, self.row_height);
        let (clips, below) = self.pinned_clips(bounds, viewport, &pinned);
        let naturals: Vec<Layout<'_>> = layout.children().collect();

        if below.height > 0.0 {
            let draw_rows = |renderer: &mut Renderer, desc_cursor, desc_viewport: &Rectangle| {
                for (pos, ((row_idx, row), child_tree)) in
                    self.mounted.iter().zip(&tree.children).enumerate()
                {
                    if pinned.iter().any(|&(idx, _)| idx == *row_idx) {
                        continue;
                    }
                    let child_layout = culled_child_layout(
                        state,
                        layout,
                        naturals[pos],
                        self.row_height,
                        *row_idx,
                        None,
                    );
                    if child_layout.bounds().intersects(desc_viewport) {
                        row.as_widget().draw(
                            child_tree,
                            renderer,
                            theme,
                            style,
                            child_layout,
                            desc_cursor,
                            desc_viewport,
                        );
                    }
                }
            };
            if pinned.is_empty() {
                draw_rows(renderer, cursor, viewport);
            } else {
                let desc_cursor = if cursor.is_over(below) {
                    cursor
                } else {
                    mouse::Cursor::Unavailable
                };
                renderer.with_layer(below, |renderer| {
                    draw_rows(renderer, desc_cursor, &below);
                });
            }
        }

        // Draw pinned headers deepest-first so shallower parent folders always
        // paint over child folders sliding beneath them.
        for (pos, &(folder_idx, pinned_y)) in pinned.iter().enumerate().rev() {
            let Some(mounted_pos) = culled_mounted_pos(&self.mounted, folder_idx) else {
                continue;
            };
            let parent_clip = &clips[pos];
            let child_layout = culled_child_layout(
                state,
                layout,
                naturals[mounted_pos],
                self.row_height,
                folder_idx,
                Some(pinned_y),
            );
            let header_bounds = child_layout.bounds();
            if let Some(clip) = crate::ui_controls::ring_clip(header_bounds, parent_clip) {
                let header_cursor = if cursor.is_over(*parent_clip) {
                    cursor
                } else {
                    mouse::Cursor::Unavailable
                };
                renderer.with_layer(clip, |renderer| {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: header_bounds,
                            ..Default::default()
                        },
                        theme.current_container().base,
                    );
                    self.mounted[mounted_pos].1.as_widget().draw(
                        &tree.children[mounted_pos],
                        renderer,
                        theme,
                        style,
                        child_layout,
                        header_cursor,
                        parent_clip,
                    );
                });
            }
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        let mut lookup = RowLookup::default();
        operation.custom(None, bounds, &mut lookup);

        let view_top = tree
            .state
            .downcast_ref::<CulledState>()
            .viewport
            .get()
            .map_or(0.0, |(top, _)| top);
        let pinned = self.index.pinned_ancestors(view_top, self.row_height);
        let naturals: Vec<Layout<'_>> = layout.children().collect();
        let n = self.index.len();

        // Find any unmounted rows this specific operation cares about (usually
        // empty on routine redraws).
        let mut stand_ins: Vec<usize> = Vec::new();
        if !lookup.list_step {
            if !lookup.wanted.is_empty()
                && let Some(mark_fn) = &self.mark
            {
                let state = tree.state.downcast_ref::<CulledState>();
                // Match the highest-priority mark in `lookup.wanted` that isn't
                // already mounted.
                let mut best: Option<(usize, usize)> = None;
                for idx in 0..n {
                    if state.has_mounted_index(idx) {
                        continue;
                    }
                    let row_mark = mark_fn(idx);
                    if let Some(priority) =
                        lookup.wanted.iter().position(|wanted| *wanted == row_mark)
                        && best.is_none_or(|(best_priority, _)| priority < best_priority)
                    {
                        best = Some((priority, idx));
                        if priority == 0 {
                            break;
                        }
                    }
                }
                if let Some((_, idx)) = best {
                    stand_ins.push(idx);
                }
            }
            if let Some(custom) = &self.custom_target
                && let Some(idx) = (custom.find)(operation)
                && idx < n
            {
                let state = tree.state.downcast_ref::<CulledState>();
                if !state.has_mounted_index(idx) && !stand_ins.contains(&idx) {
                    stand_ins.push(idx);
                }
            }
            let state = tree.state.downcast_ref::<CulledState>();
            if let Some((hint, key)) = state.awaited {
                let at = if self.index.key(hint) == Some(key) {
                    Some(hint)
                } else {
                    self.index.position_of(key)
                };
                if let Some(idx) = at
                    && !state.has_mounted_index(idx)
                    && !stand_ins.contains(&idx)
                {
                    stand_ins.push(idx);
                }
            }
            stand_ins.sort_unstable();
        }

        let mut visited = false;
        let mut mounted_focused: Option<(usize, u64)> = None;
        let mut awaited = tree.state.downcast_ref::<CulledState>().awaited;

        let index = &self.index;
        let row_height = self.row_height;
        let mark = &self.mark;
        let custom_target = &self.custom_target;
        let mounted = &mut self.mounted;

        let emit_stand_in = |idx: usize,
                             list_step: bool,
                             awaited: &mut Option<(usize, u64)>,
                             operation: &mut dyn Operation| {
            let row_bounds = culled_row_bounds(bounds, row_height, idx);
            let depth = if index.has_directories {
                index.depth(idx)
            } else {
                0
            };
            if depth > 0 {
                operation.custom(
                    None,
                    bounds,
                    &mut RevealInset::Enter(depth as f32 * row_height),
                );
            }
            if !list_step && let Some(custom) = custom_target {
                (custom.enter)(idx, row_bounds, operation);
                let mut stand_in = StandIn {
                    index: idx,
                    key: index.keys[idx],
                    awaited,
                };
                operation.focusable(None, row_bounds, &mut stand_in);
                (custom.exit)(idx, row_bounds, operation);
            } else {
                if list_step {
                    operation.custom(
                        None,
                        row_bounds - layout.virtual_offset(),
                        &mut ListRowMarker { entry: false },
                    );
                } else if let Some(mark_fn) = mark {
                    let mut mark = mark_fn(idx);
                    operation.custom(None, row_bounds, &mut mark);
                }
                let mut stand_in = StandIn {
                    index: idx,
                    key: index.keys[idx],
                    awaited,
                };
                operation.focusable(None, row_bounds, &mut stand_in);
            }
            if depth > 0 {
                operation.custom(None, bounds, &mut RevealInset::Exit);
            }
        };

        operation.container(None, bounds);
        {
            let state = tree.state.downcast_ref::<CulledState>();
            let tree_children = &mut tree.children;
            operation.traverse(&mut |operation| {
                visited = true;
                let mut operate_mounted = |pos: usize, operation: &mut dyn Operation| {
                    let (row_idx, row) = &mut mounted[pos];
                    let row_idx = *row_idx;
                    let pinned_y = pinned
                        .iter()
                        .find_map(|&(idx, y)| (idx == row_idx).then_some(y));
                    let child_layout = culled_child_layout(
                        state,
                        layout,
                        naturals[pos],
                        row_height,
                        row_idx,
                        pinned_y,
                    );
                    let mut inset = if pinned_y.is_some() {
                        Some(RevealInset::Pinned)
                    } else if index.has_directories && index.depth(row_idx) > 0 {
                        Some(RevealInset::Enter(index.depth(row_idx) as f32 * row_height))
                    } else {
                        None
                    };
                    if let Some(inset) = &mut inset {
                        operation.custom(None, bounds, inset);
                    }
                    row.as_widget_mut().operate(
                        &mut tree_children[pos],
                        child_layout,
                        renderer,
                        operation,
                    );
                    let mut probe = HasFocus::default();
                    row.as_widget_mut().operate(
                        &mut tree_children[pos],
                        child_layout,
                        renderer,
                        &mut probe,
                    );
                    if probe.0 {
                        mounted_focused = Some((row_idx, index.keys[row_idx]));
                    }
                    if inset.is_some() {
                        operation.custom(None, bounds, &mut RevealInset::Exit);
                    }
                };

                if lookup.list_step {
                    let mut mounted_pos = 0usize;
                    for idx in 0..n {
                        if mounted_pos < state.mounted_indices.len()
                            && state.mounted_indices[mounted_pos] == idx
                        {
                            operate_mounted(mounted_pos, operation);
                            mounted_pos += 1;
                        } else {
                            emit_stand_in(idx, true, &mut awaited, operation);
                        }
                    }
                } else {
                    let mut stand_in_pos = 0usize;
                    for (pos, &row_idx) in state.mounted_indices.iter().enumerate() {
                        while stand_in_pos < stand_ins.len() && stand_ins[stand_in_pos] < row_idx {
                            emit_stand_in(stand_ins[stand_in_pos], false, &mut awaited, operation);
                            stand_in_pos += 1;
                        }
                        operate_mounted(pos, operation);
                    }
                    while stand_in_pos < stand_ins.len() {
                        emit_stand_in(stand_ins[stand_in_pos], false, &mut awaited, operation);
                        stand_in_pos += 1;
                    }
                }
            });
        }

        if visited {
            let state = tree.state.downcast_mut::<CulledState>();
            state.awaited = awaited;
            state.focused = mounted_focused.or(awaited);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let bounds = layout.bounds();
        let view_top = viewport.y - translation.y - bounds.y;
        let pinned = self.index.pinned_ancestors(view_top, self.row_height);
        let naturals: Vec<Layout<'b>> = layout.children().collect();
        let row_height = self.row_height;
        let state = tree.state.downcast_ref::<CulledState>();
        let tree_children = &mut tree.children;
        let overlays: Vec<_> = self
            .mounted
            .iter_mut()
            .zip(tree_children.iter_mut())
            .enumerate()
            .filter_map(|(pos, ((row_idx, row), child_tree))| {
                let pinned_y = pinned
                    .iter()
                    .find_map(|&(idx, y)| (idx == *row_idx).then_some(y));
                let child_layout = culled_child_layout(
                    state,
                    layout,
                    naturals[pos],
                    row_height,
                    *row_idx,
                    pinned_y,
                );
                row.as_widget_mut().overlay(
                    child_tree,
                    child_layout,
                    renderer,
                    viewport,
                    translation,
                )
            })
            .collect();
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let scrolled = layout.virtual_offset();
        let unshifted = layout.with_virtual_offset(Vector::ZERO);
        let state = tree.state.downcast_ref::<CulledState>();
        let view_top = state.viewport.get().map_or(0.0, |(top, _)| top);
        let pinned = self.index.pinned_ancestors(view_top, self.row_height);
        let naturals: Vec<Layout<'_>> = unshifted.children().collect();
        let mut accessible = iced_accessibility::A11yTree::join(
            self.mounted.iter().zip(&tree.children).enumerate().map(
                |(pos, ((row_idx, row), child_tree))| {
                    let pinned_y = pinned
                        .iter()
                        .find_map(|&(idx, y)| (idx == *row_idx).then_some(y));
                    let child_layout = culled_child_layout(
                        state,
                        unshifted,
                        naturals[pos],
                        self.row_height,
                        *row_idx,
                        pinned_y,
                    );
                    row.as_widget().a11y_nodes(child_layout, child_tree, cursor)
                },
            ),
        );
        crate::ui_controls::accessible_bounds::place(&mut accessible, scrolled, None);
        accessible
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        let state = tree.state.downcast_ref::<CulledState>();
        let naturals: Vec<Layout<'_>> = layout.children().collect();
        for (pos, ((row_idx, row), child_tree)) in
            self.mounted.iter().zip(&tree.children).enumerate()
        {
            let child_layout = culled_child_layout(
                state,
                layout,
                naturals[pos],
                self.row_height,
                *row_idx,
                None,
            );
            row.as_widget()
                .drag_destinations(child_tree, child_layout, renderer, destinations);
        }
    }
}

pub fn viewport<'a, Message: 'a>(
    child: Element<'a, Message>,
    position: Viewport,
) -> Element<'a, Message> {
    Element::new(StickyTree {
        children: vec![child],
        kind: Kind::Viewport(position),
    })
}

pub fn group<'a, Message: 'a>(
    header: Element<'a, Message>,
    descendants: Element<'a, Message>,
    depth: usize,
    header_height: f32,
    position: Viewport,
) -> Element<'a, Message> {
    Element::new(StickyTree {
        children: vec![header, descendants],
        kind: Kind::Group {
            position,
            offset: depth as f32 * header_height,
        },
    })
}

enum Kind {
    Viewport(Viewport),
    Group { position: Viewport, offset: f32 },
}

#[derive(Default)]
struct State {
    header: Option<layout::Node>,
    /// Where the visible area's top is in a list that isn't scrolled, as it
    /// last was in an event or a frame. An operation is told only how far the
    /// list is scrolled.
    top: Cell<Option<f32>>,
}

struct StickyTree<'a, Message> {
    children: Vec<Element<'a, Message>>,
    kind: Kind,
}

fn pinned_bounds(group: Rectangle, height: f32, top: f32) -> Rectangle {
    Rectangle {
        y: top
            .max(group.y)
            .min(group.y + (group.height - height).max(0.0)),
        height,
        ..group
    }
}

/// Descendants share this boundary for painting and input. Painting through
/// a pinned ancestor leaves scrolling text visible in fractional-pixel seams
/// between independently clipped folder headers.
fn descendants_viewport(viewport: Rectangle, header: Rectangle) -> Rectangle {
    let top = viewport.y.max(header.y + header.height);
    Rectangle {
        y: top,
        height: (viewport.y + viewport.height - top).max(0.0),
        ..viewport
    }
}

fn child_layouts<'a>(
    kind: &Kind,
    state: &'a State,
    layout: Layout<'a>,
) -> impl DoubleEndedIterator<Item = Layout<'a>> + ExactSizeIterator + use<'a> {
    let top = match kind {
        Kind::Viewport(_) => None,
        Kind::Group { position, offset } => Some(position.0.get() + offset),
    };
    layout.children().enumerate().map(move |(index, child)| {
        let child = if index == 0
            && let Some(top) = top
        {
            let header = state.header.as_ref().expect("sticky group laid out");
            let bounds = pinned_bounds(layout.bounds(), header.size().height, top);
            Layout::with_offset(Vector::new(bounds.x, bounds.y), header)
        } else {
            child
        };
        child.with_virtual_offset(layout.virtual_offset())
    })
}

impl<Message> StickyTree<'_, Message> {
    fn refresh_position(&self, tree: &Tree, layout: Layout<'_>, viewport: &Rectangle) {
        if let Kind::Viewport(position) = &self.kind {
            position.0.set(viewport.y);
            let top = viewport.y - layout.virtual_offset().y;
            tree.state.downcast_ref::<State>().top.set(Some(top));
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for StickyTree<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }
    fn size(&self) -> Size<Length> {
        if matches!(self.kind, Kind::Group { .. }) {
            Size::new(Length::Fill, Length::Shrink)
        } else {
            self.children[0].as_widget().size()
        }
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let header =
            self.children[0]
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits);
        if matches!(self.kind, Kind::Viewport(_)) {
            return layout::Node::with_children(header.size(), vec![header]);
        }
        let size = header.size();
        let descendants = self.children[1]
            .as_widget_mut()
            .layout(
                &mut tree.children[1],
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(size.width, limits.max().height)),
            )
            .move_to(Point::new(0.0, size.height));
        let total = Size::new(
            size.width.max(descendants.size().width),
            size.height + descendants.size().height,
        );
        tree.state.downcast_mut::<State>().header = Some(header);
        layout::Node::with_children(total, vec![layout::Node::new(size), descendants])
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Kind::Viewport(position) = &self.kind {
            // Before the first frame nothing is scrolled, and nothing pinned.
            let top = tree.state.downcast_ref::<State>().top.get();
            position
                .0
                .set(top.unwrap_or(layout.bounds().y) + layout.virtual_offset().y);
        }
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            let state = tree.state.downcast_ref::<State>();
            let header = state
                .header
                .as_ref()
                .filter(|_| matches!(self.kind, Kind::Group { .. }))
                .map(|header| header.size().height);
            for (index, ((child, child_tree), child_layout)) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(child_layouts(&self.kind, state, layout))
                .enumerate()
            {
                let mut inset = header.and_then(|height| {
                    RevealInset::around(index == 0, height, child_layout.bounds(), layout.bounds())
                });
                if let Some(inset) = &mut inset {
                    operation.custom(None, layout.bounds(), inset);
                }
                child
                    .as_widget_mut()
                    .operate(child_tree, child_layout, renderer, operation);
                if inset.is_some() {
                    operation.custom(None, layout.bounds(), &mut RevealInset::Exit);
                }
            }
        });
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.refresh_position(tree, layout, viewport);
        let group = matches!(self.kind, Kind::Group { .. });
        let header = child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout)
            .next()
            .unwrap()
            .bounds();
        let descendants_viewport = if group {
            descendants_viewport(*viewport, header)
        } else {
            *viewport
        };
        for (index, ((child, child_tree), child_layout)) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(child_layouts(
                &self.kind,
                tree.state.downcast_ref::<State>(),
                layout,
            ))
            .enumerate()
            .rev()
        {
            let viewport = if group && index == 1 {
                &descendants_viewport
            } else {
                viewport
            };
            let cursor = if cursor.is_over(*viewport) {
                cursor
            } else {
                mouse::Cursor::Unavailable
            };
            child.as_widget_mut().update(
                child_tree,
                event,
                child_layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            if shell.is_event_captured() {
                break;
            }
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.refresh_position(tree, layout, viewport);
        let header = child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout)
            .next()
            .unwrap()
            .bounds();
        self.children
            .iter()
            .zip(&tree.children)
            .zip(child_layouts(
                &self.kind,
                tree.state.downcast_ref::<State>(),
                layout,
            ))
            .enumerate()
            .rev()
            .map(|(index, ((child, child_tree), child_layout))| {
                let covered =
                    index == 1 && matches!(self.kind, Kind::Group { .. }) && cursor.is_over(header);
                let cursor = if covered || !cursor.is_over(*viewport) {
                    mouse::Cursor::Unavailable
                } else {
                    cursor
                };
                child.as_widget().mouse_interaction(
                    child_tree,
                    child_layout,
                    cursor,
                    viewport,
                    renderer,
                )
            })
            .find(|interaction| *interaction != mouse::Interaction::None)
            .unwrap_or_default()
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.refresh_position(tree, layout, viewport);
        if matches!(self.kind, Kind::Group { .. }) {
            let mut layouts = child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout);
            let header = layouts.next().unwrap();
            let descendants = layouts.next().unwrap();
            let below = descendants_viewport(*viewport, header.bounds());
            if below.height > 0.0 {
                renderer.with_layer(below, |renderer| {
                    self.children[1].as_widget().draw(
                        &tree.children[1],
                        renderer,
                        theme,
                        style,
                        descendants,
                        if cursor.is_over(below) {
                            cursor
                        } else {
                            mouse::Cursor::Unavailable
                        },
                        &below,
                    );
                });
            }
            // Out as far as a focused control's ring reaches, which a clip at
            // the header's own bounds would cut top and bottom.
            if let Some(clip) = crate::ui_controls::ring_clip(header.bounds(), viewport) {
                renderer.with_layer(clip, |renderer| {
                    if header.bounds().y > layout.bounds().y {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: header.bounds(),
                                ..Default::default()
                            },
                            theme.current_container().base,
                        );
                    }
                    self.children[0].as_widget().draw(
                        &tree.children[0],
                        renderer,
                        theme,
                        style,
                        header,
                        cursor,
                        viewport,
                    );
                });
            }
        } else {
            let child_layout =
                child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout)
                    .next()
                    .unwrap();
            self.children[0].as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child_layout,
                cursor,
                viewport,
            );
        }
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        if let Kind::Viewport(position) = &self.kind {
            position.0.set(viewport.y - translation.y);
        }
        let overlays = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(child_layouts(
                &self.kind,
                tree.state.downcast_ref::<State>(),
                layout,
            ))
            .filter_map(|((child, child_tree), child_layout)| {
                child.as_widget_mut().overlay(
                    child_tree,
                    child_layout,
                    renderer,
                    viewport,
                    translation,
                )
            })
            .collect::<Vec<_>>();
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        // The rows are all laid out as if nothing were scrolled, and moved
        // once, at the single boundary of the list.
        let scrolled = layout.virtual_offset();
        let viewport = matches!(self.kind, Kind::Viewport(_));
        let layout = if viewport {
            layout.with_virtual_offset(Vector::ZERO)
        } else {
            layout
        };
        let mut accessible = iced_accessibility::A11yTree::join(
            self.children
                .iter()
                .zip(&tree.children)
                .zip(child_layouts(
                    &self.kind,
                    tree.state.downcast_ref::<State>(),
                    layout,
                ))
                .map(|((child, child_tree), child_layout)| {
                    child
                        .as_widget()
                        .a11y_nodes(child_layout, child_tree, cursor)
                }),
        );
        if viewport {
            crate::ui_controls::accessible_bounds::place(&mut accessible, scrolled, None);
        }
        accessible
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        for ((child, child_tree), child_layout) in self.children.iter().zip(&tree.children).zip(
            child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout),
        ) {
            child
                .as_widget()
                .drag_destinations(child_tree, child_layout, renderer, destinations);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_header_pins_within_its_own_descendant_group() {
        let group = Rectangle::new(Point::new(12.0, 50.0), Size::new(220.0, 180.0));
        let before = pinned_bounds(group, 24.0, 20.0);
        assert_eq!(before.y, 50.0);
        assert_eq!(pinned_bounds(group, 24.0, 90.0).y, 90.0);
        // At the final child, the folder slides out as the next sibling enters.
        assert_eq!(pinned_bounds(group, 24.0, 250.0).y, 206.0);
        assert_eq!(pinned_bounds(group, 24.0, 90.0).x, 12.0);
    }
    #[test]
    fn nested_sticky_headers_share_a_contiguous_clip_at_fractional_offsets() {
        let viewport = Rectangle::new(Point::new(10.0, 73.25), Size::new(280.0, 400.0));
        let parent = pinned_bounds(
            Rectangle::new(Point::new(10.0, 20.0), Size::new(280.0, 900.0)),
            28.0,
            viewport.y,
        );
        let below_parent = descendants_viewport(viewport, parent);
        let child = pinned_bounds(
            Rectangle::new(Point::new(10.0, 48.0), Size::new(280.0, 800.0)),
            28.0,
            below_parent.y,
        );
        assert_eq!(parent.y + parent.height, child.y);
        let below_child = descendants_viewport(below_parent, child);
        assert_eq!(below_child.y, child.y + child.height);
        assert_eq!(
            below_child.y + below_child.height,
            viewport.y + viewport.height
        );
    }

    #[test]
    fn a_scrolled_row_is_announced_once_where_it_is_drawn() {
        let row = |depth, directory, name: &'static str| Row {
            depth,
            directory,
            element: widget::row::with_children(vec![
                widget::button::custom(widget::text(name))
                    .on_press(())
                    .into(),
                widget::text(name).into(),
            ])
            .into(),
        };
        let mut list = rows(vec![row(0, true, "src"), row(1, false, "a.rs")], 28.0);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(list.as_widget());
        let node = list.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(280.0, 400.0)),
        );
        let corners = |scrolled: f32| -> Vec<(f64, f64)> {
            let layout = Layout::new(&node).with_virtual_offset(Vector::new(0.0, scrolled));
            let nodes = list
                .as_widget()
                .a11y_nodes(layout, &tree, mouse::Cursor::Unavailable);
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter_map(|node| node.node().bounds())
                .map(|bounds| (bounds.x0, bounds.y0 + f64::from(scrolled)))
                .collect()
        };
        let still = corners(0.0);
        assert!(still.len() >= 4, "a button and a text in each row");
        assert_eq!(corners(10.0), still);
    }

    #[test]
    fn culled_tree_builds_only_visible_window_for_40000_rows_and_pins_ancestor() {
        use cosmic::iced::{
            advanced::clipboard,
            runtime::{UserInterface, user_interface::Cache},
        };
        use std::cell::RefCell;

        let count = 40_000usize;
        let entries = std::iter::once(TreeEntry {
            key: 0,
            depth: 0,
            directory: true,
        })
        .chain((1..=count).map(|i| TreeEntry {
            key: i as u64,
            depth: 1,
            directory: false,
        }));
        let index = TreeIndex::from_entries(entries);
        assert_eq!(index.len(), count + 1);

        let built: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
        let row_height = 28.0;
        let make_view = |built: &Rc<RefCell<Vec<usize>>>, scroll_id: Id| -> Element<'_, ()> {
            let built = Rc::clone(built);
            widget::scrollable(culled_rows(
                Cow::Borrowed(&index),
                row_height,
                None::<fn(usize) -> RowMark>,
                move |i| {
                    built.borrow_mut().push(i);
                    widget::button::custom(widget::text(format!("row-{i}")))
                        .height(Length::Fixed(row_height))
                        .width(Length::Fill)
                        .on_press(())
                        .into()
                },
            ))
            .id(scroll_id)
            .height(Length::Fill)
            .into()
        };

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let scroll_id = Id::new("culled-40k");
        let size = Size::new(320.0, 420.0);
        let ui = UserInterface::build(
            make_view(&built, scroll_id.clone()),
            size,
            Cache::default(),
            &mut renderer,
        );
        let initial_count = built.borrow().len();
        assert!(
            initial_count > 10 && initial_count < 120,
            "expected only viewport + overscan rows built, got {initial_count}"
        );
        let mut cache = ui.into_cache();

        // Scroll straight to the bottom (row 40,000).
        let bottom_y = (count as f32 * row_height - size.height + row_height).max(0.0);
        built.borrow_mut().clear();
        let mut ui = UserInterface::build(
            make_view(&built, scroll_id.clone()),
            size,
            cache,
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to::<()>(
                scroll_id.clone(),
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(bottom_y),
                },
            ),
        );
        let mut messages = Vec::new();
        ui.update(
            &[Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(10.0, 10.0),
            })],
            mouse::Cursor::Available(Point::new(10.0, 10.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        cache = ui.into_cache();
        built.borrow_mut().clear();
        let ui = UserInterface::build(make_view(&built, scroll_id), size, cache, &mut renderer);
        let at_bottom = built.borrow().clone();
        assert!(
            at_bottom.len() < 120,
            "scrolling to bottom must still mount only visible + overscan + pinned ancestor, got {}",
            at_bottom.len()
        );
        assert!(
            at_bottom.contains(&0),
            "top-level folder header must stay mounted so it pins over row 40,000: {at_bottom:?}"
        );
        assert!(
            at_bottom.contains(&count),
            "last row 40,000 must be built at the bottom: {at_bottom:?}"
        );
        drop(ui);
    }

    #[test]
    fn culled_tree_pins_nested_folders_and_slides_child_out_under_parent() {
        let mut entries = vec![
            TreeEntry {
                key: 0,
                depth: 0,
                directory: true,
            },
            TreeEntry {
                key: 1,
                depth: 1,
                directory: true,
            },
        ];
        for i in 2..50 {
            entries.push(TreeEntry {
                key: i as u64,
                depth: 2,
                directory: false,
            });
        }
        for i in 50..100 {
            entries.push(TreeEntry {
                key: i as u64,
                depth: 1,
                directory: false,
            });
        }
        let index = TreeIndex::from_entries(entries);
        let h = 28.0;
        assert!(index.pinned_ancestors(0.0, h).is_empty());
        assert_eq!(index.pinned_ancestors(10.0, h), vec![(0, 10.0), (1, 38.0)]);
        // Child folder (rows 1..50) slides smoothly under parent as row 50 enters.
        assert_eq!(
            index.pinned_ancestors(48.5 * h, h),
            vec![(0, 48.5 * h), (1, 49.0 * h)]
        );
        // Once past row 49, child is gone and only parent remains pinned.
        assert_eq!(index.pinned_ancestors(49.0 * h, h), vec![(0, 49.0 * h)]);
        // Parent slides out at its last descendant (row 99).
        assert_eq!(index.pinned_ancestors(99.5 * h, h), vec![(0, 99.0 * h)]);
        assert!(index.pinned_ancestors(100.0 * h, h).is_empty());
    }

    #[test]
    fn culled_tree_focus_row_reaches_and_reveals_unmounted_row_at_end() {
        use crate::interaction::{RowKind, focus_row, marked_control};
        use cosmic::iced::{
            advanced::widget::operation::Outcome,
            futures::{FutureExt, StreamExt},
        };

        let count = 40_000usize;
        let index = TreeIndex::flat((0..count as u64).collect());
        let row_height = 28.0;
        let scroll_id = Id::new("culled-focus");
        let mark_of = |i: usize| RowMark {
            scope: 7,
            list: 1,
            group: 1,
            kind: RowKind::Item,
            key: i as u64,
            control: 0,
        };
        let make_view = || -> Element<'_, ()> {
            widget::scrollable(culled_rows(
                Cow::Borrowed(&index),
                row_height,
                Some(mark_of),
                move |i| {
                    marked_control(
                        widget::button::custom(widget::text(format!("file-{i}")))
                            .height(Length::Fixed(row_height))
                            .width(Length::Fill)
                            .on_press(()),
                        mark_of(i),
                    )
                },
            ))
            .id(scroll_id.clone())
            .height(Length::Fixed(300.0))
            .into()
        };

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = make_view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 300.0)),
        );

        let target = mark_of(count - 1);
        let task: cosmic::iced::Task<()> = focus_row(Some(scroll_id.clone()), vec![target]);
        let mut actions = cosmic::iced::runtime::task::into_stream(task).unwrap();
        let Some(Some(cosmic::iced::runtime::Action::Widget(mut walk))) =
            actions.next().now_or_never()
        else {
            panic!("expected widget operation");
        };
        loop {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                walk.as_mut(),
            );
            match walk.finish() {
                Outcome::Chain(next) => walk = next,
                _ => break,
            }
        }

        // Verify the scrollable moved all the way down to row 39,999.
        #[derive(Default)]
        struct ScrollY(f32);
        impl Operation for ScrollY {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn scrollable(
                &mut self,
                _: Option<&Id>,
                _: Rectangle,
                _: Rectangle,
                translation: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.0 = translation.y;
            }
        }
        let mut y = ScrollY::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut y);
        assert!(
            y.0 > (count as f32 - 20.0) * row_height,
            "focus_row on unmounted row 39,999 must scroll to it, got y={}",
            y.0
        );

        // Next layout mounts row 39,999 and hands real focus to its button.
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 300.0)),
        );
        let mut has_focus = HasFocus::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut has_focus);
        assert!(
            has_focus.0,
            "newly mounted target row must hold native focus"
        );
    }
}
