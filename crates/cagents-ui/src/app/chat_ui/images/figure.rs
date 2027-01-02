//! Images an answer's Markdown shows, such as `![Mockup](/var/tmp/mockup.png)`.
//!
//! A local image is drawn inline as a preview, the way an attached image is.
//! It is read and decoded on an image worker, within the same admission and
//! size limits, only once its place in the transcript comes near the
//! viewport. A decoded preview is kept per conversation and checked against
//! the file's modification time and length when it is seen again, and when a
//! turn finishes, so a refresh or a streaming answer draws the pixels it
//! already has, and a file rewritten under the same name is decoded afresh.
//!
//! A device window's images are files on the device. Its daemon reports their
//! stamps for all the images that come into view together, in one request,
//! and only the files whose stamp changed are read again.
//!
//! Web images are never fetched: that would reveal the conversation to
//! whichever host an answer names and spend the network on it. One on GitHub
//! at a full commit, as a pull request's pictures are, is read from the
//! conversation's own repository on this computer when that holds the commit.
//! Other web images, and local images that cannot be shown, keep a compact
//! link to their source.

use super::preview::Kind;
use super::*;
use iced::advanced::image::Id;
use std::time::Instant;

mod sight;

/// Decoded previews a conversation keeps. The least recently seen beyond
/// these give their pixels back and are decoded again if they are reached.
const READY: usize = 24;
/// How long a preview is trusted before seeing it again checks its file.
const REVALIDATE: Duration = Duration::from_secs(2);
/// The same for a file on a device, which its daemon is asked about.
const REVALIDATE_DEVICE: Duration = Duration::from_secs(10);
/// How long the images coming into view are gathered into one request to a
/// device's daemon: a frame's sightings arrive together.
const GATHER: Duration = Duration::from_millis(16);
/// How long an image that could not be shown waits before another look, for
/// a file an agent links before writing it.
pub(in crate::app::chat_ui) const RETRY: Duration = Duration::from_secs(5);
/// How far outside the viewport an image starts loading.
const ANTICIPATE: f32 = 600.0;

/// An image a transcript names. A child conversation's relative paths have no
/// verified working directory, so the same text names a different image there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    url: markdown::Uri,
    child: bool,
}

/// What identifies the contents of the file a preview was decoded from.
pub type Stamp = crate::device_service::FileStamp;

/// Why a local image shows as a link rather than a preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Missing,
    Unreadable,
    NotImage,
    /// The repository holds it, but it is too large to show here.
    TooLarge,
    Unavailable,
    /// The conversation is on another computer, whose files this window
    /// doesn't read yet.
    Elsewhere,
}

impl Reason {
    fn label(self) -> &'static str {
        match self {
            Self::Missing => "File not found",
            Self::Unreadable => "Can't read the file",
            Self::NotImage => "Not a supported image",
            Self::TooLarge => "Too large to preview",
            Self::Unavailable => "Can't preview",
            Self::Elsewhere => "Not shown in this window",
        }
    }
}

/// What a worker found for one request.
#[derive(Clone)]
pub enum Outcome {
    /// The file still has the stamp of the preview already shown.
    Unchanged,
    Ready {
        handle: iced::widget::image::Handle,
        /// The file it was read from; none for one read from a commit.
        path: Option<PathBuf>,
        stamp: Option<Stamp>,
    },
    Failed {
        reason: Reason,
        detail: String,
        stamp: Option<Stamp>,
    },
    Deferred(Pressure),
}

#[cfg(test)]
impl Outcome {
    pub(in crate::app) fn ready_for_test() -> Self {
        Self::Ready {
            handle: iced::widget::image::Handle::from_rgba(2, 1, vec![0; 8]),
            path: Some("/var/tmp/mockup.png".into()),
            stamp: None,
        }
    }
}

enum State {
    /// Not loaded yet, or released; `size` keeps a released preview's room.
    Unseen {
        size: Option<(u32, u32)>,
    },
    Loading {
        size: Option<(u32, u32)>,
    },
    Ready {
        handle: iced::widget::image::Handle,
        path: Option<PathBuf>,
        stamp: Option<Stamp>,
        checked: Instant,
    },
    Failed {
        reason: Reason,
        detail: String,
        /// The file a supported image could not be decoded from, so a look
        /// again reads it only once it changes.
        stamp: Option<Stamp>,
        at: Instant,
    },
    /// Waiting for image memory another preview holds.
    Waiting {
        size: Option<(u32, u32)>,
    },
}

struct Entry {
    key: Key,
    kind: Kind,
    state: State,
    /// The request whose answer is awaited; answers to any other are stale.
    attempt: u64,
    /// A check of a shown preview or failure is in flight.
    checking: bool,
    used: u64,
    /// The last redraw that found it in sight, as [`Store::frame`] counts them.
    seen: u64,
    /// Changes when the image must be asked for again wherever it is drawn,
    /// so a mark already near the viewport asks once more.
    sight: u64,
    /// A turn finished since the preview was last checked, so the next sight
    /// checks it however recently it was.
    stale: bool,
    /// Read from a device that keeps stamps, when it couldn't give this
    /// file's: it is asked about again, as a stamped preview would be.
    unstamped: bool,
    /// Only links and paths name it, so nothing says when it can't be shown,
    /// and it is looked for again only when it comes back into view.
    mentioned: bool,
}

#[derive(Default)]
struct Store {
    entries: HashMap<u64, Entry>,
    ids: HashMap<Key, u64>,
    next: u64,
    /// The working directory and device the entries were read under, and
    /// whether the pane was on another device than the window's primary,
    /// whose answer refuses every image instead.
    origin: Option<(PathBuf, Option<String>, Option<String>)>,
    /// Changes whenever what any image draws changes.
    version: u64,
    tick: u64,
    /// How often the transcript was redrawn.
    frame: u64,
    /// The pictures waiting for memory.
    short: Vec<sight::Short>,
    /// A picture somewhere, in a viewer or in any pane, lacks memory that one
    /// here could give it once out of sight.
    wanted: bool,
    /// The conversation was hidden when last synced.
    hidden: bool,
    /// Device images waiting to be asked about together.
    probes: Vec<Probe>,
}

impl Store {
    fn id(&mut self, key: Key) -> u64 {
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }
        self.next += 1;
        let id = self.next;
        self.ids.insert(key.clone(), id);
        self.entries.insert(
            id,
            Entry {
                kind: Kind::of(&key.url),
                key,
                state: State::Unseen { size: None },
                attempt: 0,
                checking: false,
                used: 0,
                seen: 0,
                sight: 0,
                stale: false,
                unstamped: false,
                mentioned: false,
            },
        );
        id
    }

    fn changed(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    /// Gives back the pixels of the least recently seen previews beyond
    /// [`READY`]. A released preview keeps its room and is decoded again the
    /// next time it comes near the viewport, rather than at once: were more
    /// than [`READY`] previews in view, each would release the next.
    fn trim(&mut self) {
        let mut ready: Vec<(u64, u64)> = self
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.state, State::Ready { .. }))
            .map(|(id, entry)| (entry.used, *id))
            .collect();
        if ready.len() <= READY {
            return;
        }
        ready.sort_unstable();
        for (_, id) in &ready[..ready.len() - READY] {
            release(self.entries.get_mut(id).expect("listed entry"));
        }
        self.changed();
    }
}

