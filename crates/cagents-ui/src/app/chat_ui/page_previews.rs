//! The previews a conversation's page cards show (#7398): the top of the
//! page an agent showed, drawn by [`crate::page_snapshot`].
//!
//! A preview is asked for only once its card comes near the viewport, drawn
//! off the UI's thread, and decoded on an image worker within the images'
//! memory budget. A conversation keeps the pixels of the few it saw last and
//! gives the others back, keeping their room so the transcript holds still.
//! A preview follows the theme: a page that has a dark scheme shows it in a
//! dark theme.

use super::*;
use crate::page_snapshot::{self, DevicePage, Preview};
use iced::{
    Event, Length, Rectangle, Size,
    advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer, widget::Tree},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use uuid::Uuid;

/// Decoded previews a conversation keeps. The least recently seen beyond
/// these give their pixels back and are decoded again if they are reached.
const READY: usize = 6;
/// A card can start loading when only its top is visible. Its marker sits
/// below the picture and captions and can still be this far below the viewport.
const ANTICIPATE: f32 = 600.0;

/// The most room a preview takes in the transcript, in logical pixels: the
/// page at the width it was laid out at.
fn most() -> iced::Size {
    iced::Size::new(
        page_snapshot::WIDTH as f32,
        page_snapshot::MAX_HEIGHT as f32,
    )
}

/// The largest image a preview is, in pixels.
fn largest() -> (u32, u32) {
    let scaled = |measure: u32| (measure as f32 * page_snapshot::SCALE).round() as u32;
    (
        scaled(page_snapshot::WIDTH),
        scaled(page_snapshot::MAX_HEIGHT),
    )
}

/// A page's preview in one color scheme.
type Key = (Uuid, bool);

/// How often a preview the snapshot host couldn't draw just now is asked
/// for, in all, before its card stops showing room for one.
const TRIES: u8 = 3;
/// How long such a preview waits before it is asked for again.
const RECHECK: Duration = Duration::from_secs(30);

/// What became of a preview asked for.
#[derive(Clone)]
pub enum Outcome {
    Ready {
        handle: iced::widget::image::Handle,
        size: (u32, u32),
    },
    /// It couldn't be drawn or decoded just now, for want of the snapshot
    /// host or of image memory: it is asked for again a while later.
    Later,
    /// The device that keeps the page wasn't reached: it is asked for again
    /// a while later, for as long as its card is in sight.
    Away,
    Unavailable,
    OutOfSight,
    /// The page couldn't be drawn, which its card says.
    Failed(String),
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { size, .. } => write!(formatter, "Ready({}x{})", size.0, size.1),
            Self::Later => formatter.write_str("Later"),
            Self::Away => formatter.write_str("Away"),
            Self::Unavailable => formatter.write_str("Unavailable"),
            Self::OutOfSight => formatter.write_str("OutOfSight"),
            Self::Failed(reason) => write!(formatter, "Failed({reason})"),
        }
    }
}

enum State {
    /// Not asked for yet, or given back; `size` keeps a given-back preview's
    /// room.
    Unseen {
        size: Option<(u32, u32)>,
    },
    Loading {
        size: Option<(u32, u32)>,
    },
    /// Waiting to be asked for again after [`Outcome::Later`] or
    /// [`Outcome::Away`].
    Waiting {
        size: Option<(u32, u32)>,
        /// Whether that is because the page's device is away, so its card
        /// doesn't say a preview is being drawn.
        away: bool,
    },
    Ready {
        handle: iced::widget::image::Handle,
        size: (u32, u32),
        used: u64,
    },
    Unavailable,
    Failed(String),
}

impl State {
    fn size(&self) -> Option<(u32, u32)> {
        match *self {
            Self::Unseen { size } | Self::Loading { size } | Self::Waiting { size, .. } => size,
            Self::Ready { size, .. } => Some(size),
            Self::Unavailable | Self::Failed(_) => None,
        }
    }
}

