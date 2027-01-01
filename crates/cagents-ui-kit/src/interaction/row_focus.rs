//! Keeps the keyboard on the item it was on while a list changes around it.
//!
//! Rows carry no [`Id`], so iced matches them by position: when a row above
//! leaves or arrives, the keyboard would stay in place and be on another item,
//! which a key then acts on. [`retain_row_focus`] puts it back on the same item, or on
//! the next one when the item has left, and keeps it in view. A control above
//! the rows that goes away under the keyboard hands it to them too: see
//! [`passing_control`].

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, keyboard, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};

use crate::sticky_tree::RevealInset;

/// What a row is, which decides where the keyboard goes when it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// What the list is of, such as a file.
    Item,
    /// Holds items, such as a folder.
    Folder,
    /// Heads a list and takes the keyboard once the list has nothing else.
    Heading,
}

/// Names one control of a row, for as long as the list shows it. The control
/// reports it through [`Operation::custom`] right before itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowMark {
    /// What the lists are about. The keyboard is not handed to another scope.
    pub scope: u64,
    pub list: u8,
    /// Lists whose items a key does the same to, so that the keyboard can go
    /// on from one to the next.
    pub group: u8,
    pub kind: RowKind,
    pub key: u64,
    /// The row's own button is 0; its commands follow.
    pub control: u8,
}

impl RowMark {
    pub fn control(self, control: u8) -> Self {
        Self { control, ..self }
    }
}

/// Where the keyboard goes from a control that goes away once it has been
/// used: see [`passing_control`].
#[derive(Clone, Debug)]
pub(crate) struct Passing {
    /// What the control is about. Drawn again for something else, it is
    /// another control, though it has the same ID.
    pub(crate) about: u64,
    /// What the rows are about that may take the keyboard, as
    /// [`RowMark::scope`].
    pub(crate) scope: u64,
    /// The rows to go to, the best first, which may be listed only a while
    /// after the control has gone. With none of them there, or none named, the
    /// row of `scope` that had the keyboard before the control takes it.
    pub(crate) wanted: Vec<RowMark>,
}

/// Marks `control` as one that goes away once it has been used, such as an
/// offer above the rows. If it has the keyboard then, [`retain_row_focus`]
/// around both hands that to the rows.
pub(crate) fn passing_control<'a, Message: 'a>(
    control: impl Into<Element<'a, Message>>,
    passing: Passing,
) -> Element<'a, Message> {
    super::Effect {
        content: control.into(),
        kind: super::Kind::Passing(passing),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Names `control`, such as a checkbox in a row, for [`retain_row_focus`].
pub fn marked_control<'a, Message: 'a>(
    control: impl Into<Element<'a, Message>>,
    mark: RowMark,
) -> Element<'a, Message> {
    super::Effect {
        content: control.into(),
        kind: super::Kind::Marked(mark),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Wraps the content of a row's button, so that the button is the row's stop
/// in a [`keyboard_list`](super::keyboard_list) and is the control `mark`
/// names. An operation visits the controls inside a button before the button,
/// so marking the button itself would name the first of those.
pub fn row_content<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    mark: RowMark,
) -> Element<'a, Message> {
    super::Effect {
        content: content.into(),
        kind: super::Kind::RowContent(mark),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// What a [`RowMark`] or a [`Passing`] control keeps of a value to know it by.
pub fn mark_hash(value: impl std::hash::Hash) -> u64 {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    BuildHasherDefault::<DefaultHasher>::default().hash_one(value)
}

/// Wraps the scrollable around rows that report a [`RowMark`], and any
/// [`passing_control`]s that go with them. While `enabled` is false, as under
/// a dialog, it neither moves the keyboard nor forgets the row that had it, so
/// closing the dialog returns there. `otherwise` takes the keyboard from a
/// passing control while no row is drawn.
pub fn retain_row_focus<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    enabled: bool,
    otherwise: Option<Id>,
) -> Element<'a, Message> {
    Element::new(RetainRowFocus {
        content: content.into(),
        enabled,
        otherwise,
    })
}