fn size(handle: &iced::widget::image::Handle) -> Option<(u32, u32)> {
    match handle {
        iced::widget::image::Handle::Rgba { width, height, .. } => Some((*width, *height)),
        _ => None,
    }
}

fn release(entry: &mut Entry) {
    if let State::Ready { handle, .. } = &entry.state {
        entry.state = State::Unseen { size: size(handle) };
        entry.checking = false;
        entry.attempt = entry.attempt.wrapping_add(1);
    }
}

/// Makes any answer in flight for `entry` stale, and asks for it again
/// wherever it is drawn.
fn unanswered(entry: &mut Entry) {
    entry.checking = false;
    entry.attempt = entry.attempt.wrapping_add(1);
    entry.sight = entry.sight.wrapping_add(1);
}

/// What an image needs once a worker's answer is recorded.
enum Next {
    Nothing,
    /// To load once memory other pictures hold is given back.
    Wait(Pressure),
    /// To be looked at again after [`RETRY`], should it still be in view.
    Recheck,
}

/// A conversation's Markdown images.
#[derive(Clone, Default)]
pub(in crate::app) struct Figures(Arc<std::sync::Mutex<Store>>);

/// What one request asks a worker to do.
#[derive(Clone)]
struct Request {
    url: markdown::Uri,
    attempt: u64,
    known: Option<Stamp>,
}

/// A device image whose stamp its daemon is asked for before it is read.
#[derive(Clone)]
struct Probe {
    id: u64,
    request: Request,
}

/// What a device's daemon said of one [`Probe`].
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    /// The file still has the stamp of what is shown.
    Unchanged,
    /// The file is to be read, and recorded under this stamp, taken before
    /// it is read so that a write in between is found the next time.
    Read(Option<Stamp>),
    /// The device couldn't say: the file is read with no stamp, and asked
    /// about again later.
    Unanswered,
}

/// A device image's [`Found`], for the request it answers.
#[derive(Clone)]
pub struct Probed {
    id: u64,
    request: Request,
    found: Found,
}

impl Figures {
    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// The handle a transcript's prepared items draw images through.
    pub(in crate::app) fn shared(&self, child: bool) -> Shared {
        Shared {
            figures: self.clone(),
            child,
            answer: 0,
            at: None,
        }
    }

    /// Changes whenever any image draws differently.
    pub(in crate::app) fn version(&self) -> u64 {
        self.store().version
    }

    /// Forgets images read under another working directory or device, or
    /// refused while the pane was `elsewhere`, and gives back every
    /// preview's pixels while the conversation is hidden.
    fn sync(&self, root: &Path, device: Option<&str>, elsewhere: Option<&str>, visible: bool) {
        let mut store = self.store();
        let origin = (
            root.to_owned(),
            device.map(str::to_owned),
            elsewhere.map(str::to_owned),
        );
        if store.origin.as_ref() != Some(&origin) {
            let forget = store.origin.is_some();
            store.origin = Some(origin);
            if forget {
                store.probes.clear();
                store.short.clear();
                for entry in store.entries.values_mut() {
                    entry.state = State::Unseen { size: None };
                    unanswered(entry);
                }
                store.changed();
            }
        }
        let hidden = std::mem::replace(&mut store.hidden, !visible);
        if !visible {
            store.probes.clear();
            store.short.clear();
            // Pixels are given back, and a load in flight or waiting for
            // memory is dropped: each is asked for again once it is seen,
            // as is an image that could not be shown, whose look again
            // waits for the conversation to be shown.
            let mut changed = false;
            for entry in store.entries.values_mut() {
                match entry.state {
                    State::Ready { .. } => release(entry),
                    State::Loading { size } | State::Waiting { size } => {
                        entry.state = State::Unseen { size };
                        entry.checking = false;
                        entry.attempt = entry.attempt.wrapping_add(1);
                    }
                    // A look again in flight may be dropped unanswered while
                    // hidden; it is taken again once shown.
                    State::Failed { .. } if entry.checking => {
                        entry.checking = false;
                        entry.attempt = entry.attempt.wrapping_add(1);
                    }
                    State::Failed { .. } if !hidden => {}
                    State::Unseen { .. } | State::Failed { .. } => continue,
                }
                entry.sight = entry.sight.wrapping_add(1);
                changed = true;
            }
            if changed {
                store.changed();
            }
        }
    }

    /// Asks again for an image that could not be shown, wherever it is drawn
    /// near the viewport, once [`RETRY`] has passed.
    fn recheck(&self, id: u64) {
        let mut store = self.store();
        let Some(entry) = store.entries.get_mut(&id) else {
            return;
        };
        // One refused as on another computer is read only once the pane's
        // device changes.
        if matches!(entry.state, State::Failed { reason, .. } if reason != Reason::Elsewhere) {
            entry.sight = entry.sight.wrapping_add(1);
            store.changed();
        }
    }

    /// Has every preview checked against its file the next time it is seen,
    /// and asks again for those drawn near the viewport now: the turn that
    /// just finished may have rewritten them.
    fn turn_finished(&self) {
        let mut store = self.store();
        let mut changed = false;
        for entry in store.entries.values_mut() {
            if let State::Ready { stamp, .. } = &entry.state
                && (stamp.is_some() || entry.unstamped)
            {
                entry.stale = true;
                if entry.checking {
                    // A check under way may have looked before the turn's
                    // last write: its answer is dropped and it asks again.
                    unanswered(entry);
                } else {
                    entry.sight = entry.sight.wrapping_add(1);
                }
                changed = true;
            }
        }
        if changed {
            store.changed();
        }
    }

    /// Holds a device image's request until those seen with it are asked
    /// about together. True for the first, which schedules the request.
    fn gather(&self, probe: Probe) -> bool {
        let mut store = self.store();
        store.probes.push(probe);
        store.probes.len() == 1
    }

    /// The device images gathered, without those whose request has been
    /// overtaken since, as by a change of device.
    fn gathered(&self) -> Vec<Probe> {
        let mut store = self.store();
        let mut probes = std::mem::take(&mut store.probes);
        probes.retain(|probe| {
            store
                .entries
                .get(&probe.id)
                .is_some_and(|entry| entry.attempt == probe.request.attempt)
        });
        probes
    }

    /// Whether image `id` shows a preview while `attempt` checks it.
    fn shown(&self, id: u64, attempt: u64) -> bool {
        self.store().entries.get(&id).is_some_and(|entry| {
            entry.attempt == attempt && matches!(entry.state, State::Ready { .. })
        })
    }

    /// Records whether image `id`'s read for `attempt` goes without the stamp
    /// its device keeps, so that it is asked about again.
    fn unstamped(&self, id: u64, attempt: u64, unstamped: bool) {
        let mut store = self.store();
        if let Some(entry) = store.entries.get_mut(&id)
            && entry.attempt == attempt
        {
            entry.unstamped = unstamped;
        }
    }