struct Entry {
    state: State,
    /// Changes when the preview must be asked for again wherever it is
    /// drawn, so a card already near the viewport asks once more.
    sight: u64,
    /// Changes when this preview's presentation or sight number changes.
    revision: u64,
    /// How often it came back [`Outcome::Later`].
    later: u8,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            state: State::Unseen { size: None },
            sight: 0,
            revision: 0,
            later: 0,
        }
    }
}

/// A conversation's page previews.
#[derive(Default)]
pub(super) struct PagePreviews {
    entries: HashMap<Key, Entry>,
    sight: Rc<Sight>,
    clock: u64,
    version: u64,
}

/// What a card draws of its preview.
pub(super) enum Shown {
    Ready(iced::widget::image::Handle),
    /// Room for a preview on its way, as large as the one it will be, and
    /// whether it is being drawn, rather than read again after it was given
    /// back, or waiting for the page's device.
    Pending((u32, u32), bool),
    /// Only the mark that asks for it: a preview may yet be found, but none
    /// is promised, because this computer can't draw one or couldn't just
    /// now.
    Unpromised,
    Failed(String),
    Nothing,
}

impl PagePreviews {
    pub(super) fn version(&self) -> u64 {
        self.version
    }

    pub(super) fn revisions(&self, id: Uuid) -> [u64; 2] {
        // Both schemes matter because either can supply the card's initial size.
        [false, true].map(|dark| {
            self.entries
                .get(&(id, dark))
                .map_or(0, |entry| entry.revision)
        })
    }

    pub(super) fn interest(&self, id: Uuid, dark: bool) -> page_snapshot::Interest {
        let on_device = self.sight.on_device.borrow().get(&id).cloned();
        self.sight.visible.request(id, dark).kept(on_device)
    }

    pub(super) fn clear_sight(&self) {
        self.sight.visible.clear();
    }

    fn report_sight(&self, target: Target, shell: &mut Shell<'_, Message>) {
        Self::report_sight_from(&self.sight, target, shell);
    }

    fn report_sight_from(sight: &Sight, target: Target, shell: &mut Shell<'_, Message>) {
        sight.collecting.set(false);
        sight
            .visible
            .publish(&mut sight.frame.borrow_mut(), |((id, dark), _)| {
                shell.publish(action(Action::LoadPagePreview(target, id, dark)));
            });
    }

    /// Marks page `id`'s preview as asked for, as a visible card would.
    #[cfg(test)]
    pub(super) fn begin_for_test(&mut self, id: Uuid, dark: bool) -> bool {
        self.begin((id, dark))
    }

    /// Marks `key` as asked for, if it needs asking for, or as seen now.
    fn begin(&mut self, key: Key) -> bool {
        self.clock += 1;
        let entry = self.entries.entry(key).or_default();
        match entry.state {
            State::Unseen { size } => {
                entry.state = State::Loading { size };
                true
            }
            State::Ready { ref mut used, .. } => {
                *used = self.clock;
                false
            }
            State::Loading { .. }
            | State::Waiting { .. }
            | State::Unavailable
            | State::Failed(_) => false,
        }
    }

    /// Records what became of `key`, saying whether to ask for it again
    /// after [`RECHECK`].
    fn complete(&mut self, key: Key, outcome: Outcome) -> bool {
        let Some(entry) = self.entries.get_mut(&key) else {
            return false;
        };
        let State::Loading { size } = entry.state else {
            return false;
        };
        self.clock += 1;
        let mut again = false;
        entry.state = match outcome {
            Outcome::Ready { handle, size } => State::Ready {
                handle,
                size,
                used: self.clock,
            },
            Outcome::Later => {
                entry.later += 1;
                again = entry.later < TRIES;
                if again {
                    State::Waiting { size, away: false }
                } else {
                    State::Unavailable
                }
            }
            Outcome::Away => {
                again = true;
                State::Waiting { size, away: true }
            }
            Outcome::Unavailable => State::Unavailable,
            Outcome::OutOfSight => {
                entry.sight += 1;
                State::Unseen { size }
            }
            Outcome::Failed(reason) => State::Failed(reason),
        };
        entry.revision += 1;
        self.version = self.version.wrapping_add(1);
        if matches!(entry.state, State::Ready { .. }) {
            self.trim();
        }
        again
    }