struct RetainRowFocus<'a, Message> {
    content: Element<'a, Message>,
    enabled: bool,
    otherwise: Option<Id>,
}

#[derive(Clone, Copy)]
struct Held {
    at: RowMark,
    /// The control to return to in the row. `at` is the row's own button
    /// while Git has the file and its commands are gone.
    control: u8,
    /// Whether the row was in view, so a list scrolled away from it stays.
    shown: bool,
}

#[derive(Default)]
struct State {
    held: Option<Held>,
    /// The rows as they were when `held` was read.
    rows: Vec<RowMark>,
    /// The passing control with the keyboard.
    passing: Option<Passing>,
    /// The row that had the keyboard last, among the rows of that time.
    last: Option<(RowMark, Vec<RowMark>)>,
    awaited: Option<Awaited>,
    /// The content was rebuilt since, so another row may have the keyboard.
    rebuilt: bool,
    /// The keyboard has been used since the pointer last pressed or scrolled.
    /// The list never scrolls by itself under a pointer at work in it.
    keyed: bool,
    /// The row may be out of view, which the next event sees to.
    reveal: bool,
}

/// Rows a passing control handed the keyboard to before they were listed. They
/// take it once the list has changed, unless the reader has done anything.
struct Awaited {
    wanted: Vec<RowMark>,
    /// The rows listed when the control went.
    rows: Vec<RowMark>,
}

/// Where a [`Walk`] moves the keyboard.
enum Target {
    Row(RowMark),
    Control(Id),
    /// Takes it from everything.
    Nothing,
}

/// Where a row lies in the scrollable around it.
#[derive(Clone, Copy)]
struct Place {
    row: Rectangle,
    /// Height of the folders pinned over the top of the row's list.
    inset: f32,
    view: View,
}

#[derive(Clone, Copy)]
struct View {
    index: usize,
    bounds: Rectangle,
    content: f32,
    offset: f32,
}

impl Place {
    /// The row's top and bottom from the top of what is in view.
    fn span(&self) -> (f32, f32) {
        let top = self.row.y - self.view.bounds.y - self.view.offset;
        (top, top + self.row.height)
    }

    fn touches_view(&self) -> bool {
        let (top, bottom) = self.span();
        bottom > self.inset && top < self.view.bounds.height
    }

    fn fits_view(&self) -> bool {
        let (top, bottom) = self.span();
        top >= self.inset && bottom <= self.view.bounds.height
    }

    fn offset(&self) -> f32 {
        super::selection_offset(
            self.row.y - self.view.bounds.y - self.inset,
            self.row.height + self.inset,
            self.view.bounds.height,
            self.view.content,
            self.view.offset,
        )
    }
}

/// Query handed to [`Operation::custom`] by a virtualized list so focus and
/// keyboard-navigation operations can locate unmounted rows without walking
/// every unmounted row on routine redraws.
#[derive(Default)]
pub(crate) struct RowLookup {
    /// Specific [`RowMark`]s an operation is searching for or focusing.
    pub(crate) wanted: Vec<RowMark>,
    /// True when a `keyboard_list` step (`ListFocus` / `MoveListFocus`) needs
    /// every row in display order.
    pub(crate) list_step: bool,
}

/// Reads the marked controls, and with `target` moves the keyboard to it.
#[derive(Default)]
struct Walk {
    rows: Vec<RowMark>,
    focused: Option<(RowMark, Option<Place>)>,
    /// The passing control with the keyboard.
    passing: Option<Passing>,
    /// Whether anything has the keyboard, marked or not.
    taken: bool,
    target: Option<Target>,
    marked: Option<(RowMark, Option<Place>)>,
    /// The next control is this one.
    marked_passing: Option<Passing>,
    view: Option<View>,
    entering: Option<View>,
    views: usize,
    insets: Vec<f32>,
}