    /// What loading image `id` needs now, if anything, for a transcript
    /// showing a child conversation or not.
    fn begin(&self, id: u64, child: bool, remote: bool) -> Option<Request> {
        let mut store = self.store();
        store.tick += 1;
        let (tick, frame) = (store.tick, store.frame);
        let entry = store.entries.get_mut(&id)?;
        if entry.key.child != child {
            return None;
        }
        // The memory it waited for is free, but it has left sight since.
        if matches!(entry.state, State::Waiting { .. }) && entry.seen != frame {
            store.wait_ends(id);
            return None;
        }
        entry.used = tick;
        match entry.kind {
            Kind::Local => {}
            Kind::Committed if !remote => {}
            Kind::Committed => {
                // A device's repository isn't read from here.
                if matches!(entry.state, State::Unseen { .. }) {
                    entry.state = State::Failed {
                        reason: Reason::Unavailable,
                        detail: String::new(),
                        stamp: None,
                        at: Instant::now(),
                    };
                    store.changed();
                }
                return None;
            }
            Kind::Web | Kind::Other => return None,
        }
        let known = match &entry.state {
            State::Unseen { size } | State::Waiting { size } => {
                entry.state = State::Loading { size: *size };
                None
            }
            State::Loading { .. } => return None,
            _ if entry.checking => return None,
            State::Ready { checked, stamp, .. }
                if (stamp.is_some() || entry.unstamped)
                    && (entry.stale
                        || checked.elapsed()
                            >= if remote {
                                REVALIDATE_DEVICE
                            } else {
                                REVALIDATE
                            }) =>
            {
                entry.checking = true;
                entry.stale = false;
                *stamp
            }
            // Nothing of a conversation on another computer is read here,
            // however long it is looked at: it is read once the pane's
            // device changes, which forgets every image.
            State::Failed {
                reason: Reason::Elsewhere,
                ..
            } => return None,
            State::Failed { at, stamp, .. } if at.elapsed() >= RETRY => {
                entry.checking = true;
                *stamp
            }
            State::Ready { .. } | State::Failed { .. } => return None,
        };
        entry.attempt = entry.attempt.wrapping_add(1);
        let request = Request {
            url: entry.key.url.clone(),
            attempt: entry.attempt,
            known,
        };
        store.waits_no_more(id);
        Some(request)
    }

    /// Records a worker's answer, and says what the image needs next.
    fn complete(&self, id: u64, attempt: u64, outcome: Outcome) -> Next {
        let mut store = self.store();
        let frame = store.frame;
        let Some(entry) = store.entries.get_mut(&id) else {
            return Next::Nothing;
        };
        if entry.attempt != attempt {
            return Next::Nothing;
        }
        let checking = std::mem::take(&mut entry.checking);
        let changed = match outcome {
            Outcome::Unchanged => {
                match &mut entry.state {
                    State::Ready { checked, .. } => *checked = Instant::now(),
                    State::Failed { at, .. } => *at = Instant::now(),
                    _ => {}
                }
                false
            }
            Outcome::Ready {
                handle,
                path,
                stamp,
            } => {
                entry.state = State::Ready {
                    handle,
                    path,
                    stamp,
                    checked: Instant::now(),
                };
                entry.stale = false;
                true
            }
            Outcome::Failed {
                reason,
                detail,
                stamp,
            } => {
                let same = matches!(
                    &entry.state,
                    State::Failed { reason: was, detail: had, .. } if *was == reason && *had == detail
                );
                // Nothing was drawn for it, and nothing is now.
                let unseen = entry.mentioned
                    && matches!(
                        entry.state,
                        State::Loading { size: None } | State::Waiting { size: None }
                    );
                entry.state = State::Failed {
                    reason,
                    detail,
                    stamp,
                    at: Instant::now(),
                };
                !same && !unseen
            }
            // A preview already shown stays while the newer file waits for
            // memory; it is checked again the next time it is seen.
            Outcome::Deferred(_) if checking => false,
            Outcome::Deferred(_) if entry.seen != frame => {
                store.wait_ends(id);
                return Next::Nothing;
            }
            Outcome::Deferred(pressure) => {
                if let State::Loading { size } = entry.state {
                    entry.state = State::Waiting { size };
                    store.changed();
                }
                if pressure.retained() {
                    store.wait(id, pressure.clone());
                }
                return Next::Wait(pressure);
            }
        };
        // A file may be about to be written. A commit the repository lacks is
        // looked for again only when the image comes back into view.
        let failed = entry.kind == Kind::Local
            && !entry.mentioned
            && matches!(
                entry.state,
                State::Failed { reason, .. } if reason != Reason::Elsewhere
            );
        if changed {
            store.changed();
            store.trim();
        }
        if failed { Next::Recheck } else { Next::Nothing }
    }

    /// Starts loading image `id` of a parent conversation, as a worker would.
    #[cfg(test)]
    pub(in crate::app) fn begin_for_test(&self, id: u64) -> u64 {
        self.begin(id, false, false)
            .expect("an image to load")
            .attempt
    }

    /// Starts loading image `id` of a parent conversation on a device's
    /// daemon, as a worker would, and holds it to be asked about together
    /// with others. True for the first.
    #[cfg(test)]
    pub(in crate::app) fn gather_for_test(&self, id: u64) -> bool {
        let request = self.begin(id, false, true).expect("an image to load");
        self.gather(Probe { id, request })
    }

    /// The preview drawn with `image`, for the image context menu's Copy.
    pub(in crate::app) fn resolve(&self, image: Id) -> Option<clipboard::Resolved> {
        let store = self.store();
        store.entries.values().find_map(|entry| match &entry.state {
            State::Ready { handle, path, .. } if handle.id() == image => {
                Some(clipboard::Resolved {
                    item: None,
                    handle: handle.clone(),
                    source: None,
                    path: path
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                    external: None,
                })
            }
            _ => None,
        })
    }

    /// The pixels the transcript now draws of the picture `source` reads.
    pub(super) fn drawn(&self, source: &ViewerSource) -> Option<iced::widget::image::Handle> {
        let store = self.store();
        store.entries.values().find_map(|entry| {
            let State::Ready { handle, path, .. } = &entry.state else {
                return None;
            };
            let same = match source {
                ViewerSource::File(file, _) => path.as_ref() == Some(file),
                ViewerSource::Committed(picture, _) => {
                    crate::chat_pictures::committed(&entry.key.url).as_ref() == Some(picture)
                }
                ViewerSource::Transcript(..)
                | ViewerSource::Attachment(_)
                | ViewerSource::Bytes(_) => false,
            };
            same.then(|| handle.clone())
        })
    }

    fn url(&self, id: u64, child: bool) -> Option<markdown::Uri> {
        let store = self.store();
        let entry = store.entries.get(&id)?;
        (entry.key.child == child).then(|| entry.key.url.clone())
    }

    fn ready(
        &self,
        id: u64,
        child: bool,
    ) -> Option<(iced::widget::image::Handle, Option<PathBuf>)> {
        let store = self.store();
        match store.entries.get(&id)? {
            Entry {
                key,
                state: State::Ready { handle, path, .. },
                ..
            } if key.child == child => Some((handle.clone(), path.clone())),
            _ => None,
        }
    }
}

