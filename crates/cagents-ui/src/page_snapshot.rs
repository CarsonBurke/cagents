//! Previews of the pages agents show (#7398): each kept page is drawn once,
//! by a CEF host of its own, and the image is kept in this instance's cache
//! for the conversation's card to show.
//!
//! The page is the agent's, so it never runs in this process, Servo or not.
//! The snapshot host is `cagents-browser` started with
//! [`wire::SNAPSHOT_ROLE`]: Chromium's sandbox is on, it has no network, no
//! display and no profile on disk, and it draws one page at a time (see
//! `crates/cagents-browser/src/host/snapshot.rs`). It runs at a lower
//! priority, starts with the first page that needs drawing and stops once
//! none has for a minute. Every lane uses it where it is installed beside
//! this executable; where it isn't, a card shows a preview drawn before, if
//! there is one, and otherwise none.
//!
//! Of the cards still in sight, the newest request is drawn first. A
//! request whose preview was drawn while it waited is answered from the cache.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::SystemTime,
};

use cagents::companion::Product;
use cagents_browser::protocol::SnapshotView;
use uuid::Uuid;

#[cfg(target_os = "linux")]
mod draw;

/// The width a page is laid out at for its preview, in CSS pixels: about a
/// transcript's width.
pub const WIDTH: u32 = 720;
/// The most of a page's height a preview shows, in CSS pixels: the top of a
/// report, its headline numbers and first chart.
pub const MAX_HEIGHT: u32 = 405;
/// Image pixels per CSS pixel, so a preview is sharp on a high-density
/// screen and on another device's.
pub const SCALE: f32 = 2.0;

/// How a preview is drawn: the layout above, in the color scheme of the
/// conversation's theme.
pub fn view(dark: bool) -> SnapshotView {
    SnapshotView {
        width: WIDTH,
        max_height: MAX_HEIGHT,
        scale: SCALE,
        dark,
    }
}

/// Bumped when previews already drawn should be drawn again.
const VERSION: u32 = 1;

/// What became of a page's preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    /// The PNG image of the page.
    Image(Vec<u8>),
    /// No preview can be drawn here, and none was drawn before: the card
    /// shows none and says nothing of it.
    Unavailable,
    /// The page couldn't be drawn, for the reason given, which the card
    /// says. It isn't drawn again until the app restarts.
    Failed(String),
    /// The snapshot host couldn't draw it just now; asking later may.
    Later,
    /// The card scrolled away before this request could start.
    OutOfSight,
}

type Seen = ((Uuid, bool), u64);

/// A coherent snapshot of one transcript's visible preview requests. The
/// sight number also tells the UI when a card was rearmed for another read.
#[derive(Default)]
pub(crate) struct Visibility(Arc<Mutex<Vec<Seen>>>);

impl Visibility {
    pub(crate) fn publish(&self, seen: &mut Vec<Seen>, mut entered: impl FnMut(Seen)) {
        let mut visible = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &request in seen.iter() {
            if !visible.contains(&request) {
                entered(request);
            }
        }
        std::mem::swap(&mut *visible, seen);
        seen.clear();
    }

    pub(crate) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn request(&self, id: Uuid, dark: bool) -> Interest {
        Interest {
            visible: Arc::downgrade(&self.0),
            key: (id, dark),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Interest {
    visible: Weak<Mutex<Vec<Seen>>>,
    key: (Uuid, bool),
}

impl Interest {
    pub(crate) fn in_view(&self) -> bool {
        self.visible.upgrade().is_some_and(|visible| {
            visible
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|&(key, _)| key == self.key)
        })
    }
}

/// Page `id`'s preview in the color scheme `dark` says: the image drawn
/// before, or one drawn now.
pub(crate) async fn preview(interest: &Interest) -> Preview {
    let (id, dark) = interest.key;
    let view = view(dark);
    let cached_interest = interest.clone();
    let known = tokio::task::spawn_blocking(move || {
        if !cached_interest.in_view() {
            return Some(Preview::OutOfSight);
        }
        known(id, view)
    })
    .await
    .unwrap_or(Some(Preview::Later));
    match known {
        Some(known) => known,
        #[cfg(target_os = "linux")]
        None => draw::draw(interest).await,
        // `known` says a preview can't be drawn where no host is installed.
        #[cfg(not(target_os = "linux"))]
        None => Preview::Unavailable,
    }
}

/// Removes page `id`'s kept preview in the scheme `dark` says, as one that
/// couldn't be read, so it is drawn again.
pub fn forget(id: Uuid, dark: bool) {
    if let Some(path) = cache_path(id, view(dark)) {
        let _ = std::fs::remove_file(path);
    }
}

/// Whether the snapshot host is installed beside this executable. It is
/// handed pages over a Linux socket pair in sealed memfds, so previews are
/// drawn only on Linux.
pub fn installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        cfg!(target_os = "linux")
            && Product::Browser
                .beside_current()
                .is_ok_and(|program| program.is_file())
    })
}

/// What is known of page `id`'s preview with `view` without drawing it: the
/// image kept before, why it couldn't be drawn, or that it can't be drawn
/// here. Nothing when it is to be drawn.
fn known(id: Uuid, view: SnapshotView) -> Option<Preview> {
    if let Some(image) = cache_path(id, view).as_deref().and_then(cached) {
        return Some(Preview::Image(image));
    }
    if let Some(reason) = failures().get(&(id, view.dark)) {
        return Some(Preview::Failed(reason.clone()));
    }
    (!installed()).then_some(Preview::Unavailable)
}

/// The preview kept at `path`, marked as shown now so the cache keeps it
/// longest.
fn cached(path: &Path) -> Option<Vec<u8>> {
    let image = std::fs::read(path).ok()?;
    cagents_browser::snapshot::png_size(&image)?;
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(image)
}

/// The pages that couldn't be drawn this run, by page and scheme.
fn failures() -> std::sync::MutexGuard<'static, HashMap<(Uuid, bool), String>> {
    static FAILURES: OnceLock<Mutex<HashMap<(Uuid, bool), String>>> = OnceLock::new();
    FAILURES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cache_directory() -> Option<PathBuf> {
    Some(
        cagents::instance::project_dirs()?
            .cache_dir()
            .join("artifact-previews"),
    )
}

/// Where page `id`'s preview drawn with `view` is kept.
fn cache_path(id: Uuid, view: SnapshotView) -> Option<PathBuf> {
    Some(cache_directory()?.join(cache_name(id, view)))
}

fn cache_name(id: Uuid, view: SnapshotView) -> String {
    format!(
        "{}-v{VERSION}-{}x{}@{}-{}.png",
        id.as_hyphenated(),
        view.width,
        view.max_height,
        (view.scale * 100.0).round() as u32,
        if view.dark { "dark" } else { "light" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_kept_apart_by_page_layout_and_scheme() {
        let id = Uuid::from_u128(0x2a);
        let light = cache_name(id, view(false));
        assert_eq!(
            light,
            "00000000-0000-0000-0000-00000000002a-v1-720x405@200-light.png"
        );
        assert_ne!(light, cache_name(id, view(true)));
        assert_ne!(light, cache_name(Uuid::from_u128(0x2b), view(false)));
        let wider = SnapshotView {
            width: 900,
            ..view(false)
        };
        assert_ne!(light, cache_name(id, wider));
    }
}