impl Operation for Walk {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let outer = self.view;
        if let Some(view) = self.entering.take() {
            self.view = Some(view);
        }
        operate(self);
        self.view = outer;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.entering = Some(View {
            index: self.views,
            bounds,
            content: content.height,
            offset: translation.y,
        });
        self.views += 1;
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(lookup) = state.downcast_mut::<RowLookup>() {
            if let Some(Target::Row(mark)) = self.target {
                lookup.wanted.push(mark);
            }
            return;
        }
        if let Some(mark) = state.downcast_ref::<RowMark>() {
            self.rows.push(*mark);
            let place = self.view.map(|view| Place {
                row: bounds,
                inset: self.insets.iter().sum(),
                view,
            });
            self.marked = Some((*mark, place));
        } else if let Some(passing) = state.downcast_ref::<Passing>() {
            self.marked_passing = Some(passing.clone());
        } else if let Some(inset) = state.downcast_ref::<RevealInset>() {
            match inset {
                RevealInset::Enter(height) => self.insets.push(*height),
                RevealInset::Pinned => self.insets.push(0.0),
                RevealInset::Exit => {
                    self.insets.pop();
                }
            }
        }
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let marked = self.marked.take();
        let passing = self.marked_passing.take();
        if let Some(target) = &self.target {
            let wanted = match target {
                Target::Row(row) => marked.is_some_and(|(mark, _)| mark == *row),
                Target::Control(control) => id == Some(control),
                Target::Nothing => false,
            };
            if wanted {
                state.focus();
            } else if state.is_focused() {
                state.unfocus();
            }
        }
        if state.is_focused() {
            self.focused = marked;
            self.passing = passing;
            self.taken = true;
        }
    }
}

struct ScrollTo {
    index: usize,
    offset: f32,
    seen: usize,
}

impl Operation for ScrollTo {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _content: Rectangle,
        _translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if self.seen == self.index {
            state.scroll_to(operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(self.offset),
            });
        }
        self.seen += 1;
    }
}

/// Moves the keyboard to the first of `wanted` that is drawn in the
/// scrollable named `within`, or without a name anywhere, and scrolls it into
/// view. With none of them there the keyboard stays where it is.
pub fn focus_row<T: Send + 'static>(
    within: Option<Id>,
    wanted: Vec<RowMark>,
) -> cosmic::iced::Task<T> {
    cosmic::iced::advanced::widget::operate(FindRow {
        found: wanted.len(),
        within: Within::new(within),
        wanted,
    })
}

/// Whether a walk is inside the scrollable of one name, as it always is
/// without one.
struct Within {
    id: Option<Id>,
    entering: bool,
    inside: bool,
}

impl Within {
    fn new(id: Option<Id>) -> Self {
        Self {
            inside: id.is_none(),
            id,
            entering: false,
        }
    }

    fn scrollable(&mut self, id: Option<&Id>) {
        self.entering = self.id.is_some() && id == self.id.as_ref();
    }

    /// Enters what was just visited; returns what to leave it as.
    fn enter(&mut self) -> bool {
        let outer = self.inside;
        self.inside |= std::mem::take(&mut self.entering);
        outer
    }
}

/// Finds which of the wanted rows is drawn.
struct FindRow {
    within: Within,
    wanted: Vec<RowMark>,
    /// The first of `wanted` the walk has passed; their number before that.
    found: usize,
}

impl<T: 'static> Operation<T> for FindRow {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        let outer = self.within.enter();
        operate(self);
        self.within.inside = outer;
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        _content: Rectangle,
        _translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.within.scrollable(id);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(lookup) = state.downcast_mut::<RowLookup>() {
            if self.within.inside {
                lookup.wanted.extend_from_slice(&self.wanted[..self.found]);
            }
            return;
        }
        if self.within.inside
            && let Some(mark) = state.downcast_ref::<RowMark>()
            && let Some(at) = self.wanted[..self.found]
                .iter()
                .position(|wanted| wanted == mark)
        {
            self.found = at;
        }
    }

    fn finish(&self) -> operation::Outcome<T> {
        self.wanted
            .get(self.found)
            .map_or(operation::Outcome::None, |target| {
                operation::Outcome::Chain(Box::new(FocusRow {
                    within: Within::new(self.within.id.clone()),
                    target: *target,
                    next: false,
                    found: false,
                }))
            })
    }
}