/// What a prepared item draws its images through: its conversation's
/// [`Figures`], whether it belongs to a child conversation, which message it
/// is, and when it was finished.
#[derive(Clone, Default)]
pub(in crate::app) struct Shared {
    figures: Figures,
    child: bool,
    /// The [`answer_id`] of the message.
    answer: u64,
    /// In Unix milliseconds.
    at: Option<u64>,
}

/// Names the message the transcript keeps under `key` in a [`Command`], which
/// a menu needs to be `Copy`. One address may be shown by several messages.
fn answer_id(key: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

/// How much later than its message a file's last change may be and still be
/// the one the message showed: clocks and file times are coarse.
const SETTLED: Duration = Duration::from_secs(2);

/// Whether a file last written at `modified` changed after a message finished
/// at `at` had shown it.
fn changed_since(at: Option<u64>, modified: Option<Duration>) -> bool {
    match (at, modified) {
        (Some(at), Some(modified)) => modified > Duration::from_millis(at) + SETTLED,
        _ => false,
    }
}

/// The file image `url` names, found as a link in the same answer is, so the
/// preview, Copy image path and Open image source agree: relative to the
/// working directory, which a child conversation does not have, and
/// percent-decoded, without a query or fragment.
fn located(url: &str, root: &Path, child: bool) -> Option<PathBuf> {
    let base = if Path::new(url).is_absolute() || Url::parse(url).is_ok() {
        PathBuf::from("/.chat")
    } else if !child && root.is_absolute() {
        root.join(".chat")
    } else {
        return None;
    };
    match crate::document_link::resolve(&base, url) {
        Ok(crate::document_link::DocumentLink::Local { path, .. }) => Some(path),
        _ => None,
    }
}

/// Reads and decodes one image on an image worker. A device's file is
/// recorded under the stamp its daemon reported before it was read, if any.
fn read(
    url: &str,
    origin: Origin,
    known: Option<Stamp>,
    device_stamp: Option<Stamp>,
    budget: &Budget,
) -> Outcome {
    if let Some(picture) = crate::chat_pictures::committed(url) {
        return read_committed(&picture, url, &origin, budget);
    }
    let Some(shown) = located(url, &origin.root, origin.child) else {
        return Outcome::Failed {
            reason: Reason::Unavailable,
            detail: format!(
                "Cannot preview {}: cagents doesn't know this chat's folder. Ask for the image's full path.",
                clipped(url, TIP)
            ),
            stamp: None,
        };
    };
    // Another device's files were identified by its daemon; a local file is
    // identified before it is read.
    let stamp = if origin.device.is_none() {
        let failed = |reason, detail| Outcome::Failed {
            reason,
            detail,
            stamp: None,
        };
        match std::fs::metadata(&shown) {
            Ok(metadata) if metadata.is_file() => Some(Stamp::of(&metadata)),
            Ok(_) => {
                return failed(
                    Reason::NotImage,
                    format!("{} is not a regular file.", shown.display()),
                );
            }
            // The reason already says what went wrong; the detail names the
            // file, and why it can't be read without the OS error number.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return failed(Reason::Missing, shown.display().to_string());
            }
            Err(error) => {
                return failed(
                    Reason::Unreadable,
                    format!("{}: {}", shown.display(), error.kind()),
                );
            }
        }
    } else {
        device_stamp
    };
    // A file already shown, or already found not to be an image, is read
    // again only once it changes.
    if stamp.is_some() && stamp == known {
        return Outcome::Unchanged;
    }
    let bytes = match file_bytes_with_request(&shown, &origin, crate::device_service::request) {
        Ok(bytes) => bytes,
        Err(detail) => {
            return Outcome::Failed {
                reason: Reason::Unavailable,
                detail,
                // A read can recover without changing the file's bytes,
                // such as after its permissions are repaired.
                stamp: None,
            };
        }
    };
    match bounded_handle(bytes, budget) {
        Loaded::Ready(handle) => Outcome::Ready {
            handle,
            path: Some(shown),
            stamp,
        },
        Loaded::Deferred(pressure) => Outcome::Deferred(pressure),
        Loaded::Unavailable => Outcome::Failed {
            reason: Reason::NotImage,
            detail: format!(
                "Cannot preview {}: unsupported, damaged or oversized image.",
                shown.display()
            ),
            stamp,
        },
        Loaded::Failed(detail) => Outcome::Failed {
            reason: Reason::Unavailable,
            detail,
            stamp: None,
        },
    }
}

/// Reads and decodes the picture `url` names at a commit from the
/// conversation's own repository. The commit fixes its contents, so it has no
/// stamp and is never checked again.
fn read_committed(
    picture: &crate::chat_pictures::CommittedPicture,
    url: &str,
    origin: &Origin,
    budget: &Budget,
) -> Outcome {
    let failed = |reason, detail| Outcome::Failed {
        reason,
        detail,
        stamp: None,
    };
    let bytes = match picture.read(&origin.root, chat::MAX_INLINE_IMAGE_BYTES) {
        Ok(bytes) => bytes,
        Err(unread) => {
            let reason = match unread {
                crate::chat_pictures::Unread::Absent => Reason::Unavailable,
                crate::chat_pictures::Unread::TooLarge => Reason::TooLarge,
            };
            return failed(reason, clipped(url, TIP).into_owned());
        }
    };
    match bounded_handle(bytes, budget) {
        Loaded::Ready(handle) => Outcome::Ready {
            handle,
            path: None,
            stamp: None,
        },
        Loaded::Deferred(pressure) => Outcome::Deferred(pressure),
        Loaded::Unavailable => failed(Reason::NotImage, clipped(url, TIP).into_owned()),
        Loaded::Failed(detail) => failed(Reason::Unreadable, detail),
    }
}

/// Starts loading image `id` for the conversation `runtime` shows, if it
/// needs it.
pub(in crate::app::chat_ui) fn load(runtime: &mut Runtime, id: u64) -> Task<Message> {
    if !runtime.visible.load(Ordering::Relaxed) {
        return Task::none();
    }
    let origin = Origin::of(runtime);
    let Some(request) = runtime
        .figures
        .begin(id, origin.child, origin.device.is_some())
    else {
        return Task::none();
    };
    let target = runtime.target;
    if origin.device.is_some() {
        // The images seen in this frame are asked about together.
        return if runtime.figures.gather(Probe { id, request }) {
            cosmic::task::future(async move {
                tokio::time::sleep(GATHER).await;
                action(Action::ProbeFigures(target))
            })
        } else {
            Task::none()
        };
    }
    reading(target, id, request, origin, None)
}

/// Answers image `id` as one that can't be read here, for `detail`, without
/// reading anything: the conversation's files are on another computer.
pub(in crate::app::chat_ui) fn refuse(
    runtime: &mut Runtime,
    id: u64,
    detail: &str,
) -> Task<Message> {
    if !runtime.visible.load(Ordering::Relaxed) {
        return Task::none();
    }
    let child = Origin::of(runtime).child;
    let Some(request) = runtime.figures.begin(id, child, false) else {
        return Task::none();
    };
    complete(runtime, id, request.attempt, refused(detail))
}

