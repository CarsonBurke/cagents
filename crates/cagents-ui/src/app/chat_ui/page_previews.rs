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
use crate::page_snapshot::{self, Preview};
use uuid::Uuid;

/// Decoded previews a conversation keeps. The least recently seen beyond
/// these give their pixels back and are decoded again if they are reached.
const READY: usize = 6;
/// How far outside the viewport a card starts loading its preview, so it is
/// usually drawn before it is reached.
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

/// What became of a preview asked for.
#[derive(Clone)]
pub enum Outcome {
    Ready {
        handle: iced::widget::image::Handle,
        size: (u32, u32),
    },
    /// The image memory is spoken for: it is asked for again when its card
    /// is next seen.
    Deferred,
    Unavailable,
    Failed(String),
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { size, .. } => write!(formatter, "Ready({}x{})", size.0, size.1),
            Self::Deferred => formatter.write_str("Deferred"),
            Self::Unavailable => formatter.write_str("Unavailable"),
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
    Ready {
        handle: iced::widget::image::Handle,
        size: (u32, u32),
        used: u64,
    },
    Unavailable,
    Failed(String),
}

struct Entry {
    state: State,
    /// Changes when the preview must be asked for again wherever it is
    /// drawn, so a card already near the viewport asks once more.
    sight: u64,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            state: State::Unseen { size: None },
            sight: 0,
        }
    }
}

/// A conversation's page previews.
#[derive(Default)]
pub(super) struct PagePreviews {
    entries: HashMap<Key, Entry>,
    /// Changes whenever any preview draws differently.
    version: u64,
    clock: u64,
}

/// What a card draws of its preview.
pub(super) enum Shown {
    Ready(iced::widget::image::Handle),
    /// Room for a preview on its way, as large as the one it will be.
    Pending((u32, u32)),
    /// Only the mark that asks for it: a preview may yet be found here, but
    /// this computer can't draw one, so none is promised.
    Unpromised,
    Failed(String),
    Nothing,
}

impl PagePreviews {
    pub(super) fn version(&self) -> u64 {
        self.version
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
            State::Loading { .. } | State::Unavailable | State::Failed(_) => false,
        }
    }

    fn complete(&mut self, key: Key, outcome: Outcome) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        let State::Loading { size } = entry.state else {
            return;
        };
        self.clock += 1;
        entry.state = match outcome {
            Outcome::Ready { handle, size } => State::Ready {
                handle,
                size,
                used: self.clock,
            },
            Outcome::Deferred => State::Unseen { size },
            Outcome::Unavailable => State::Unavailable,
            Outcome::Failed(reason) => State::Failed(reason),
        };
        self.version += 1;
        self.trim();
    }

    /// Gives back the pixels of the least recently seen previews beyond
    /// [`READY`].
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
        for (_, key) in &ready[..ready.len() - READY] {
            if let Some(entry) = self.entries.get_mut(key)
                && let State::Ready { size, .. } = entry.state
            {
                entry.state = State::Unseen { size: Some(size) };
                entry.sight += 1;
            }
        }
    }

    fn shown(&self, key: Key) -> (Shown, u64) {
        let Some(entry) = self.entries.get(&key) else {
            return (unseen(None), 0);
        };
        let shown = match &entry.state {
            State::Ready { handle, .. } => Shown::Ready(handle.clone()),
            State::Unseen { size } | State::Loading { size } => unseen(*size),
            State::Unavailable => Shown::Nothing,
            State::Failed(reason) => Shown::Failed(reason.clone()),
        };
        (shown, entry.sight)
    }
}

fn unseen(size: Option<(u32, u32)>) -> Shown {
    match size {
        Some(size) => Shown::Pending(size),
        None if page_snapshot::installed() => Shown::Pending(largest()),
        None => Shown::Unpromised,
    }
}