/// Moves the keyboard to one row.
struct FocusRow {
    within: Within,
    target: RowMark,
    /// The next control is the row's.
    next: bool,
    /// The same row may be drawn in two panels, and only one has the keyboard.
    found: bool,
}

impl<T: 'static> Operation<T> for FocusRow {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        let outer = self.within.enter();
        operate(self);
        self.within.inside = outer;
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        _content: Rectangle,
        _translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.within.scrollable(id);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(lookup) = state.downcast_mut::<RowLookup>() {
            if !self.found && self.within.inside {
                lookup.wanted.push(self.target);
            }
            return;
        }
        if let Some(mark) = state.downcast_ref::<RowMark>() {
            self.next = !self.found && self.within.inside && *mark == self.target;
            self.found |= self.next;
        }
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if std::mem::take(&mut self.next) {
            state.focus();
        } else if state.is_focused() {
            state.unfocus();
        }
    }

    fn finish(&self) -> operation::Outcome<T> {
        operation::Outcome::Chain(Box::new(super::revealing_focused::<T>()))
    }
}

/// Whether `event` is Shift with an arrow key, which picks a range of files,
/// and if so whether downward.
fn extends_down(event: &Event) -> Option<bool> {
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modifiers,
        ..
    }) = event
    else {
        return None;
    };
    match key {
        _ if *modifiers != keyboard::Modifiers::SHIFT => None,
        keyboard::key::Named::ArrowDown => Some(true),
        keyboard::key::Named::ArrowUp => Some(false),
        _ => None,
    }
}

/// The item after `held`, or before it, among those the same key acts on, over
/// the folders and headings between them.
fn next_in_group(rows: &[RowMark], held: RowMark, down: bool) -> Option<RowMark> {
    let at = rows.iter().position(|mark| *mark == held)?;
    let wanted = |mark: &&RowMark| {
        mark.scope == held.scope
            && mark.group == held.group
            && mark.kind == RowKind::Item
            && mark.control == 0
    };
    if down {
        rows[at + 1..].iter().find(wanted).copied()
    } else {
        rows[..at].iter().rev().find(wanted).copied()
    }
}

/// Which of the rows in `now` takes the keyboard from `held`, a row of
/// `before`: the row itself, the next item of its list, the one before it, or
/// failing those a folder, an item of a list in its group, or a heading. Never
/// an item outside the group, where the same key means something else. A
/// folder's hands to one above it first: that may have taken it into its row,
/// and a key that folds a folder does more to an item.
fn successor(before: &[RowMark], held: RowMark, now: &[RowMark]) -> Option<RowMark> {
    let held = held.control(0);
    let stays = |mark: &RowMark| now.contains(mark);
    if stays(&held) {
        return Some(held);
    }
    let own = |mark: &RowMark| mark.scope == held.scope && mark.control == 0;
    let at = before.iter().position(|mark| *mark == held)?;
    let nearest = |wanted: &dyn Fn(&RowMark) -> bool| {
        let wanted = |mark: &&RowMark| own(mark) && wanted(mark) && stays(mark);
        let (above, below) = (&before[..at], &before[at + 1..]);
        below
            .iter()
            .find(wanted)
            .or_else(|| above.iter().rev().find(wanted))
            .copied()
    };
    let item = |mark: &RowMark| mark.list == held.list && mark.kind == RowKind::Item;
    let heading = |mark: &RowMark| mark.kind == RowKind::Heading;
    (held.kind == RowKind::Folder)
        .then(|| {
            let folder =
                |mark: &&RowMark| own(mark) && mark.list == held.list && mark.kind == held.kind;
            let mut above = before[..at].iter().rev().filter(folder);
            above.find(|mark| stays(mark)).copied()
        })
        .flatten()
        .or_else(|| nearest(&item))
        // The last file of the last page: the page before it shows now.
        .or_else(|| {
            now.iter()
                .rev()
                .find(|mark| own(mark) && item(mark))
                .copied()
        })
        .or_else(|| nearest(&|mark| mark.list == held.list && mark.kind == RowKind::Folder))
        .or_else(|| nearest(&|mark| mark.group == held.group && mark.kind == RowKind::Item))
        .or_else(|| nearest(&|mark| mark.list == held.list && heading(mark)))
        .or_else(|| nearest(&heading))
        .or_else(|| now.iter().find(|mark| own(mark) && heading(mark)).copied())
}