/// Answers the images gathered for a device's daemon as [`refuse`] does.
pub(in crate::app::chat_ui) fn refuse_gathered(
    runtime: &mut Runtime,
    detail: &str,
) -> Task<Message> {
    let probes = runtime.figures.gathered();
    Task::batch(
        probes
            .into_iter()
            .map(|probe| complete(runtime, probe.id, probe.request.attempt, refused(detail)))
            .collect::<Vec<_>>(),
    )
}

fn refused(detail: &str) -> Outcome {
    Outcome::Failed {
        reason: Reason::Elsewhere,
        detail: detail.into(),
        stamp: None,
    }
}

/// Reads image `id` on an image worker, and records what was found.
fn reading(
    target: Target,
    id: u64,
    request: Request,
    origin: Origin,
    device_stamp: Option<Stamp>,
) -> Task<Message> {
    let Request {
        url,
        attempt,
        known,
    } = request;
    cosmic::task::future(async move {
        let outcome = run_worker(move || read(&url, origin, known, device_stamp, budget()))
            .await
            .unwrap_or_else(|detail| Outcome::Failed {
                reason: Reason::Unavailable,
                detail,
                stamp: None,
            });
        action(Action::FigureLoaded(target, id, attempt, outcome))
    })
}

/// Asks the device's daemon, in one request, about the images gathered since
/// the first was seen.
pub(in crate::app::chat_ui) fn probe(runtime: &mut Runtime) -> Task<Message> {
    let probes = runtime.figures.gathered();
    if probes.is_empty() || !runtime.visible.load(Ordering::Relaxed) {
        return Task::none();
    }
    let origin = Origin::of(runtime);
    let target = runtime.target;
    cosmic::task::future(async move {
        let unanswered = probes.clone();
        let probed = run_worker(move || {
            found(probes, &origin, |operation| {
                crate::device_service::request_since(
                    operation,
                    crate::terminal_ipc::IMAGE_STAMPS_PROTOCOL,
                    |_| String::new(),
                )
            })
        })
        .await
        .unwrap_or_else(|_| unanswered_probes(unanswered));
        action(Action::FiguresProbed(target, probed))
    })
}

/// What a device's daemon says of each of `probes`: unchanged, or to be read
/// under the stamp it has now. A daemon that predates the question has each
/// read, as it did before; one that can't be reached keeps what is shown, and
/// has what is not yet shown read, which says why it can't be.
fn found(
    probes: Vec<Probe>,
    origin: &Origin,
    mut request: impl FnMut(
        crate::device_service::Operation,
    )
        -> Result<crate::device_service::Reply, crate::device_service::Unanswered>,
) -> Vec<Probed> {
    use crate::device_service::{MAX_IMAGE_STAMPS, Operation, Reply};
    let paths: Vec<Option<PathBuf>> = probes
        .iter()
        .map(|probe| located(&probe.request.url, &origin.root, origin.child))
        .collect();
    let asked: Vec<PathBuf> = paths.iter().flatten().cloned().collect();
    let mut stamps = Vec::with_capacity(asked.len());
    let mut answered = true;
    for chunk in asked.chunks(MAX_IMAGE_STAMPS) {
        match request(Operation::ImageStamps {
            root: origin.root.clone(),
            paths: chunk.to_vec(),
        }) {
            Ok(Reply::ImageStamps(found)) if found.len() == chunk.len() => stamps.extend(found),
            Err(crate::device_service::Unanswered::Outdated(_)) => {
                answered = false;
                break;
            }
            // Nothing is known of any file.
            Ok(_) | Err(_) => return unanswered_probes(probes),
        }
    }
    let mut stamps = stamps.into_iter();
    probes
        .into_iter()
        .zip(paths)
        .map(|(Probe { id, request }, path)| {
            let stamp = path.and_then(|_| stamps.next()).flatten();
            let found = if !answered {
                Found::Read(None)
            } else if stamp.is_some() && stamp == request.known {
                Found::Unchanged
            } else {
                Found::Read(stamp)
            };
            Probed { id, request, found }
        })
        .collect()
}

/// `probes` when the device couldn't say anything of them: what is shown
/// stays, and what isn't is read and asked about again later.
fn unanswered_probes(probes: Vec<Probe>) -> Vec<Probed> {
    probes
        .into_iter()
        .map(|Probe { id, request }| Probed {
            found: if request.known.is_some() {
                Found::Unchanged
            } else {
                Found::Unanswered
            },
            id,
            request,
        })
        .collect()
}

/// Records what a device's daemon said of each image, and reads those that
/// changed, each on an image worker as a local image is.
pub(in crate::app::chat_ui) fn probed(runtime: &mut Runtime, probed: Vec<Probed>) -> Task<Message> {
    let origin = Origin::of(runtime);
    let target = runtime.target;
    Task::batch(probed.into_iter().map(|Probed { id, request, found }| {
        let stamp = match found {
            Found::Unchanged => {
                return complete(runtime, id, request.attempt, Outcome::Unchanged);
            }
            Found::Read(stamp) => stamp,
            // A preview shown without a stamp stays as one shown with one
            // does, and is asked about again later.
            Found::Unanswered if runtime.figures.shown(id, request.attempt) => {
                return complete(runtime, id, request.attempt, Outcome::Unchanged);
            }
            Found::Unanswered => None,
        };
        if !runtime.visible.load(Ordering::Relaxed) {
            return Task::none();
        }
        runtime
            .figures
            .unstamped(id, request.attempt, found == Found::Unanswered);
        // The daemon has already compared the file with what is shown.
        let request = Request {
            known: None,
            ..request
        };
        reading(target, id, request, origin.clone(), stamp)
    }))
}

/// Records a worker's answer, and schedules what the image needs next.
pub(in crate::app::chat_ui) fn complete(
    runtime: &mut Runtime,
    id: u64,
    attempt: u64,
    outcome: Outcome,
) -> Task<Message> {
    runtime.read_pictures = true;
    let next = runtime.figures.complete(id, attempt, outcome);
    // A conversation hidden while its image was read keeps no pixels and
    // waits for nothing; it asks again once it is shown.
    sync(runtime);
    // It may have joined the pictures an open viewer steps through, or left.
    super::sync_answer_viewer(runtime);
    if !runtime.visible.load(Ordering::Relaxed) {
        return Task::none();
    }
    let target = runtime.target;
    match next {
        Next::Nothing => Task::none(),
        Next::Wait(pressure) => cosmic::task::future(async move {
            action(match pressure.freed().await {
                Ok(()) => Action::LoadFigure(target, id),
                // Not enough yet: it asks for more, if still in sight.
                Err(pressure) => {
                    Action::FigureLoaded(target, id, attempt, Outcome::Deferred(pressure))
                }
            })
        }),
        Next::Recheck => cosmic::task::future(async move {
            tokio::time::sleep(RETRY).await;
            action(Action::RecheckFigure(target, id))
        }),
    }
}