    /// Lets `key`, which waited, be asked for again wherever its card is
    /// drawn.
    fn recheck(&mut self, key: Key) {
        if let Some(entry) = self.entries.get_mut(&key)
            && let State::Waiting { size, .. } = entry.state
        {
            entry.state = State::Unseen { size };
            entry.sight += 1;
            entry.revision += 1;
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Gives back the pixels of the least recently seen previews beyond
    /// [`READY`]. A preview given back keeps its room and is decoded again
    /// the next time its card comes near the viewport, rather than at once:
    /// were more than [`READY`] cards in view, each would give back the
    /// next.
    fn trim(&mut self) {
        let mut ready: Vec<(u64, Key)> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| match entry.state {
                State::Ready { used, .. } => Some((used, *key)),
                _ => None,
            })
            .collect();
        if ready.len() <= READY {
            return;
        }
        ready.sort_unstable();
        let mut changed = false;
        for (_, key) in &ready[..ready.len() - READY] {
            if let Some(entry) = self.entries.get_mut(key) {
                changed |= release(entry);
            }
        }
        if changed {
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Forgets every preview, drawn, refused or on its way, so each card
    /// asks again wherever it is drawn: the pane's device changed, and
    /// what was answered under the other is not this one's to show. A
    /// drawing still on its way finds its preview no longer loading.
    fn forget(&mut self) {
        if !self.entries.is_empty() {
            self.version = self.version.wrapping_add(1);
        }
        for entry in self.entries.values_mut() {
            entry.state = State::Unseen { size: None };
            entry.later = 0;
            entry.sight += 1;
            entry.revision += 1;
        }
    }

    /// Gives back every preview's pixels, while the conversation is hidden.
    /// Its cards ask again once they are seen.
    fn release_all(&mut self) {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            changed |= release(entry);
        }
        if changed {
            self.version = self.version.wrapping_add(1);
        }
    }

    /// The theme's other scheme can supply an initial size for this one.
    fn other_size(&self, key: Key) -> Option<(u32, u32)> {
        self.entries
            .get(&(key.0, !key.1))
            .and_then(|entry| entry.state.size())
    }

    fn shown(&self, key: Key) -> (Shown, u64) {
        let other = || self.other_size(key);
        let Some(entry) = self.entries.get(&key) else {
            return (unseen(None, other()), 0);
        };
        let shown = match &entry.state {
            State::Ready { handle, .. } => Shown::Ready(handle.clone()),
            State::Waiting { size, away: true } => match unseen(*size, other()) {
                Shown::Pending(room, _) => Shown::Pending(room, false),
                shown => shown,
            },
            State::Unseen { size }
            | State::Loading { size }
            | State::Waiting { size, away: false } => unseen(*size, other()),
            State::Unavailable => Shown::Nothing,
            State::Failed(reason) => Shown::Failed(reason.clone()),
        };
        (shown, entry.sight)
    }
}

/// Gives back `entry`'s pixels, keeping its room, if it has any.
fn release(entry: &mut Entry) -> bool {
    if let State::Ready { size, .. } = entry.state {
        entry.state = State::Unseen { size: Some(size) };
        entry.revision += 1;
        true
    } else {
        false
    }
}

/// What a card draws of a preview it isn't showing: one given back `size`
/// pixels, else one not drawn yet, perhaps as large as the theme's other
/// scheme's, `other`. The room stays while a preview the host couldn't
/// draw just now waits to be asked for again, so the card moves at most
/// once more.
fn unseen(size: Option<(u32, u32)>, other: Option<(u32, u32)>) -> Shown {
    match (size, other) {
        (Some(size), _) => Shown::Pending(size, false),
        (None, Some(other)) => Shown::Pending(other, true),
        (None, None) if page_snapshot::installed() => Shown::Pending(largest(), true),
        (None, None) => Shown::Unpromised,
    }
}

/// Starts drawing page `id`'s preview in the scheme `dark` says, for the
/// conversation `runtime` shows, if it needs drawing.
pub(super) fn load(runtime: &mut Runtime, id: Uuid, dark: bool) -> Task<Message> {
    let interest = runtime.page_previews.interest(id, dark);
    if !runtime.visible.load(Ordering::Relaxed)
        || !interest.in_view()
        || !runtime.page_previews.begin((id, dark))
    {
        return Task::none();
    }
    let target = runtime.target;
    cosmic::task::future(async move {
        let outcome = draw(interest).await;
        action(Action::PagePreviewLoaded(target, id, dark, outcome))
    })
}

/// Answers page `id`'s preview as one that can't be drawn here, for
/// `reason`, without drawing it: the page is kept on another computer.
pub(super) fn refuse(runtime: &mut Runtime, id: Uuid, dark: bool, reason: &str) -> Task<Message> {
    if !runtime.page_previews.begin((id, dark)) {
        return Task::none();
    }
    complete(runtime, id, dark, Outcome::Failed(reason.into()))
}

pub(super) fn complete(
    runtime: &mut Runtime,
    id: Uuid,
    dark: bool,
    outcome: Outcome,
) -> Task<Message> {
    if !runtime.page_previews.complete((id, dark), outcome) {
        return Task::none();
    }
    let target = runtime.target;
    cosmic::task::future(async move {
        tokio::time::sleep(RECHECK).await;
        action(Action::RecheckPagePreview(target, id, dark))
    })
}

pub(super) fn recheck(runtime: &mut Runtime, id: Uuid, dark: bool) {
    runtime.page_previews.recheck((id, dark));
}

/// Forgets a conversation's previews, as its pane's device changed.
pub(super) fn forget(runtime: &mut Runtime) {
    runtime.page_previews.forget();
}

/// Gives back a conversation's preview pixels while it is hidden.
pub(super) fn sync(runtime: &mut Runtime) {
    if !runtime.visible.load(Ordering::Relaxed) {
        runtime.page_previews.clear_sight();
        runtime.page_previews.release_all();
    }
}

async fn draw(interest: page_snapshot::Interest) -> Outcome {
    let image = match page_snapshot::preview(&interest).await {
        Preview::Image(image) => image,
        Preview::Later => return Outcome::Later,
        Preview::Away => return Outcome::Away,
        Preview::OutOfSight => return Outcome::OutOfSight,
        Preview::Unavailable => return Outcome::Unavailable,
        Preview::Failed(reason) => return Outcome::Failed(reason),
    };
    let Some(drawn) = cagents_browser::snapshot::png_size(&image) else {
        return Outcome::Later;
    };
    let bound = largest();
    let kept = interest.clone();
    let decoded = images::run_worker(move || {
        interest.in_view().then(|| {
            images::decode_handle(
                &image,
                images::budget(),
                Some(bound),
                cagents_browser::protocol::MAX_SNAPSHOT_IMAGE,
                images::DecodeAdmission::Wait,
            )
        })
    })
    .await;
    match decoded {
        Ok(Some(images::Loaded::Ready(handle))) => Outcome::Ready {
            handle,
            size: drawn,
        },
        Ok(None) => Outcome::OutOfSight,
        Ok(Some(images::Loaded::Deferred(_))) | Err(_) => Outcome::Later,
        // A kept image that doesn't decode is drawn again.
        Ok(Some(images::Loaded::Unavailable | images::Loaded::Failed(_))) => {
            let _ = tokio::task::spawn_blocking(move || page_snapshot::forget(&kept)).await;
            Outcome::Later
        }
    }
}

impl Runtime {
    /// The transcript's column: it reports which page previews are in sight,
    /// and starts shaping the long text of rows mounted around the viewport
    /// before they scroll into view, after the requests of those in it.
    pub(super) fn observe_page_cards<'a>(
        &'a self,
        rows: Vec<virtualized::Row<'a, Message>>,
        window: virtualized::Window,
    ) -> Element<'a, Message> {
        virtualized::observed_column(
            rows,
            window,
            || {
                self.page_previews.sight.collecting.set(true);
                flow_layout::begin_redraw(self.target);
            },
            Some(selectable_prose::prepare_nearby),
            |shell| {
                self.page_previews.report_sight(self.target, shell);
                flow_layout::publish_nearby(shell);
            },
        )
    }