/// The first of `wanted` that is listed in `rows`.
fn first_listed(wanted: &[RowMark], rows: &[RowMark]) -> Option<RowMark> {
    wanted.iter().find(|mark| rows.contains(mark)).copied()
}

/// Which of the rows in `now` takes the keyboard from a control that has gone,
/// one that names `wanted`: one of those, the row that had it `last`, the
/// first item in `scope`, or failing that whatever the list begins with. Of
/// `wanted`, only an item will do, as a folder may just not hold it yet.
fn from_passing(
    wanted: &[RowMark],
    scope: u64,
    last: Option<&(RowMark, Vec<RowMark>)>,
    now: &[RowMark],
) -> Option<RowMark> {
    let item = |mark: &&RowMark| mark.kind == RowKind::Item;
    let own = || {
        now.iter()
            .filter(|mark| mark.scope == scope && mark.control == 0)
    };
    wanted
        .iter()
        .filter(item)
        .find(|mark| now.contains(mark))
        .copied()
        .or_else(|| {
            last.filter(|(held, _)| held.scope == scope)
                .and_then(|(held, before)| successor(before, *held, now))
        })
        .or_else(|| own().find(item).or_else(|| own().next()).copied())
}

/// Whether both list the same rows, whichever commands those offer.
fn same_rows(one: &[RowMark], other: &[RowMark]) -> bool {
    let own = |mark: &&RowMark| mark.control == 0;
    one.iter().filter(own).eq(other.iter().filter(own))
}