/// Looks again at an image that could not be shown, if it is still in view.
pub(in crate::app::chat_ui) fn recheck(runtime: &mut Runtime, id: u64) {
    if runtime.visible.load(Ordering::Relaxed) {
        runtime.figures.recheck(id);
    }
}

/// Has a conversation's previews checked against their files: its turn
/// finished, and may have rewritten them.
pub(in crate::app::chat_ui) fn turn_finished(runtime: &Runtime) {
    runtime.figures.turn_finished();
}

/// Keeps a conversation's images to its current working directory and
/// device, and releases their pixels while it is hidden.
pub(super) fn sync(runtime: &Runtime) {
    runtime.figures.sync(
        &runtime.session.launch.recipe.working_directory,
        crate::device::selected().map(|device| device.name.as_str()),
        runtime.files_elsewhere.as_deref(),
        runtime.visible.load(Ordering::Relaxed),
    );
}

/// What a reader can do with an image from its context menu or by clicking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    /// Opens the preview in the image viewer, with the other pictures of the
    /// message `answer` names ([`answer_id`]), or the source without one.
    Open {
        answer: u64,
    },
    CopyPath,
    OpenSource,
    CopyLink,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuEntry {
    Figure(Command),
    CopyImage(Id),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Menu {
    target: Target,
    id: u64,
    entry: MenuEntry,
}

impl widget::menu::Action for Menu {
    type Message = Message;

    fn message(&self) -> Message {
        match self.entry {
            MenuEntry::Figure(command) => action(Action::Figure(self.target, self.id, command)),
            MenuEntry::CopyImage(image) => action(Action::Image(
                ImageRef::Transcript(self.target, image),
                ImageCommand::Copy,
            )),
        }
    }
}

fn menu(
    target: Target,
    id: u64,
    entries: &[(&'static str, MenuEntry)],
) -> Vec<widget::menu::Tree<Message>> {
    let items = entries
        .iter()
        .map(|(label, entry)| {
            widget::menu::Item::Button(
                *label,
                None,
                Menu {
                    target,
                    id,
                    entry: *entry,
                },
            )
        })
        .collect();
    widget::menu::items(&HashMap::new(), items)
}

impl Shared {
    /// As shown by the message the transcript keeps under `key`, finished
    /// `at`, in Unix milliseconds.
    pub(in crate::app::chat_ui) fn finished(self, key: &str, at: Option<u64>) -> Self {
        Self {
            answer: answer_id(key),
            at,
            ..self
        }
    }

    /// Changes whenever any image this item could show draws differently.
    pub(in crate::app::chat_ui) fn version(&self) -> u64 {
        self.figures.version()
    }

    /// What there is of image `url` to draw now.
    pub(in crate::app::chat_ui) fn look(&self, url: &markdown::Uri) -> Look {
        if !matches!(Kind::of(url), Kind::Local | Kind::Committed) {
            return Look::Absent;
        }
        let store = self.figures.store();
        let entry = store
            .ids
            .get(&Key {
                url: url.clone(),
                child: self.child,
            })
            .and_then(|id| store.entries.get(id));
        match entry.map(|entry| &entry.state) {
            Some(State::Ready { handle, .. }) => Look::Picture(size(handle)),
            Some(State::Unseen { size } | State::Loading { size } | State::Waiting { size }) => {
                size.map_or(Look::Coming, |size| Look::Picture(Some(size)))
            }
            Some(State::Failed { .. }) => Look::Absent,
            None => Look::Coming,
        }
    }

    /// Notes that an answer shows `url` as an image, which says why it can't
    /// be shown, and has it looked for afresh if until now it was only
    /// mentioned.
    pub(in crate::app::chat_ui) fn written(&self, url: &markdown::Uri) {
        let mut store = self.figures.store();
        let id = store.id(Key {
            url: url.clone(),
            child: self.child,
        });
        let Some(entry) = store.entries.get_mut(&id) else {
            return;
        };
        if std::mem::take(&mut entry.mentioned) && matches!(entry.state, State::Failed { .. }) {
            entry.state = State::Unseen { size: None };
            unanswered(entry);
        }
    }

    /// The place of image `url`, which a link or a path names and which has
    /// no picture to draw. It draws nothing, and asks for the image once it
    /// is near the viewport.
    pub(in crate::app::chat_ui) fn place(
        &self,
        target: Target,
        url: &markdown::Uri,
    ) -> Element<'static, Message> {
        let mut store = self.figures.store();
        let key = Key {
            url: url.clone(),
            child: self.child,
        };
        let new = !store.ids.contains_key(&key);
        let id = store.id(key);
        let entry = store.entries.get_mut(&id).expect("the image's entry");
        entry.mentioned |= new;
        sighted(&self.figures, target, id, entry.sight)
    }

    /// Shows image `url` as one of `size` pixels.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn show_for_test(&self, url: &str, (width, height): (u32, u32)) {
        let mut store = self.figures.store();
        let id = store.id(Key {
            url: url.into(),
            child: self.child,
        });
        let pixels = vec![0_u8; width as usize * height as usize * 4];
        store.entries.get_mut(&id).unwrap().state = State::Ready {
            handle: iced::widget::image::Handle::from_rgba(width, height, pixels),
            path: None,
            stamp: None,
            checked: Instant::now(),
        };
        store.changed();
    }

    /// Image `url` as an answer shows it: a preview, or a compact link to its
    /// source. `alt` names it for the tooltip and assistive technology; the
    /// answer draws a title beneath it.
    pub(in crate::app::chat_ui) fn view(
        &self,
        target: Target,
        url: &markdown::Uri,
        alt: &str,
    ) -> Element<'static, Message> {
        let (id, kind, sight, shown) = {
            let mut store = self.figures.store();
            let id = store.id(Key {
                url: url.clone(),
                child: self.child,
            });
            let entry = &store.entries[&id];
            let shown = match &entry.state {
                State::Ready { handle, stamp, .. } => Shown::Ready(
                    handle.clone(),
                    changed_since(self.at, stamp.and_then(|stamp| stamp.modified)),
                ),
                State::Failed { reason, detail, .. } => Shown::Failed(*reason, detail.clone()),
                State::Waiting { size } => Shown::Waiting(*size),
                State::Unseen { size } => Shown::Pending(*size),
                State::Loading { size } => Shown::Pending(*size),
            };
            (id, entry.kind, entry.sight, shown)
        };
        let name = if alt.trim().is_empty() {
            match kind {
                Kind::Local | Kind::Committed => super::preview::file_name(url),
                Kind::Web | Kind::Other => url,
            }
        } else {
            alt
        };
        // Bounded for the shaping of it, past what the link shows.
        let name = first(name, TIP).to_owned();
        let open = Command::Open {
            answer: self.answer,
        };
        let mark = || sighted(&self.figures, target, id, sight);
        let line = |glyph, tip: Option<String>, note| {
            line(url, glyph, name.clone(), tip, note, target, id, kind)
        };
        match (kind, shown) {
            (Kind::Local | Kind::Committed, Shown::Ready(handle, changed)) => {
                let image = handle.id();
                let preview = crate::interaction::a11y_target(
                    widget::button::custom(super::preview::image(handle))
                        .class(crate::ui_controls::media_control_style())
                        .padding(0)
                        .name(name.clone())
                        .on_press(action(Action::Figure(target, id, open))),
                );
                let preview = crate::interaction::context_menu_lazy(
                    crate::interaction::tooltip(preview, name.clone()),
                    move || {
                        menu(
                            target,
                            id,
                            &[
                                ("Open image", MenuEntry::Figure(open)),
                                ("Copy image", MenuEntry::CopyImage(image)),
                                copy_source(kind),
                                ("Open image source", MenuEntry::Figure(Command::OpenSource)),
                            ],
                        )
                    },
                );
                // Seeing a preview again checks that its file is unchanged.
                let mut shown = vec![preview, mark()];
                if changed {
                    shown.push(design::caption("Changed after this message").into());
                }
                widget::column::with_children(shown).into()
            }
            (Kind::Local | Kind::Committed, Shown::Pending(Some((width, height)))) => {
                widget::column::with_children(vec![super::preview::room(width, height), mark()])
                    .into()
            }
            (Kind::Local | Kind::Committed, Shown::Pending(None)) => {
                widget::column::with_children(vec![
                    line(Icon::Image, None, Some("Loading image…")),
                    mark(),
                ])
                .into()
            }
            (Kind::Local | Kind::Committed, Shown::Waiting(Some((width, height)))) => {
                // The memory waiter starts the next read. Keep the preview's
                // room, including its sensor's pixel, without asking early.
                widget::column::with_children(vec![
                    super::preview::room(width, height),
                    self.figures.mark(id),
                ])
                .into()
            }
            (Kind::Local | Kind::Committed, Shown::Waiting(None)) => {
                widget::column::with_children(vec![
                    line(Icon::Image, None, Some("Waiting for image memory…")),
                    self.figures.mark(id),
                ])
                .into()
            }
            // One the repository doesn't hold is a web image.
            (Kind::Committed, Shown::Failed(Reason::Unavailable | Reason::Elsewhere, _)) => {
                widget::column::with_children(vec![
                    line(
                        Icon::Image,
                        Some(clipped(url, TIP).into_owned()),
                        Some("Web image, not downloaded"),
                    ),
                    mark(),
                ])
                .into()
            }
            (Kind::Local | Kind::Committed, Shown::Failed(reason, detail)) => {
                widget::column::with_children(vec![
                    line(Icon::Warning, Some(detail), Some(reason.label())),
                    // A file linked before it is written shows once it exists.
                    mark(),
                ])
                .into()
            }
            (Kind::Web | Kind::Other, _) => line(
                Icon::Image,
                Some(clipped(url, TIP).into_owned()),
                Some(if kind == Kind::Web {
                    "Web image, not downloaded"
                } else {
                    "Not previewed"
                }),
            ),
        }
    }
}