/// Starts drawing page `id`'s preview in the scheme `dark` says, for the
/// conversation `runtime` shows, if it needs drawing.
pub(super) fn load(runtime: &mut Runtime, id: Uuid, dark: bool) -> Task<Message> {
    if !runtime.visible.load(Ordering::Relaxed) || !runtime.page_previews.begin((id, dark)) {
        return Task::none();
    }
    let target = runtime.target;
    cosmic::task::future(async move {
        let outcome = draw(id, dark).await;
        action(Action::PagePreviewLoaded(target, id, dark, outcome))
    })
}

pub(super) fn complete(runtime: &mut Runtime, id: Uuid, dark: bool, outcome: Outcome) {
    runtime.page_previews.complete((id, dark), outcome);
}

async fn draw(id: Uuid, dark: bool) -> Outcome {
    // Drawing a page waits on the snapshot host for seconds, so it doesn't
    // hold an image worker; only decoding its image does.
    let preview = tokio::task::spawn_blocking(move || page_snapshot::preview(id, dark))
        .await
        .unwrap_or_else(|_| Preview::Failed("Drawing the preview stopped".into()));
    let image = match preview {
        Preview::Image(image) => image,
        Preview::Unavailable => return Outcome::Unavailable,
        Preview::Failed(reason) => return Outcome::Failed(reason),
    };
    let Some(drawn) = cagents_browser::snapshot::png_size(&image) else {
        return Outcome::Failed("The preview isn't an image".into());
    };
    let bound = largest();
    let decoded = images::run_worker(move || {
        images::decode_handle(
            &image,
            images::budget(),
            Some(bound),
            cagents_browser::protocol::MAX_SNAPSHOT_IMAGE,
            images::DecodeAdmission::Wait,
        )
    })
    .await;
    match decoded {
        Ok(images::Loaded::Ready(handle)) => Outcome::Ready {
            handle,
            size: drawn,
        },
        Ok(images::Loaded::Deferred(_)) => Outcome::Deferred,
        Ok(images::Loaded::Unavailable) => Outcome::Failed("The preview couldn't be read".into()),
        Ok(images::Loaded::Failed(reason)) | Err(reason) => Outcome::Failed(reason),
    }
}

impl Runtime {
    /// What page `shown`'s card draws of its preview, with the mark that asks
    /// for it. A device's pages are kept on the device, where this window
    /// draws none.
    pub(super) fn page_preview(
        &self,
        shown: &crate::artifact::Shown,
    ) -> (Shown, Option<Element<'static, Message>>) {
        if crate::device::is_remote() {
            return (Shown::Nothing, None);
        }
        let dark = cosmic::theme::is_dark();
        let (preview, sight) = self.page_previews.shown((shown.id, dark));
        let mark = match preview {
            Shown::Failed(_) | Shown::Nothing => None,
            _ => Some(sighted(self.target, shown.id, dark, sight)),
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

/// Asks for page `id`'s preview whenever its card comes near the viewport,
/// and again wherever it is drawn when `sight` changes.
fn sighted(target: Target, id: Uuid, dark: bool, sight: u64) -> Element<'static, Message> {
    iced::widget::sensor(iced::widget::Space::new().width(1).height(1))
        .key((id, dark, sight))
        .anticipate(ANTICIPATE)
        .on_show(move |_| action(Action::LoadPagePreview(target, id, dark)))
        // Leaving the viewport is what lets coming back ask again.
        .on_hide(action(Action::FigureOutOfSight))
        .into()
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
        let version = previews.version();
        previews.complete(key, ready());
        assert_ne!(previews.version(), version, "the card draws it");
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
        assert!(matches!(oldest, Shown::Pending((1440, 600))));
        assert_eq!(sight, 1, "its card asks for it again where it is drawn");
        assert!(
            keys[1..]
                .iter()
                .all(|key| matches!(previews.shown(*key).0, Shown::Ready(_)))
        );
        assert!(previews.begin(keys[0]), "seen again, it is drawn again");
    }

    #[test]
    fn a_preview_without_memory_is_asked_for_when_next_seen() {
        let mut previews = PagePreviews::default();
        let key = (Uuid::from_u128(1), false);
        previews.begin(key);
        previews.complete(key, Outcome::Deferred);
        assert!(previews.begin(key));
    }
}