impl<Message> RetainRowFocus<'_, Message> {
    fn walk(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        target: Option<Target>,
    ) -> Walk {
        let mut walk = Walk {
            target,
            ..Walk::default()
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut walk);
        walk
    }

    /// Notes which row or passing control has the keyboard.
    fn note(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        if !self.enabled {
            return;
        }
        let walk = self.walk(tree, layout, renderer, None);
        let state = tree.state.downcast_mut::<State>();
        if walk.focused.is_none()
            && let Some(held) = state.held
        {
            state.last = Some((held.at, std::mem::take(&mut state.rows)));
        }
        state.passing = walk.passing;
        if !walk.taken {
            // It has left for somewhere outside.
            state.awaited = None;
        }
        state.held = walk.focused.map(|(at, place)| Held {
            at,
            control: state
                .held
                .filter(|held| held.at == at)
                .map_or(at.control, |held| held.control),
            shown: place.is_none_or(|place| place.touches_view()),
        });
        state.rows = walk.rows;
    }

    /// Returns the keyboard to the row it was on before the content was
    /// rebuilt, or hands it to one from a passing control that has gone.
    /// Whether that moved it.
    fn settle(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let state = tree.state.downcast_mut::<State>();
        if !self.enabled || !std::mem::take(&mut state.rebuilt) {
            return false;
        }
        let (held, passing, awaited) = (state.held, state.passing.take(), state.awaited.take());
        if held.is_none() && passing.is_none() && awaited.is_none() {
            return false;
        }
        let now = self.walk(tree, layout, renderer, None);
        let state = tree.state.downcast_mut::<State>();
        if let Some(Passing {
            about,
            scope,
            wanted,
        }) = passing
        {
            let stays = match &now.passing {
                Some(passing) => passing.about == about,
                None => now.taken,
            };
            // Someone at the pointer isn't on the keyboard.
            if stays || super::pointer_pressed_last() {
                self.note(tree, layout, renderer);
                return false;
            }
            let target = from_passing(&wanted, scope, state.last.as_ref(), &now.rows);
            if !wanted.is_empty() {
                state.awaited = Some(Awaited {
                    wanted,
                    rows: now.rows.clone(),
                });
            }
            return self.hand_on(tree, layout, renderer, target, now.rows);
        }
        if let Some(awaited) = awaited {
            if now.rows.is_empty() || same_rows(&awaited.rows, &now.rows) {
                state.awaited = Some(awaited);
            } else if let Some(row) = first_listed(&awaited.wanted, &now.rows) {
                return self.hand_on(tree, layout, renderer, Some(row), now.rows);
            }
        }
        let Some(held) = held else {
            return false;
        };
        let before = std::mem::take(&mut state.rows);
        let target = successor(&before, held.at, &now.rows).map(|row| {
            let wanted = row.control(held.control);
            if now.rows.contains(&wanted) {
                wanted
            } else {
                row
            }
        });
        let moved = now.focused.map(|(mark, _)| mark) != target;
        if moved {
            let target = target.map_or(Target::Nothing, Target::Row);
            self.walk(tree, layout, renderer, Some(target));
        }
        let state = tree.state.downcast_mut::<State>();
        state.rows = now.rows;
        state.held = target.map(|at| Held { at, ..held });
        state.reveal |= target.is_some() && held.shown && state.keyed;
        moved
    }

    /// Gives the keyboard to `row`, one of `rows`, and brings it into view, or
    /// without one to what stands in for the rows.
    fn hand_on(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        row: Option<RowMark>,
        rows: Vec<RowMark>,
    ) -> bool {
        let target = match (row, &self.otherwise) {
            (Some(row), _) => Target::Row(row),
            (None, Some(control)) => Target::Control(control.clone()),
            (None, None) => Target::Nothing,
        };
        self.walk(tree, layout, renderer, Some(target));
        let state = tree.state.downcast_mut::<State>();
        // Returned to the control it was on, it is where the reader left it.
        if row.is_none() || state.held.map(|held| held.at) != row {
            super::KEYBOARD_HANDED_ON.set(row.is_some());
        }
        state.rows = rows;
        state.held = row.map(|at| Held {
            at,
            control: at.control,
            shown: true,
        });
        state.reveal |= row.is_some();
        true
    }

    /// Scrolls to the row with the keyboard if it isn't all in view.
    fn reveal(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        shell: &mut Shell<'_, Message>,
    ) {
        if !std::mem::take(&mut tree.state.downcast_mut::<State>().reveal) {
            return;
        }
        let Some((_, Some(place))) = self.walk(tree, layout, renderer, None).focused else {
            return;
        };
        if place.fits_view() {
            return;
        }
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut ScrollTo {
                index: place.view.index,
                offset: place.offset(),
                seen: 0,
            },
        );
        shell.invalidate_layout();
        shell.request_redraw();
    }
}