    /// Like [`Self::observe_page_cards`], backed by a cached shared descriptor
    /// table and monotonic [`virtualized::DescriptorStamp`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn observe_page_cards_shared<'a>(
        &'a self,
        descriptors: std::rc::Rc<Vec<virtualized::Descriptor>>,
        stamp: virtualized::DescriptorStamp,
        window: virtualized::Window,
        build: impl Fn(usize, u64) -> Element<'a, Message> + 'a,
    ) -> Element<'a, Message> {
        let sight_before = self.page_previews.sight.clone();
        let sight_after = self.page_previews.sight.clone();
        let target = self.target;
        virtualized::observed_shared_column(
            descriptors,
            stamp,
            window,
            build,
            move || {
                sight_before.collecting.set(true);
                flow_layout::begin_redraw(target);
            },
            Some(selectable_prose::prepare_nearby),
            move |shell| {
                PagePreviews::report_sight_from(&sight_after, target, shell);
                flow_layout::publish_nearby(shell);
            },
        )
    }

    /// Layout-side companion for a retained main transcript column whose
    /// mounted `'static` row elements are stored in the column's `Tree` state.
    pub(super) fn observe_page_cards_retained_shared<'a>(
        &'a self,
        descriptors: std::rc::Rc<Vec<virtualized::Descriptor>>,
        stamp: virtualized::DescriptorStamp,
        window: virtualized::Window,
        build: impl Fn(usize, u64) -> virtualized::BuiltRow<'a, Message> + 'a,
    ) -> Element<'a, Message> {
        let sight_before = self.page_previews.sight.clone();
        let sight_after = self.page_previews.sight.clone();
        let target = self.target;
        virtualized::observed_retained_shared_column(
            descriptors,
            stamp,
            window,
            build,
            move || {
                sight_before.collecting.set(true);
                flow_layout::begin_redraw(target);
            },
            Some(selectable_prose::prepare_nearby),
            move |shell| {
                PagePreviews::report_sight_from(&sight_after, target, shell);
                flow_layout::publish_nearby(shell);
            },
        )
    }

    /// `'static` passive companion for a retained main transcript column kept
    /// inside `RetainedSubtree::State`.
    pub(super) fn observe_page_cards_passive_shared(
        &self,
        descriptors: std::rc::Rc<Vec<virtualized::Descriptor>>,
        stamp: virtualized::DescriptorStamp,
        window: virtualized::Window,
    ) -> Element<'static, Message> {
        let sight_before = self.page_previews.sight.clone();
        let sight_after = self.page_previews.sight.clone();
        let target = self.target;
        virtualized::observed_passive_shared_column(
            descriptors,
            stamp,
            window,
            move || {
                sight_before.collecting.set(true);
                flow_layout::begin_redraw(target);
            },
            Some(selectable_prose::prepare_nearby),
            move |shell| {
                PagePreviews::report_sight_from(&sight_after, target, shell);
                flow_layout::publish_nearby(shell);
            },
        )
    }

    /// What page `shown`'s card draws of its preview, with the mark that asks
    /// for it. In a device's window, the page is the device's to send.
    pub(super) fn page_preview(
        &self,
        shown: &crate::artifact::Shown,
    ) -> (Shown, Option<Element<'static, Message>>) {
        let dark = cosmic::theme::is_dark();
        let (preview, sight) = self.page_previews.shown((shown.id, dark));
        let mark = match preview {
            Shown::Failed(_) | Shown::Nothing => None,
            _ => Some(Element::new(Mark {
                viewport: self.page_previews.sight.clone(),
                key: (shown.id, dark),
                sight,
                on_device: crate::device::selected().map(|device| {
                    Arc::new(DevicePage {
                        device: device.name.clone(),
                        path: shown.path.clone(),
                    })
                }),
            })),
        };
        (preview, mark)
    }
}