/// The most of an image's name a link shows, fading out past it, and of its
/// address a tooltip.
const NAME: usize = 80;
const TIP: usize = 400;

/// `text`, cut to its first `limit` characters if longer.
fn first(text: &str, limit: usize) -> &str {
    use unicode_segmentation::UnicodeSegmentation;
    text.grapheme_indices(true)
        .nth(limit)
        .map_or(text, |(end, _)| &text[..end])
}

/// `text`, cut to fewer than `limit` characters and an ellipsis if longer,
/// for a tooltip, which wraps rather than fading.
fn clipped(text: &str, limit: usize) -> std::borrow::Cow<'_, str> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut starts = text.grapheme_indices(true).map(|(at, _)| at);
    match (starts.nth(limit - 1), starts.next()) {
        (Some(cut), Some(_)) => format!("{}…", &text[..cut]).into(),
        _ => text.into(),
    }
}

/// What there is of an image to draw now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum Look {
    /// Its pixels, or the room they take while they are read again.
    Picture(Option<(u32, u32)>),
    /// It is still to be read.
    Coming,
    /// It isn't shown here.
    Absent,
}

enum Shown {
    /// Its pixels, and whether the file changed after the message.
    Ready(iced::widget::image::Handle, bool),
    Failed(Reason, String),
    Waiting(Option<(u32, u32)>),
    Pending(Option<(u32, u32)>),
}

/// Asks for image `id` whenever its place comes near the viewport, and again
/// wherever it is drawn when `sight` changes. A row is told of a redraw only
/// where it meets the viewport, so the mark is a pixel square rather than
/// empty.
fn sighted(figures: &Figures, target: Target, id: u64, sight: u64) -> Element<'static, Message> {
    iced::widget::sensor(figures.mark(id))
        .key((id, sight))
        .anticipate(ANTICIPATE)
        .on_show(move |_| action(Action::LoadFigure(target, id)))
        // Leaving the viewport is what lets coming back ask again.
        .on_hide(action(Action::FigureOutOfSight))
        .into()
}

/// One compact line for an image without a preview: a glyph, a link to its
/// source named for the image, and why it shows no preview.
#[allow(clippy::too_many_arguments)]
fn line(
    url: &markdown::Uri,
    glyph: Icon,
    name: String,
    tip: Option<String>,
    note: Option<&'static str>,
    target: Target,
    id: u64,
    kind: Kind,
) -> Element<'static, Message> {
    // The surface around the transcript binds this to the working directory
    // the image was shown from, as it does every link in an answer.
    let link: Element<'static, Message> =
        crate::ui_controls::button::link(crate::ui_controls::fade_text(name.clone()).limit(NAME))
            .name(name)
            .on_press(action(Action::OpenSharedDocument(target, url.clone())))
            .into();
    let link = match tip {
        Some(tip) => crate::interaction::tooltip(link, tip),
        None => link,
    };
    let mut row = vec![
        crate::ui_controls::passive_icon(glyph, design::COMPACT_ICON_SIZE),
        link,
    ];
    if let Some(note) = note {
        row.push(design::caption(note).into());
    }
    let row = widget::row::with_children(row)
        .spacing(step::GAP_S)
        .align_y(iced::Alignment::Center);
    crate::interaction::context_menu_lazy(row, move || {
        menu(
            target,
            id,
            &[
                ("Open image source", MenuEntry::Figure(Command::OpenSource)),
                copy_source(kind),
            ],
        )
    })
}

/// The menu entry that copies where an image comes from.
fn copy_source(kind: Kind) -> (&'static str, MenuEntry) {
    match kind {
        Kind::Local => ("Copy image path", MenuEntry::Figure(Command::CopyPath)),
        Kind::Committed | Kind::Web | Kind::Other => {
            ("Copy image link", MenuEntry::Figure(Command::CopyLink))
        }
    }
}

/// The viewer's entry for the picture at `url`, without its pixels; none for
/// one that isn't read here.
fn viewer_entry(url: &str, origin: &Origin) -> Option<super::Entry> {
    match Kind::of(url) {
        Kind::Local => located(url, &origin.root, origin.child)
            .map(|path| super::Entry::figure(path, origin.clone())),
        // A device's repository isn't read from here.
        Kind::Committed if origin.device.is_none() => crate::chat_pictures::committed(url)
            .map(|picture| super::Entry::committed(url, picture, origin.clone())),
        Kind::Committed | Kind::Web | Kind::Other => None,
    }
}