impl<Message> Widget<Message, Theme, Renderer> for RetainRowFocus<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.state.downcast_mut::<State>().rebuilt = true;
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
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // First, or an operation that moves the keyboard elsewhere would be
        // undone by the next event.
        self.settle(tree, layout, renderer);
        let held = |tree: &Tree| tree.state.downcast_ref::<State>().held.map(|held| held.at);
        let before = held(tree);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        self.note(tree, layout, renderer);
        // Tab and the arrow keys move the keyboard this way, a press never.
        let now = held(tree);
        if self.enabled && now.is_some() && now != before {
            let state = tree.state.downcast_mut::<State>();
            state.keyed = true;
            state.reveal = true;
            state.awaited = None;
        }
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
        // Before the content sees it, so a key reaches the row it was meant
        // for and not the one that moved into its place.
        if self.settle(tree, layout, renderer) {
            shell.request_redraw();
        }
        self.reveal(tree, layout, renderer, shell);
        let captured = shell.is_event_captured();
        let before = tree.state.downcast_ref::<State>().held.map(|held| held.at);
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
        // A row that took Shift with an arrow picks the next file too, which
        // the keyboard goes on to.
        if self.enabled
            && !captured
            && shell.is_event_captured()
            && let Some(down) = extends_down(event)
            && let Some(held) = before
            && let Some(next) = next_in_group(&tree.state.downcast_ref::<State>().rows, held, down)
        {
            self.walk(tree, layout, renderer, Some(Target::Row(next)));
            shell.request_redraw();
        }
        let state = tree.state.downcast_mut::<State>();
        let note = match event {
            Event::Keyboard(keyboard::Event::KeyPressed { .. }) => {
                state.keyed = true;
                if !super::is_modifier_press(event) {
                    state.awaited = None;
                }
                // The row took the key, so what that does has to be seen,
                // even if the list had been scrolled away from it.
                state.reveal |=
                    self.enabled && state.held.is_some() && !captured && shell.is_event_captured();
                // An arrow key may have led here from a control of no row.
                state.held.is_some() || state.passing.is_some() || shell.is_event_captured()
            }
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                state.keyed = false;
                state.awaited = None;
                true
            }
            Event::Mouse(mouse::Event::WheelScrolled { .. }) => {
                state.keyed = false;
                false
            }
            // The keyboard may have been taken by a press this never saw.
            Event::Window(window::Event::RedrawRequested(_)) => {
                state.held.is_some() || state.passing.is_some()
            }
            _ => false,
        };
        if note {
            self.note(tree, layout, renderer);
            let state = tree.state.downcast_mut::<State>();
            // A row the key moved the keyboard to.
            if matches!(event, Event::Keyboard(keyboard::Event::KeyPressed { .. }))
                && self.enabled
                && state.held.is_some_and(|held| Some(held.at) != before)
            {
                state.reveal = true;
            }
        }
        self.reveal(tree, layout, renderer, shell);
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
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
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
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
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn row(list: u8, kind: RowKind, key: u64) -> RowMark {
        RowMark {
            scope: 1,
            list,
            // The second and third are staged from alike.
            group: if list == 3 { 2 } else { list },
            kind,
            key,
            control: 0,
        }
    }
    const STAGED: RowMark = row(1, RowKind::Heading, 0);
    const UNSTAGED: RowMark = row(2, RowKind::Heading, 0);
    const fn staged(key: u64) -> RowMark {
        row(1, RowKind::Item, key)
    }
    const fn unstaged(key: u64) -> RowMark {
        row(2, RowKind::Item, key)
    }
    const fn folder(key: u64) -> RowMark {
        row(2, RowKind::Folder, key)
    }

    #[test]
    fn the_keyboard_stays_on_its_item_and_then_goes_to_the_next() {
        let before = [UNSTAGED, unstaged(1), unstaged(2), unstaged(3)];
        let after = [STAGED, staged(1), UNSTAGED, unstaged(2), unstaged(3)];
        assert_eq!(
            successor(&before, unstaged(3), &after),
            Some(unstaged(3)),
            "rows above it came and went"
        );
        assert_eq!(successor(&before, unstaged(1), &after), Some(unstaged(2)));
        assert_eq!(
            successor(&before, unstaged(3), &[UNSTAGED, unstaged(1), unstaged(2)]),
            Some(unstaged(2)),
            "the last item hands back to the one before it"
        );
        assert_eq!(
            successor(&before, unstaged(1), &[UNSTAGED, unstaged(3)]),
            Some(unstaged(3)),
            "the next one left with it"
        );
    }

    #[test]
    fn a_folder_after_the_item_is_passed_over_for_the_file_in_it() {
        let before = [UNSTAGED, folder(10), unstaged(1), folder(20), unstaged(2)];
        assert_eq!(
            successor(&before, unstaged(1), &[UNSTAGED, folder(20), unstaged(2)]),
            Some(unstaged(2))
        );
        assert_eq!(
            successor(&before, unstaged(1), &[UNSTAGED, folder(20)]),
            Some(folder(20)),
            "it is collapsed"
        );
    }

    #[test]
    fn a_folder_that_joins_the_row_above_it_hands_over_to_that() {
        let before = [UNSTAGED, folder(10), folder(20), unstaged(1), unstaged(2)];
        assert_eq!(
            successor(&before, folder(20), &[UNSTAGED, folder(10), unstaged(1)]),
            Some(folder(10))
        );
        assert_eq!(
            successor(&before, folder(10), &[UNSTAGED, unstaged(2)]),
            Some(unstaged(2)),
            "no folder is left"
        );
    }

    #[test]
    fn an_emptied_list_hands_to_a_heading_and_never_to_another_lists_item() {
        let before = [STAGED, staged(1), UNSTAGED, unstaged(2)];
        assert_eq!(
            successor(&before, unstaged(2), &[STAGED, staged(1), staged(2)]),
            Some(STAGED)
        );
        assert_eq!(
            successor(&[UNSTAGED, unstaged(2)], unstaged(2), &[STAGED, staged(2)]),
            Some(STAGED),
            "the heading is new"
        );
        assert_eq!(successor(&before, unstaged(2), &[]), None);
    }

    #[test]
    fn an_emptied_list_hands_to_the_next_one_its_keys_treat_alike() {
        const UNTRACKED: RowMark = row(3, RowKind::Heading, 0);
        let new = row(3, RowKind::Item, 5);
        let before = [STAGED, staged(1), UNSTAGED, unstaged(2), UNTRACKED, new];
        assert_eq!(
            successor(
                &before,
                unstaged(2),
                &[STAGED, staged(1), staged(2), UNTRACKED, new]
            ),
            Some(new)
        );
        assert_eq!(
            successor(&before, new, &[STAGED, staged(1), UNSTAGED, unstaged(2)]),
            Some(unstaged(2)),
            "and back"
        );
    }

    #[test]
    fn the_last_item_of_the_last_page_hands_to_the_page_before() {
        let before = [UNSTAGED, unstaged(9)];
        let after = [UNSTAGED, unstaged(1), unstaged(2)];
        assert_eq!(successor(&before, unstaged(9), &after), Some(unstaged(2)));
    }

    #[test]
    fn a_control_that_goes_hands_to_the_row_it_names_or_the_one_before_it() {
        let now = [STAGED, staged(1), UNSTAGED, unstaged(2), unstaged(3)];
        let wanted = [unstaged(3), folder(10)];
        let last = (unstaged(2), now.to_vec());
        assert_eq!(
            from_passing(&wanted, 1, Some(&last), &now),
            Some(unstaged(3))
        );
        assert_eq!(
            from_passing(&[unstaged(9)], 1, Some(&last), &now),
            Some(unstaged(2)),
            "it isn't listed"
        );
        assert_eq!(from_passing(&[], 1, None, &now), Some(staged(1)));
        assert_eq!(
            from_passing(&[], 2, None, &now),
            None,
            "of another worktree"
        );
        assert_eq!(from_passing(&[], 1, None, &[UNSTAGED]), Some(UNSTAGED));
        assert_eq!(from_passing(&[], 1, None, &[]), None);
        assert_eq!(
            from_passing(
                &wanted,
                1,
                Some(&last),
                &[UNSTAGED, folder(10), unstaged(2)]
            ),
            Some(unstaged(2)),
            "the folder may not hold it yet"
        );
    }

    #[test]
    fn another_worktrees_rows_never_take_the_keyboard() {
        let other = |mark: RowMark| RowMark { scope: 2, ..mark };
        assert_eq!(
            successor(
                &[UNSTAGED, unstaged(1)],
                unstaged(1),
                &[other(UNSTAGED), other(unstaged(1))]
            ),
            None
        );
    }
}