/// The preview's pixels, as large as the page was laid out at most.
pub(super) fn image(handle: iced::widget::image::Handle) -> Element<'static, Message> {
    images::preview::image_within(handle, most())
}

/// The room a preview `size` pixels takes once drawn.
pub(super) fn room(size: (u32, u32)) -> Element<'static, Message> {
    images::preview::room_within(size.0, size.1, most())
}

/// Marks report during a redraw; the transcript publishes the whole frame
/// after visiting its intersecting rows. An evicted row gets no hide event.
#[derive(Default)]
struct Sight {
    frame: RefCell<Vec<(Key, u64)>>,
    collecting: Cell<bool>,
    visible: page_snapshot::Visibility,
    /// Where the device whose window this is keeps the pages seen.
    on_device: RefCell<HashMap<Uuid, Arc<DevicePage>>>,
}

impl Drop for PagePreviews {
    fn drop(&mut self) {
        self.clear_sight();
    }
}

struct Mark {
    viewport: Rc<Sight>,
    key: Key,
    sight: u64,
    on_device: Option<Arc<DevicePage>>,
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Mark {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(1.0), Length::Fixed(1.0))
    }

    fn layout(
        &mut self,
        _: &mut Tree,
        _: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, 1.0, 1.0)
    }

    fn draw(
        &self,
        _: &Tree,
        _: &mut cosmic::Renderer,
        _: &cosmic::Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
    }

    fn update(
        &mut self,
        _: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _: mouse::Cursor,
        _: &cosmic::Renderer,
        _: &mut dyn Clipboard,
        _: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if self.viewport.collecting.get()
            && matches!(
                event,
                Event::Window(iced::window::Event::RedrawRequested(_))
            )
        {
            let bounds = layout.bounds();
            // The column already excludes wholly hidden rows. The marker
            // follows the card itself, so an open detail below it can't keep
            // its preview in the queue after the card has scrolled past.
            if bounds.y >= viewport.y && viewport.distance(bounds.position()) <= ANTICIPATE {
                let mut frame = self.viewport.frame.borrow_mut();
                let request = (self.key, self.sight);
                if !frame.contains(&request) {
                    frame.push(request);
                    if let Some(page) = &self.on_device {
                        self.viewport
                            .on_device
                            .borrow_mut()
                            .insert(self.key.0, page.clone());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Outcome {
        Outcome::Ready {
            handle: iced::widget::image::Handle::from_rgba(2, 1, vec![0; 8]),
            size: (1440, 600),
        }
    }

    #[test]
    fn a_preview_is_asked_for_once_and_drawn_when_it_arrives() {
        let mut previews = PagePreviews::default();
        let key = (Uuid::from_u128(1), false);
        assert!(previews.begin(key));
        assert!(!previews.begin(key), "one request at a time");
        let revision = previews.revisions(key.0);
        previews.complete(key, ready());
        assert_ne!(previews.revisions(key.0), revision, "the card draws it");
        assert!(matches!(previews.shown(key).0, Shown::Ready(_)));
        assert!(
            !previews.begin(key),
            "a drawn preview isn't asked for again"
        );
        // The other scheme is a preview of its own.
        assert!(previews.begin((key.0, true)));
    }

    #[test]
    fn a_failed_preview_says_why_and_isn_t_asked_for_again() {
        let mut previews = PagePreviews::default();
        let key = (Uuid::from_u128(1), false);
        previews.begin(key);
        previews.complete(key, Outcome::Failed("The page took too long".into()));
        assert!(
            matches!(previews.shown(key).0, Shown::Failed(reason) if reason == "The page took too long")
        );
        assert!(!previews.begin(key));
        // An answer nothing asked for is dropped.
        let other = (Uuid::from_u128(2), false);
        previews.complete(other, ready());
        assert!(!matches!(previews.shown(other).0, Shown::Ready(_)));
    }

    #[test]
    fn previews_seen_longest_ago_give_their_pixels_back_and_keep_their_room() {
        let mut previews = PagePreviews::default();
        let keys: Vec<Key> = (0..=READY as u128)
            .map(|n| (Uuid::from_u128(n), false))
            .collect();
        for key in &keys {
            previews.begin(*key);
            previews.complete(*key, ready());
        }
        let (oldest, sight) = previews.shown(keys[0]);
        assert!(matches!(oldest, Shown::Pending((1440, 600), false)));
        // Asking at once would give back the next, and so on, were more
        // cards than that in view; it is asked for when next seen.
        assert_eq!(sight, 0, "its card doesn't ask again at once");
        assert!(
            keys[1..]
                .iter()
                .all(|key| matches!(previews.shown(*key).0, Shown::Ready(_)))
        );
        assert!(previews.begin(keys[0]), "seen again, it is drawn again");
        // A hidden conversation keeps none.
        previews.release_all();
        assert!(
            keys.iter()
                .all(|key| !matches!(previews.shown(*key).0, Shown::Ready(_)))
        );
    }

    #[test]
    fn a_preview_not_drawn_just_now_is_asked_for_later_a_few_times() {
        let mut previews = PagePreviews::default();
        let key = (Uuid::from_u128(1), false);
        for _ in 1..TRIES {
            assert!(previews.begin(key));
            assert!(previews.complete(key, Outcome::Later), "asked for again");
            assert!(!previews.begin(key), "not before it is time");
            assert!(
                matches!(
                    previews.shown(key).0,
                    Shown::Pending(_, true) | Shown::Unpromised
                ),
                "it keeps whatever room it had meanwhile"
            );
            let sight = previews.shown(key).1;
            previews.recheck(key);
            assert_eq!(previews.shown(key).1, sight + 1, "its card asks again");
        }
        assert!(previews.begin(key));
        assert!(!previews.complete(key, Outcome::Later));
        assert!(matches!(previews.shown(key).0, Shown::Nothing));
    }

    #[test]
    fn a_preview_whose_device_is_away_is_asked_for_until_it_is_back() {
        let mut previews = PagePreviews::default();
        let key = (Uuid::from_u128(1), false);
        for _ in 0..=TRIES {
            assert!(previews.begin(key));
            assert!(previews.complete(key, Outcome::Away), "asked for again");
            assert!(!previews.begin(key), "not before it is time");
            assert!(
                matches!(
                    previews.shown(key).0,
                    Shown::Pending(_, false) | Shown::Unpromised
                ),
                "its card doesn't say it is being drawn"
            );
            previews.recheck(key);
        }
        // None of those was one of its tries.
        assert!(previews.begin(key));
        assert!(previews.complete(key, Outcome::Later));
    }

    #[test]
    fn a_skipped_request_rearms_its_card_without_spending_a_retry() {
        let mut previews = PagePreviews::default();
        let key = (Uuid::from_u128(1), false);
        for sight in 1..=u64::from(TRIES) {
            assert!(previews.begin(key));
            let before = previews.revisions(key.0);
            assert!(!previews.complete(key, Outcome::OutOfSight));
            assert_eq!(previews.shown(key).1, sight);
            assert_ne!(previews.revisions(key.0), before);
        }
        assert!(previews.begin(key));
        assert!(previews.complete(key, Outcome::Later));
    }

    #[test]
    fn a_theme_change_keeps_the_room_of_the_preview_in_the_other_scheme() {
        let mut previews = PagePreviews::default();
        let light = (Uuid::from_u128(1), false);
        let before = previews.revisions(light.0);
        previews.begin(light);
        previews.complete(light, ready());
        assert_ne!(previews.revisions(light.0), before);
        assert!(matches!(
            previews.shown((light.0, true)).0,
            Shown::Pending((1440, 600), true)
        ));
    }
}