/// The message whose pictures a viewer steps through, so that one which joins
/// them while it is open can be stepped to.
#[derive(Default)]
pub(super) struct Answer {
    /// The previews the transcript draws the pictures from. One browsed to is
    /// taken from there when it is, rather than read again.
    figures: Figures,
    /// What the transcript keeps the message under, and the message as last
    /// seen there; none where it has no text of its own, as for one agents
    /// sent each other.
    key: String,
    item: Option<Arc<chat::Item>>,
    /// The pictures it showed then.
    pictures: Vec<markdown::Uri>,
}

impl Answer {
    fn saw(&mut self, key: &str, cached: &CachedItem, pictures: Vec<markdown::Uri>) {
        if self.key != key {
            key.clone_into(&mut self.key);
        }
        self.item.clone_from(&cached.item);
        self.pictures = pictures;
    }

    /// The pixels the transcript now draws of the picture `source` reads.
    pub(super) fn drawn(&self, source: &ViewerSource) -> Option<iced::widget::image::Handle> {
        self.figures.drawn(source)
    }

    /// The viewer's entries for the pictures the message shows now, without
    /// their pixels, once those are others than it last showed. None while
    /// its text is still being prepared.
    pub(super) fn refreshed(&mut self, runtime: &Runtime) -> Option<Vec<super::Entry>> {
        let (key, cached) = self.message(runtime)?;
        let origin = Origin::of(runtime);
        let pictures = pictures(&runtime.figures.shared(origin.child), cached);
        if pictures.is_empty() {
            return None;
        }
        let entries = (pictures != self.pictures).then(|| viewer_entries(&pictures, &origin));
        self.saw(key, cached, pictures);
        entries
    }

    /// The message as `runtime` keeps it now. A finished message can be kept
    /// under another ID than while it was written; it is then the one that
    /// has the text it had, or goes on from it.
    fn message<'a>(&self, runtime: &'a Runtime) -> Option<(&'a str, &'a CachedItem)> {
        let was = self.item.as_ref()?;
        let items = runtime.active_items()?;
        // What it was kept under can outlast it, so the transcript is asked.
        let listed = items.iter().find(|item| {
            runtime.cache_key(item) == self.key && CachedItem::prose(&item.content).is_some()
        });
        let item = match listed {
            Some(item) => item,
            None => {
                let text = CachedItem::prose(&was.content)?.trim_end();
                items
                    .iter()
                    .filter(|item| item.role == was.role)
                    .filter_map(|item| {
                        let rest = CachedItem::prose(&item.content)?.strip_prefix(text)?;
                        Some((item, rest.trim_end().is_empty()))
                    })
                    // The last of those with the same text, else the newest.
                    .max_by_key(|(_, same)| *same)?
                    .0
            }
        };
        runtime
            .presentation_cache()
            .get_key_value(runtime.cache_key(item))
            .map(|(key, cached)| (key.as_str(), cached))
    }
}

/// The pictures the message `cached` prepares shows, in reading order,
/// without those that can't be shown, or are only linked or named and not
/// known to be there.
fn pictures(shared: &Shared, cached: &CachedItem) -> Vec<markdown::Uri> {
    cached
        .markdown
        .pictures()
        .into_iter()
        .filter(|(url, place)| match shared.look(url) {
            Look::Picture(_) => true,
            Look::Coming => *place == markdown::Place::Written,
            Look::Absent => false,
        })
        .map(|(url, _)| url.clone())
        .collect()
}

/// The viewer's entries for `pictures`, without their pixels. One shown twice
/// is stepped through once.
fn viewer_entries(pictures: &[markdown::Uri], origin: &Origin) -> Vec<super::Entry> {
    let mut entries: Vec<super::Entry> = Vec::with_capacity(pictures.len());
    for url in pictures {
        if let Some(entry) = viewer_entry(url, origin)
            && entries.iter().all(|known| known.path != entry.path)
        {
            entries.push(entry);
        }
    }
    entries
}

/// The viewer over the pictures the message `answer` names shows, opened at
/// `url`, which `handle` holds. Without that message's own text, as for one
/// agents sent each other, `url` opens alone.
fn gallery(
    runtime: &Runtime,
    answer: u64,
    url: &markdown::Uri,
    handle: iced::widget::image::Handle,
) -> Option<Gallery> {
    let origin = Origin::of(runtime);
    let pressed = viewer_entry(url, &origin)?;
    let mut message = Answer {
        figures: runtime.figures.clone(),
        ..Answer::default()
    };
    if let Some((key, cached)) = runtime
        .presentation_cache()
        .iter()
        .find(|(key, _)| answer_id(key) == answer)
    {
        let shown = pictures(&runtime.figures.shared(origin.child), cached);
        message.saw(key, cached, shown);
    }
    let mut entries = viewer_entries(&message.pictures, &origin);
    let selected = entries.iter().position(|entry| entry.path == pressed.path);
    let selected = selected.unwrap_or_else(|| {
        entries = vec![pressed];
        0
    });
    Some(Gallery::answer(
        runtime.selected_subagent.clone(),
        message,
        &origin,
        entries,
        selected,
        handle,
    ))
}

impl Cagents {
    /// Acts on Markdown image `id` that the conversation `target` shows.
    pub(in crate::app) fn figure_command(
        &mut self,
        target: Target,
        id: u64,
        command: Command,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let child = runtime.selected_subagent.is_some();
        let Some(url) = runtime.figures.url(id, child) else {
            return Task::none();
        };
        let ready = runtime.figures.ready(id, child);
        let root = runtime.session.launch.recipe.working_directory.clone();
        let document = runtime.document_link_origin();
        match command {
            Command::Open { answer } => {
                let opened = ready.and_then(|(handle, _)| gallery(runtime, answer, &url, handle));
                match opened {
                    Some(opened) => {
                        let opener = crate::interaction::key_pressed_control();
                        self.open_image_viewer(target, opened, opener)
                    }
                    None => self.figure_command(target, id, Command::OpenSource),
                }
            }
            Command::OpenSource => {
                self.open_document_link_from(Some(target.card), document.as_deref(), &url)
            }
            Command::CopyPath => {
                let path = ready.and_then(|(_, path)| path).or_else(|| {
                    (Kind::of(&url) == Kind::Local)
                        .then(|| located(&url, &root, child))
                        .flatten()
                });
                match path {
                    Some(path) => {
                        text_copy::invalidate();
                        self.status =
                            Some(TransientNotice::success(Raised::Asked, "Copied image path"));
                        iced::clipboard::write(path.to_string_lossy().into_owned())
                            .map(cosmic::Action::App)
                    }
                    None => {
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            "This image's path is relative to a working directory this chat doesn't have.",
                        ));
                        Task::none()
                    }
                }
            }
            Command::CopyLink => {
                text_copy::invalidate();
                self.status = Some(TransientNotice::success(Raised::Asked, "Copied image link"));
                iced::clipboard::write(url.to_string()).map(cosmic::Action::App)
            }
        }
    }
}

#[cfg(test)]
mod tests;
