//! Files the person downloads from in-app browser panes, in a window-owned
//! strip below the workspace (#8120).
//!
//! Chromium downloads each file itself, so the page's cookies, redirects and
//! form posts apply, into a private directory of the browser cache made for
//! it, where nothing else sees a partial file. Once it is all there, it is
//! checked and moved into the person's Downloads folder, as any browser
//! saves a download, and its row offers to open it or show it there.
//!
//! Downloads belong to the window rather than a single browser card: closing a
//! browser pane retires its host browser in the background until its active
//! downloads finish or are cancelled, and the strip stays visible until rows
//! are dismissed or the window closes.
//!
//! A page's first download goes ahead, and so does one after the person
//! pressed something in the pane; one the page starts by itself after
//! another waits for the person to allow it, as in Chrome.

use super::browser_document::{downloads_directory, folder_name};
use super::*;
use crate::browser::{
    DownloadDecision, DownloadId, DownloadUpdate, Placement, ReceivedFile, Reserved, display_name,
    save_into,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// A row's height: the file's name over its caption.
const ROW_HEIGHT: f32 = 48.0;

/// How many rows the strip shows before it scrolls.
const VISIBLE_ROWS: f32 = 3.0;

/// The most rows of downloads that ended the window keeps; older ones go,
/// except those with a file still to be saved.
const ENDED_ROWS: usize = 8;

/// The width of a download's progress bar.
const PROGRESS_WIDTH: f32 = 120.0;

/// The window's downloads, oldest first.
#[derive(Default)]
pub(super) struct Downloads(Vec<Download>);

struct Download {
    id: DownloadId,
    /// The file's name as the browser suggested it, then as it was saved.
    name: String,
    /// Where it came from, to download again.
    url: String,
    stage: Stage,
}

/// RAII cancellation token for an in-flight download reservation (#8120).
/// Dropping `Stage::Reserving` for any reason (`Action::Cancel`,
/// `DownloadUpdate::Failed`, card close, or UI shutdown) signals the blocking
/// worker to skip creation or clean up the cache directory synchronously.
struct ReservationCancel(Arc<AtomicBool>);

impl ReservationCancel {
    fn new() -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (Self(Arc::clone(&flag)), flag)
    }
}

impl Drop for ReservationCancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

enum Stage {
    /// The page started it by itself after another, and it waits for the
    /// person to allow it.
    Asking {
        total: Option<u64>,
    },
    /// A directory is being made for it; the browser waits to be told
    /// where it goes.
    Reserving {
        total: Option<u64>,
        /// Signals the reservation worker when this stage is dropped (#8120).
        _cancel: ReservationCancel,
    },
    Receiving {
        /// Its directory, until the file in it is saved.
        reserved: Option<Reserved>,
        received: u64,
        total: Option<u64>,
        /// Why it stopped part way, until it goes on.
        interrupted: Option<String>,
        /// The person asked to resume an interruption and Chromium has not yet
        /// reported progress or another interruption (#8120).
        resuming: bool,
    },
    /// Written, and being checked and moved into Downloads.
    Saving,
    Saved(PathBuf),
    /// Written, but it couldn't be put in Downloads, for the reason given.
    Unsaved(ReceivedFile, String),
    Failed {
        reason: String,
        /// A `"Try again"` request is in flight to the CEF client thread.
        retrying: bool,
    },
}

impl Stage {
    fn under_way(&self) -> bool {
        matches!(
            self,
            Self::Asking { .. } | Self::Reserving { .. } | Self::Receiving { .. } | Self::Saving
        )
    }

    /// Whether its row may go by itself. An unsaved file's row holds the
    /// only copy, which stays until it is saved or dismissed.
    fn forgettable(&self) -> bool {
        !self.under_way() && !matches!(self, Self::Unsaved(..))
    }

    /// Whether a bulk clear removes this row, leaving active downloads,
    /// in-flight retries, and unsaved files intact.
    fn clearable(&self) -> bool {
        matches!(
            self,
            Self::Saved(_)
                | Self::Failed {
                    retrying: false,
                    ..
                }
        )
    }
}

/// Why a finished download isn't in Downloads, with the file when it is
/// still there to save again.
pub type Unsaved = (Option<ReceivedFile>, String);

#[derive(Debug, Clone)]
pub enum Action {
    /// The person allows one the page started by itself.
    Allow(DownloadId),
    Reserved(DownloadId, Result<Reserved, String>),
    Saved(DownloadId, Result<PathBuf, Unsaved>),
    /// Stops one under way, or refuses one asked about.
    Cancel(DownloadId),
    /// Goes on with one interrupted, saves one unsaved again, or downloads
    /// one that failed again.
    Retry(DownloadId),
    Open(DownloadId),
    ShowSaved(DownloadId),
    /// Takes the row away; a file not saved goes with it.
    Dismiss(DownloadId),
    /// Removes every finished or failed row while leaving active downloads
    /// and unsaved files intact.
    ClearCompleted,
}

impl Downloads {
    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.0.iter_mut().find(|download| download.id == id)
    }

    fn remove(&mut self, id: DownloadId) -> Option<Download> {
        let index = self.0.iter().position(|download| download.id == id)?;
        Some(self.0.remove(index))
    }

    /// Whether a file would be lost with this program.
    pub(super) fn hold_a_file(&self) -> bool {
        self.0.iter().any(|download| !download.stage.forgettable())
    }

    /// Drops every download row (cancelling any in-flight reservation via RAII
    /// and releasing reserved cache directories).
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// Whether clearing them together saves anything over the one row's own
    /// Dismiss.
    fn several_clearable(&self) -> bool {
        self.0
            .iter()
            .filter(|download| download.stage.clearable())
            .nth(1)
            .is_some()
    }

    fn all_clearable(&self) -> bool {
        !self.0.is_empty() && self.0.iter().all(|download| download.stage.clearable())
    }

    fn clear_completed(&mut self) {
        self.0.retain(|download| !download.stage.clearable());
    }

    /// Lets the oldest rows of downloads that ended go, beyond
    /// [`ENDED_ROWS`].
    fn forget_old(&mut self) {
        let ended = self
            .0
            .iter()
            .filter(|download| download.stage.forgettable())
            .count();
        let mut excess = ended.saturating_sub(ENDED_ROWS);
        self.0.retain(|download| {
            let forget = excess > 0 && download.stage.forgettable();
            excess -= usize::from(forget);
            !forget
        });
    }
}

fn message(action: Action) -> Message {
    Message::BrowserDownload(action)
}

/// Runs `work` off the UI thread, then answers with `done`.
fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(Option<T>) -> Message + Send + 'static,
) -> Task<Message> {
    cosmic::task::future(async move { done(tokio::task::spawn_blocking(work).await.ok()) })
}

/// Lets `reserved` go synchronously on a blocking thread, removing the private
/// cache directory before the task finishes rather than spawning a detached
/// cleanup task (#8120).
fn release(reserved: Reserved) -> Task<Message> {
    iced::Task::future(async move {
        let _ = tokio::task::spawn_blocking(move || reserved.cleanup_now()).await;
    })
    .discard()
}

/// Checks the file the browser wrote at `path` and moves it into Downloads.
fn save(reserved: Reserved, path: PathBuf, bytes: u64) -> Result<PathBuf, Unsaved> {
    let file = reserved
        .received(&path, bytes)
        .map_err(|reason| (None, reason))?;
    save_file(file)
}

fn save_file(file: ReceivedFile) -> Result<PathBuf, Unsaved> {
    let Some(directory) = downloads_directory() else {
        return Err((
            Some(file),
            "There's no Downloads folder to save it in.".to_owned(),
        ));
    };
    save_into(&file, &directory, Placement::Move).map_err(|error| {
        (
            Some(file),
            format!("It couldn't be saved in Downloads: {error}"),
        )
    })
}

impl Cagents {
    /// Whether the window currently has a live person browser pane that can
    /// start a fresh download on `"Try again"` for a failed row (#8120).
    fn has_live_person_browser(&self) -> bool {
        self.cards.values().any(|runtime| {
            matches!(
                runtime,
                CardRuntime::Browser(browser)
                    if browser.profile.is_none()
                        && matches!(
                            browser.lifecycle,
                            BrowserLifecycle::Visible | BrowserLifecycle::OffscreenHot
                        )
            )
        })
    }

    /// Tells the CEF download bridge what becomes of download `id`.
    fn decide_browser_download(&self, id: DownloadId, decision: DownloadDecision) {
        self.browser_downloads_handle.decide(id, decision);
    }

    /// Makes download `id` a directory to be written into.
    fn reserve_browser_download(&mut self, id: DownloadId, total: Option<u64>) -> Task<Message> {
        let Some(download) = self.browser_downloads.get_mut(id) else {
            return Task::none();
        };
        let Some(cache) = crate::browser_cache::directory() else {
            download.stage = Stage::Failed {
                reason: "There's no cache folder to download into.".into(),
                retrying: false,
            };
            self.browser_downloads.forget_old();
            self.decide_browser_download(id, DownloadDecision::Cancel);
            return Task::none();
        };
        let (_cancel, cancelled) = ReservationCancel::new();
        download.stage = Stage::Reserving { total, _cancel };
        let suggested = download.name.clone();
        blocking(
            move || {
                if cancelled.load(Ordering::Acquire) {
                    return Err("The download was cancelled.".into());
                }
                crate::browser_cache::prune(&cache, std::time::SystemTime::now());
                if cancelled.load(Ordering::Acquire) {
                    return Err("The download was cancelled.".into());
                }
                let reserved =
                    Reserved::create(&cache, &suggested).map_err(|error| error.to_string())?;
                if cancelled.load(Ordering::Acquire) {
                    reserved.cleanup_now();
                    return Err("The download was cancelled.".into());
                }
                Ok(reserved)
            },
            move |result| {
                let result = result.unwrap_or_else(|| Err("The download was interrupted.".into()));
                message(Action::Reserved(id, result))
            },
        )
    }

    /// Download `id` ended, for the person's eyes: rows of older ones that
    /// ended go beyond [`ENDED_ROWS`].
    fn browser_download_ended(&mut self, id: DownloadId, stage: Stage) {
        if let Some(download) = self.browser_downloads.get_mut(id) {
            download.stage = stage;
            self.browser_downloads.forget_old();
        }
    }

    /// How download `id` is getting on.
    pub(super) fn browser_download_updated(
        &mut self,
        id: DownloadId,
        update: DownloadUpdate,
    ) -> Task<Message> {
        match update {
            DownloadUpdate::Started {
                name,
                url,
                total,
                unasked,
            } => {
                self.browser_downloads.0.push(Download {
                    id,
                    name: display_name(&name),
                    url,
                    stage: Stage::Asking { total },
                });
                if unasked {
                    Task::none()
                } else {
                    self.reserve_browser_download(id, total)
                }
            }
            DownloadUpdate::Refused { name } => {
                let name = display_name(&name);
                self.status = Some(TransientNotice::error(
                    Raised::Background,
                    format!("{name} wasn't downloaded: too many downloads are already under way"),
                ));
                Task::none()
            }
            DownloadUpdate::Progress { received, total } => {
                if let Some(Download {
                    stage:
                        Stage::Receiving {
                            received: now,
                            total: expected,
                            interrupted,
                            resuming,
                            ..
                        },
                    ..
                }) = self.browser_downloads.get_mut(id)
                {
                    *now = received;
                    *expected = total.or(*expected);
                    *interrupted = None;
                    *resuming = false;
                }
                Task::none()
            }
            DownloadUpdate::Interrupted { reason } => {
                if let Some(Download {
                    stage:
                        Stage::Receiving {
                            interrupted,
                            resuming,
                            ..
                        },
                    ..
                }) = self.browser_downloads.get_mut(id)
                {
                    *interrupted = Some(reason);
                    *resuming = false;
                }
                Task::none()
            }
            DownloadUpdate::Finished { path, bytes } => {
                let Some(download) = self.browser_downloads.get_mut(id) else {
                    return Task::none();
                };
                let Stage::Receiving {
                    reserved: Some(_), ..
                } = &download.stage
                else {
                    return Task::none();
                };
                let Stage::Receiving {
                    reserved: Some(reserved),
                    ..
                } = std::mem::replace(&mut download.stage, Stage::Saving)
                else {
                    unreachable!("matched above");
                };
                blocking(
                    move || save(reserved, path, bytes),
                    move |result| {
                        let result = result.unwrap_or_else(|| {
                            Err((None, "The file couldn't be checked.".to_owned()))
                        });
                        message(Action::Saved(id, result))
                    },
                )
            }
            DownloadUpdate::Failed { reason } => {
                let Some(download) = self.browser_downloads.get_mut(id) else {
                    return Task::none();
                };
                let stage = std::mem::replace(
                    &mut download.stage,
                    Stage::Failed {
                        reason,
                        retrying: false,
                    },
                );
                self.browser_downloads.forget_old();
                match stage {
                    Stage::Receiving {
                        reserved: Some(reserved),
                        ..
                    } => release(reserved),
                    _ => Task::none(),
                }
            }
            DownloadUpdate::RetryStarted => {
                if self
                    .browser_downloads
                    .get_mut(id)
                    .is_some_and(|download| matches!(download.stage, Stage::Failed { .. }))
                {
                    self.browser_downloads.remove(id);
                }
                Task::none()
            }
            DownloadUpdate::RetryUnavailable => {
                if let Some(Download {
                    stage: Stage::Failed { retrying, .. },
                    ..
                }) = self.browser_downloads.get_mut(id)
                {
                    *retrying = false;
                }
                self.status = Some(TransientNotice::error(
                    Raised::Asked,
                    "Open a browser pane to download again.".to_owned(),
                ));
                Task::none()
            }
        }
    }

    pub(super) fn update_browser_download(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Allow(id) => match self.browser_downloads.get_mut(id) {
                Some(Download {
                    stage: Stage::Asking { total },
                    ..
                }) => {
                    let total = *total;
                    self.reserve_browser_download(id, total)
                }
                _ => Task::none(),
            },
            Action::Reserved(id, result) => {
                let Some(download) = self
                    .browser_downloads
                    .get_mut(id)
                    .filter(|download| matches!(download.stage, Stage::Reserving { .. }))
                else {
                    // Cancelled meanwhile.
                    return result.map_or_else(|_| Task::none(), release);
                };
                let Stage::Reserving { total, .. } = download.stage else {
                    return Task::none();
                };
                match result {
                    Ok(reserved) => {
                        let path = reserved.path().to_owned();
                        download.stage = Stage::Receiving {
                            reserved: Some(reserved),
                            received: 0,
                            total,
                            interrupted: None,
                            resuming: false,
                        };
                        self.decide_browser_download(id, DownloadDecision::Accept(path));
                    }
                    Err(error) => {
                        self.browser_download_ended(
                            id,
                            Stage::Failed {
                                reason: format!("The file couldn't be written: {error}"),
                                retrying: false,
                            },
                        );
                        self.decide_browser_download(id, DownloadDecision::Cancel);
                    }
                }
                Task::none()
            }
            Action::Saved(id, result) => {
                if !self
                    .browser_downloads
                    .get_mut(id)
                    .is_some_and(|download| matches!(download.stage, Stage::Saving))
                {
                    return Task::none();
                }
                let stage = match result {
                    Ok(path) => {
                        if let (Some(download), Some(name)) =
                            (self.browser_downloads.get_mut(id), path.file_name())
                        {
                            download.name = name.to_string_lossy().into_owned();
                        }
                        Stage::Saved(path)
                    }
                    Err((Some(file), reason)) => Stage::Unsaved(file, reason),
                    Err((None, reason)) => Stage::Failed {
                        reason,
                        retrying: false,
                    },
                };
                self.browser_download_ended(id, stage);
                Task::none()
            }
            Action::Cancel(id) => {
                if !self.browser_downloads.get_mut(id).is_some_and(|download| {
                    matches!(
                        download.stage,
                        Stage::Asking { .. } | Stage::Reserving { .. } | Stage::Receiving { .. }
                    )
                }) {
                    return Task::none();
                }
                let Some(download) = self.browser_downloads.remove(id) else {
                    return Task::none();
                };
                self.decide_browser_download(id, DownloadDecision::Cancel);
                match download.stage {
                    Stage::Receiving {
                        reserved: Some(reserved),
                        ..
                    } => release(reserved),
                    // `Stage::Reserving`'s `ReservationCancel` sets the cancel
                    // flag automatically when `download` drops here.
                    _ => Task::none(),
                }
            }
            Action::Retry(id) => {
                let can_retry_failed = self.has_live_person_browser();
                let Some(download) = self.browser_downloads.get_mut(id) else {
                    return Task::none();
                };
                match &mut download.stage {
                    Stage::Receiving {
                        interrupted,
                        resuming,
                        ..
                    } if interrupted.is_some() => {
                        *interrupted = None;
                        *resuming = true;
                        self.decide_browser_download(id, DownloadDecision::Resume);
                        Task::none()
                    }
                    Stage::Unsaved(file, _) => {
                        let file = file.clone();
                        download.stage = Stage::Saving;
                        blocking(
                            move || save_file(file),
                            move |result| {
                                let result = result.unwrap_or_else(|| {
                                    Err((None, "The file couldn't be saved.".to_owned()))
                                });
                                message(Action::Saved(id, result))
                            },
                        )
                    }
                    Stage::Failed { retrying, .. } => {
                        if *retrying {
                            return Task::none();
                        }
                        if !can_retry_failed {
                            self.status = Some(TransientNotice::error(
                                Raised::Asked,
                                "Open a browser pane to download again.".to_owned(),
                            ));
                            return Task::none();
                        }
                        // Hold the row until the engine confirms a live pane
                        // started the retry (or reports RetryUnavailable).
                        *retrying = true;
                        let url = download.url.clone();
                        self.browser_downloads_handle.retry(id, url);
                        Task::none()
                    }
                    _ => Task::none(),
                }
            }
            Action::Open(id) => {
                let Some(Download {
                    stage: Stage::Saved(path),
                    ..
                }) = self.browser_downloads.get_mut(id)
                else {
                    return Task::none();
                };
                let Ok(url) = Url::from_file_path(&*path) else {
                    return Task::none();
                };
                let name = super::file_ui::file_name(path);
                let opened = self.system_url_opener.open_item(url);
                cosmic::task::future(async move {
                    Message::BrowserDocumentOpened {
                        name,
                        result: opened.await,
                    }
                })
            }
            Action::ShowSaved(id) => {
                let Some(Download {
                    stage: Stage::Saved(path),
                    ..
                }) = self.browser_downloads.get_mut(id)
                else {
                    return Task::none();
                };
                let path = path.clone();
                cosmic::task::future(async move {
                    Message::FileRevealed(file_manager::reveal(&path).await)
                })
            }
            Action::Dismiss(id) => {
                if self
                    .browser_downloads
                    .get_mut(id)
                    .is_some_and(|download| download.stage.under_way())
                {
                    return self.update_browser_download(Action::Cancel(id));
                }
                // An unsaved file's cache goes off the UI thread.
                self.browser_downloads.remove(id);
                Task::none()
            }
            Action::ClearCompleted => {
                self.browser_downloads.clear_completed();
                Task::none()
            }
        }
    }

    /// The window-owned downloads strip at the bottom of the workspace column.
    /// Always occupies a permanent slot in the widget tree (shrinking to empty
    /// space when there are no downloads) so showing or hiding it never resets
    /// workspace scroll offsets or focus, and browser subsurfaces stay above it
    /// (#8120).
    pub(super) fn browser_downloads_strip(&self) -> Element<'_, Message> {
        if self.browser_downloads.0.is_empty() {
            return iced::widget::Space::new().height(Length::Shrink).into();
        }
        let can_retry_failed = self.has_live_person_browser();
        let rows: Vec<Element<'_, Message>> = self
            .browser_downloads
            .0
            .iter()
            .rev()
            .map(|download| download_row(download, can_retry_failed))
            .collect();
        let row_height = ROW_HEIGHT;
        let list = widget::scrollable(
            widget::container(widget::column::with_children(rows)).padding([0.0, space::S]),
        )
        .height(Length::Shrink);
        let clear_label = if self.browser_downloads.all_clearable() {
            "Dismiss all"
        } else {
            "Clear completed"
        };
        let header: Option<Element<'_, Message>> =
            self.browser_downloads.several_clearable().then(|| {
                widget::container(
                    widget::row::with_children(vec![
                        crate::design::caption("Downloads")
                            .width(Length::Fill)
                            .into(),
                        crate::ui_controls::button::quiet(clear_label)
                            .id(widget::Id::new("browser.downloads.clear"))
                            .on_press(message(Action::ClearCompleted))
                            .into(),
                    ])
                    .align_y(Alignment::Center)
                    .spacing(space::S),
                )
                .padding([space::XXS, space::S])
                .width(Length::Fill)
                .class(cosmic::theme::Container::Background)
                .into()
            });
        let mut strip_rows: Vec<Element<'_, Message>> = vec![crate::design::horizontal_rule()];
        if let Some(header) = header {
            strip_rows.push(header);
        }
        strip_rows.push(
            widget::container(list)
                .width(Length::Fill)
                .max_height(VISIBLE_ROWS * row_height + space::XS * 2.0)
                .padding([space::XS, 0.0])
                .class(cosmic::theme::Container::Background)
                .into(),
        );
        widget::column::with_children(strip_rows).into()
    }
}

fn download_row<'a>(download: &'a Download, can_retry_failed: bool) -> Element<'a, Message> {
    let id = download.id;
    let size = crate::chat::approximate_size;
    let glyph = |icon: Icon| -> cosmic::widget::Icon {
        widget::icon(icon.handle()).size(design::ROW_ICON_SIZE)
    };
    let so_far = |received: u64, total: Option<u64>| match total {
        Some(total) => format!("{} of {}", size(received), size(total)),
        None => size(received),
    };
    let (caption, icon): (String, cosmic::widget::Icon) = match &download.stage {
        Stage::Asking { .. } => (
            "The page wants to download another file".to_owned(),
            glyph(Icon::Download),
        ),
        Stage::Receiving {
            received,
            total,
            interrupted: None,
            resuming: true,
            ..
        } => (
            if *received > 0 {
                format!("Resuming · {}", so_far(*received, *total))
            } else {
                "Resuming".to_owned()
            },
            glyph(Icon::Download),
        ),
        Stage::Reserving { total, .. }
        | Stage::Receiving {
            total,
            received: 0,
            interrupted: None,
            resuming: false,
            ..
        } => (
            total.map_or_else(
                || "Starting".to_owned(),
                |total| format!("Starting · {}", size(total)),
            ),
            glyph(Icon::Download),
        ),
        Stage::Receiving {
            received,
            total,
            interrupted: Some(reason),
            ..
        } => (
            format!("Interrupted at {} · {reason}", so_far(*received, *total)),
            glyph(Icon::Warning),
        ),
        Stage::Receiving {
            received, total, ..
        } => (so_far(*received, *total), glyph(Icon::Download)),
        Stage::Saving => ("Saving to Downloads".to_owned(), glyph(Icon::Download)),
        Stage::Saved(path) => (
            format!("Saved to {}", folder_name(path)),
            crate::file_icon::icon(path),
        ),
        Stage::Unsaved(_, reason) | Stage::Failed { reason, .. } => {
            (reason.clone(), glyph(Icon::Warning))
        }
    };
    let text = widget::column::with_children(vec![
        crate::ui_controls::file_label(download.name.as_str())
            .width(Length::Fill)
            .into(),
        crate::ui_controls::FadeText::caption(caption)
            .width(Length::Fill)
            .into(),
    ])
    .width(Length::Fill);
    let mut children: Vec<Element<'a, Message>> = vec![icon.into(), text.into()];
    let button = |label: &'static str, action: Action, primary: bool| -> Element<'a, Message> {
        let button = if primary {
            crate::ui_controls::button::primary(label)
        } else {
            crate::ui_controls::button::secondary(label)
        };
        button.on_press(message(action)).into()
    };
    let close = |label: &'static str, action: Action| -> Element<'a, Message> {
        crate::ui_controls::icon_button(Icon::Close, label)
            .on_press(message(action))
            .into()
    };
    match &download.stage {
        Stage::Asking { .. } => {
            children.push(button("Allow", Action::Allow(id), true));
            children.push(button("Block", Action::Cancel(id), false));
        }
        Stage::Receiving {
            interrupted: Some(_),
            ..
        } => {
            children.push(button("Resume", Action::Retry(id), true));
            children.push(close("Cancel download", Action::Cancel(id)));
        }
        Stage::Reserving { .. } | Stage::Receiving { .. } | Stage::Saving => {
            let fraction = match &download.stage {
                Stage::Receiving {
                    received,
                    total: Some(total),
                    ..
                } if *total > 0 => Some(*received as f32 / *total as f32),
                _ => None,
            };
            let bar: Element<'a, Message> = match fraction {
                Some(fraction) => iced::widget::progress_bar(0.0..=1.0, fraction)
                    .girth(4.0)
                    .into(),
                None => crate::ui_controls::indeterminate_progress_bar(true, 4.0),
            };
            children.push(
                widget::container(bar)
                    .width(Length::Fixed(PROGRESS_WIDTH))
                    .into(),
            );
            if !matches!(download.stage, Stage::Saving) {
                children.push(close("Cancel download", Action::Cancel(id)));
            }
        }
        Stage::Saved(_) => {
            children.push(button("Open", Action::Open(id), false));
            children.push(
                CommonAction::ShowInFileManager
                    .icon_button()
                    .on_press(message(Action::ShowSaved(id)))
                    .into(),
            );
            children.push(close("Dismiss", Action::Dismiss(id)));
        }
        Stage::Unsaved(..) => {
            children.push(button(
                CommonAction::TryAgain.label(),
                Action::Retry(id),
                true,
            ));
            children.push(close("Discard", Action::Dismiss(id)));
        }
        Stage::Failed { retrying, .. } => {
            let retry_button =
                crate::ui_controls::button::secondary(CommonAction::TryAgain.label())
                    .instead("Retrying…", *retrying)
                    .disabled_reason(if *retrying {
                        "Starting the download again"
                    } else {
                        "Open a browser pane to download again"
                    })
                    .on_press_maybe(
                        (can_retry_failed && !retrying).then_some(message(Action::Retry(id))),
                    );
            children.push(retry_button.into());
            children.push(close("Dismiss", Action::Dismiss(id)));
        }
    }
    widget::row::with_children(children)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .height(Length::Fixed(ROW_HEIGHT))
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::StreamExt;

    fn app_with_browser() -> (Cagents, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let page = Url::parse("https://example.com/").unwrap();
        app.cards.insert(
            card,
            CardRuntime::Browser(Box::new(BrowserRuntime {
                handle: BrowserHandle::fixture(),
                ime: None,
                lifecycle: BrowserLifecycle::Visible,
                address: BrowserAddress::location(&page),
                typing: None,
                address_error: false,
                unverified: false,
                cut_off: false,
                waiting: false,
                elsewhere: false,
                cursor: None,
                load_state: None,
                title: None,
                document: None,
                find: None,
                zoom: cagents_browser::zoom::FULL,
                dialog: None,
                profile: None,
                driven: false,
                agent_connected: false,
                opener: None,
                kept: None,
            })),
        );
        (app, card)
    }

    fn downloads(app: &mut Cagents) -> &mut Downloads {
        &mut app.browser_downloads
    }

    fn stage(app: &mut Cagents, id: DownloadId) -> &Stage {
        &downloads(app).get_mut(id).expect("a row").stage
    }

    fn sent(app: &Cagents) -> Vec<(DownloadId, DownloadDecision)> {
        app.browser_downloads_handle.sent_decisions()
    }

    fn started(app: &mut Cagents, id: DownloadId, unasked: bool) -> Task<Message> {
        app.browser_download_updated(
            id,
            DownloadUpdate::Started {
                name: "report.zip".into(),
                url: "https://example.com/report.zip".into(),
                total: Some(3),
                unasked,
            },
        )
    }

    /// Accepts download `id` into a directory under `root`, as the
    /// reservation would, returning where the browser is to write.
    fn accepted(app: &mut Cagents, id: DownloadId, root: &Path) -> PathBuf {
        let reserved = Reserved::create(&root.join("cache"), "report.zip").unwrap();
        let path = reserved.path().to_owned();
        if let Stage::Asking { total } = *stage(app, id) {
            let (_cancel, _) = ReservationCancel::new();
            downloads(app).get_mut(id).unwrap().stage = Stage::Reserving { total, _cancel };
        }
        drop(app.update_browser_download(Action::Reserved(id, Ok(reserved))));
        assert_eq!(sent(app), [(id, DownloadDecision::Accept(path.clone()))]);
        path
    }

    #[tokio::test]
    async fn a_finished_download_is_checked_and_moved_into_downloads() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(1);
        drop(started(&mut app, id, false));
        let path = accepted(&mut app, id, root.path());
        std::fs::write(&path, b"zip").unwrap();

        // What the blocking task does with the reservation.
        let Stage::Receiving {
            reserved: Some(reserved),
            ..
        } = stage(&mut app, id)
        else {
            panic!("receiving");
        };
        let file = reserved.clone().received(&path, 3).unwrap();
        let folder = root.path().join("Downloads");
        let saved = save_into(&file, &folder, Placement::Move).unwrap();
        drop(file);
        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Finished {
                path: path.clone(),
                bytes: 3,
            },
        ));
        assert!(matches!(stage(&mut app, id), Stage::Saving));
        drop(app.update_browser_download(Action::Saved(id, Ok(saved.clone()))));
        assert!(matches!(stage(&mut app, id), Stage::Saved(at) if at == &saved));
        assert_eq!(std::fs::read(&saved).unwrap(), b"zip");
        assert!(!path.exists(), "moved out of the cache");
    }

    #[tokio::test]
    async fn one_the_page_starts_by_itself_waits_to_be_allowed_or_blocked() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let blocked = DownloadId::fixture(2);
        drop(started(&mut app, blocked, true));
        assert!(matches!(stage(&mut app, blocked), Stage::Asking { .. }));
        assert!(sent(&app).is_empty(), "nothing is decided yet");
        drop(app.update_browser_download(Action::Cancel(blocked)));
        assert_eq!(sent(&app), [(blocked, DownloadDecision::Cancel)]);
        assert!(downloads(&mut app).get_mut(blocked).is_none());

        let allowed = DownloadId::fixture(3);
        drop(started(&mut app, allowed, true));
        drop(app.update_browser_download(Action::Allow(allowed)));
        assert!(matches!(
            stage(&mut app, allowed),
            Stage::Reserving { total: Some(3), .. }
        ));
        accepted(&mut app, allowed, root.path());
    }

    #[tokio::test]
    async fn cancelling_tells_the_page_and_a_late_directory_is_let_go() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(4);
        drop(started(&mut app, id, false));
        drop(app.update_browser_download(Action::Cancel(id)));
        assert_eq!(sent(&app), [(id, DownloadDecision::Cancel)]);
        assert!(downloads(&mut app).0.is_empty());

        // The directory made meanwhile is not offered to the page.
        let reserved = Reserved::create(&root.path().join("cache"), "late.zip").unwrap();
        drop(app.update_browser_download(Action::Reserved(id, Ok(reserved))));
        assert!(sent(&app).is_empty());
    }

    #[tokio::test]
    async fn an_interrupted_download_resumes_and_a_failed_one_starts_again() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(5);
        drop(started(&mut app, id, false));
        accepted(&mut app, id, root.path());
        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Interrupted {
                reason: "The connection failed.".into(),
            },
        ));
        drop(app.update_browser_download(Action::Retry(id)));
        assert_eq!(sent(&app), [(id, DownloadDecision::Resume)]);
        assert!(
            matches!(
                stage(&mut app, id),
                Stage::Receiving {
                    interrupted: None,
                    resuming: true,
                    ..
                }
            ),
            "clicking Resume should show resuming state immediately before Progress arrives"
        );
        // Chromium goes on with it.
        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Progress {
                received: 2,
                total: Some(3),
            },
        ));
        assert!(matches!(
            stage(&mut app, id),
            Stage::Receiving {
                interrupted: None,
                resuming: false,
                received: 2,
                ..
            }
        ));

        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Failed {
                reason: "The page stopped, and the download with it.".into(),
            },
        ));
        assert!(matches!(
            stage(&mut app, id),
            Stage::Failed {
                retrying: false,
                ..
            }
        ));
        drop(app.update_browser_download(Action::Retry(id)));
        assert!(matches!(
            stage(&mut app, id),
            Stage::Failed { retrying: true, .. }
        ));
        assert_eq!(
            app.browser_downloads_handle.sent_retries(),
            [(id, "https://example.com/report.zip".into())]
        );
        // If no live pane is left when the engine handles the retry, the row
        // stays available with an error notice rather than vanishing.
        drop(app.browser_download_updated(id, DownloadUpdate::RetryUnavailable));
        assert!(matches!(
            stage(&mut app, id),
            Stage::Failed {
                retrying: false,
                ..
            }
        ));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|n| n.message.contains("Open a browser pane"))
        );
        // Once the engine starts the retry on a live pane, the old failed row
        // is cleared for the fresh download row.
        drop(app.update_browser_download(Action::Retry(id)));
        drop(app.browser_download_updated(id, DownloadUpdate::RetryStarted));
        assert!(downloads(&mut app).get_mut(id).is_none());
    }

    #[tokio::test]
    async fn only_the_latest_ended_rows_are_kept() {
        let (mut app, _card) = app_with_browser();
        for number in 0..ENDED_ROWS as u64 + 3 {
            let id = DownloadId::fixture(100 + number);
            drop(started(&mut app, id, true));
            drop(app.browser_download_updated(
                id,
                DownloadUpdate::Failed {
                    reason: "The connection failed.".into(),
                },
            ));
        }
        let waiting = DownloadId::fixture(99);
        drop(started(&mut app, waiting, true));
        let rows = &downloads(&mut app).0;
        assert_eq!(rows.len(), ENDED_ROWS + 1);
        assert_eq!(rows[0].id, DownloadId::fixture(103), "the oldest went");
        assert!(rows.iter().any(|row| row.id == waiting));
    }

    #[tokio::test]
    async fn a_file_not_saved_yet_outlasts_later_downloads() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let unsaved = DownloadId::fixture(1);
        drop(started(&mut app, unsaved, false));
        let path = accepted(&mut app, unsaved, root.path());
        std::fs::write(&path, b"zip").unwrap();
        let Stage::Receiving {
            reserved: Some(reserved),
            ..
        } = stage(&mut app, unsaved)
        else {
            panic!("receiving");
        };
        let file = reserved.clone().received(&path, 3).unwrap();
        drop(app.browser_download_updated(
            unsaved,
            DownloadUpdate::Finished {
                path: path.clone(),
                bytes: 3,
            },
        ));
        drop(app.update_browser_download(Action::Saved(
            unsaved,
            Err((Some(file), "The disk is full.".into())),
        )));

        for number in 0..ENDED_ROWS as u64 + 1 {
            let id = DownloadId::fixture(100 + number);
            drop(started(&mut app, id, false));
            drop(app.browser_download_updated(
                id,
                DownloadUpdate::Failed {
                    reason: "The connection failed.".into(),
                },
            ));
        }
        assert!(matches!(stage(&mut app, unsaved), Stage::Unsaved(..)));
        assert_eq!(std::fs::read(&path).unwrap(), b"zip");
        assert_eq!(downloads(&mut app).0.len(), ENDED_ROWS + 1);
    }

    #[tokio::test]
    async fn a_refused_download_shows_a_notice_without_adding_a_row() {
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(200);
        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Refused {
                name: "seventeenth.zip".into(),
            },
        ));
        assert!(downloads(&mut app).0.is_empty());
        let notice = app.status.as_ref().expect("status notice");
        assert!(
            notice.message.contains("seventeenth.zip"),
            "{}",
            notice.message
        );
    }

    #[tokio::test]
    async fn suggested_names_are_sanitized_before_they_are_shown() {
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(201);
        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Started {
                name: "invoice\u{202E}fdp.exe".into(),
                url: "https://example.com/invoice".into(),
                total: None,
                unasked: true,
            },
        ));
        assert_eq!(
            downloads(&mut app).get_mut(id).unwrap().name,
            "invoice_fdp.exe"
        );

        drop(app.browser_download_updated(
            DownloadId::fixture(202),
            DownloadUpdate::Refused {
                name: "../\u{202E}bad.exe".into(),
            },
        ));
        let notice = app.status.as_ref().expect("status notice");
        assert!(notice.message.contains("__bad.exe"), "{}", notice.message);
        assert!(!notice.message.contains('\u{202E}'));
    }

    #[tokio::test]
    async fn opening_a_saved_row_while_a_same_named_download_is_saving_keeps_both_distinct() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Downloads");
        let (mut app, _card) = app_with_browser();

        // First download completes and is saved into Downloads as `report.zip`.
        let first = DownloadId::fixture(210);
        drop(started(&mut app, first, false));
        let first_cache = accepted(&mut app, first, root.path());
        std::fs::write(&first_cache, b"one").unwrap();
        let first_saved = {
            let Stage::Receiving {
                reserved: Some(reserved),
                ..
            } = stage(&mut app, first)
            else {
                panic!("receiving");
            };
            let file = reserved.clone().received(&first_cache, 3).unwrap();
            save_into(&file, &folder, Placement::Move).unwrap()
        };
        drop(app.browser_download_updated(
            first,
            DownloadUpdate::Finished {
                path: first_cache,
                bytes: 3,
            },
        ));
        drop(app.update_browser_download(Action::Saved(first, Ok(first_saved.clone()))));
        assert!(matches!(stage(&mut app, first), Stage::Saved(at) if at == &first_saved));

        // Second download of the exact same suggested name enters `Stage::Saving`.
        let second = DownloadId::fixture(211);
        drop(started(&mut app, second, false));
        let second_cache = accepted(&mut app, second, root.path());
        std::fs::write(&second_cache, b"two").unwrap();
        let second_file = {
            let Stage::Receiving {
                reserved: Some(reserved),
                ..
            } = stage(&mut app, second)
            else {
                panic!("receiving");
            };
            reserved.clone().received(&second_cache, 3).unwrap()
        };
        drop(app.browser_download_updated(
            second,
            DownloadUpdate::Finished {
                path: second_cache,
                bytes: 3,
            },
        ));
        assert!(matches!(stage(&mut app, second), Stage::Saving));

        // Opening the first saved row while the second is still saving hands
        // the desktop the already-saved first file; Open/ShowSaved on the
        // still-saving second row emit nothing and never expose a half-moved
        // or colliding path (#8120).
        let opened = Arc::default();
        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        let open_first = app.update_browser_download(Action::Open(first));
        let open_second_while_saving = app.update_browser_download(Action::Open(second));
        let show_second_while_saving = app.update_browser_download(Action::ShowSaved(second));
        assert!(
            iced::runtime::task::into_stream(open_second_while_saving).is_none(),
            "Open on a still-saving row must be a no-op"
        );
        assert!(
            iced::runtime::task::into_stream(show_second_while_saving).is_none(),
            "ShowSaved on a still-saving row must be a no-op"
        );
        let mut stream = iced::runtime::task::into_stream(open_first).expect("open task");
        let action = stream.next().await.expect("open output");
        assert!(matches!(
            action,
            iced::runtime::Action::Output(cosmic::Action::App(Message::BrowserDocumentOpened {
                result: Ok(file_manager::Opened::WithApplication),
                ..
            }))
        ));
        assert_eq!(
            *opened.lock().unwrap(),
            vec![Url::from_file_path(&first_saved).unwrap()]
        );

        let second_saved = save_into(&second_file, &folder, Placement::Move).unwrap();
        drop(second_file);
        assert_ne!(first_saved, second_saved);
        assert_eq!(std::fs::read(&first_saved).unwrap(), b"one");
        assert_eq!(std::fs::read(&second_saved).unwrap(), b"two");
        drop(app.update_browser_download(Action::Saved(second, Ok(second_saved.clone()))));
        assert!(matches!(stage(&mut app, first), Stage::Saved(at) if at == &first_saved));
        assert!(matches!(stage(&mut app, second), Stage::Saved(at) if at == &second_saved));

        let open_second = app.update_browser_download(Action::Open(second));
        let mut stream = iced::runtime::task::into_stream(open_second).expect("open second task");
        let action = stream.next().await.expect("open second output");
        assert!(matches!(
            action,
            iced::runtime::Action::Output(cosmic::Action::App(Message::BrowserDocumentOpened {
                result: Ok(file_manager::Opened::WithApplication),
                ..
            }))
        ));
        assert_eq!(
            *opened.lock().unwrap(),
            vec![
                Url::from_file_path(&first_saved).unwrap(),
                Url::from_file_path(&second_saved).unwrap(),
            ]
        );
    }

    #[tokio::test]
    async fn cancel_during_reservation_marks_cancelled_and_cleans_up_late_reserved() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(220);

        // Start a download into `Stage::Reserving`.
        let reserve_task = started(&mut app, id, false);
        let cancelled = match stage(&mut app, id) {
            Stage::Reserving { _cancel, .. } => Arc::clone(&_cancel.0),
            _ => panic!("expected Reserving"),
        };
        assert!(!cancelled.load(Ordering::Acquire));

        // Cancelling during reservation flips the atomic flag (via RAII Drop)
        // and removes the row.
        drop(app.update_browser_download(Action::Cancel(id)));
        assert!(cancelled.load(Ordering::Acquire));
        assert!(downloads(&mut app).get_mut(id).is_none());
        drop(reserve_task);

        // Failure during reservation also flips the atomic flag via RAII Drop.
        let failed_id = DownloadId::fixture(222);
        let failed_reserve = started(&mut app, failed_id, false);
        let failed_cancelled = match stage(&mut app, failed_id) {
            Stage::Reserving { _cancel, .. } => Arc::clone(&_cancel.0),
            _ => panic!("expected Reserving"),
        };
        assert!(!failed_cancelled.load(Ordering::Acquire));
        drop(app.browser_download_updated(
            failed_id,
            DownloadUpdate::Failed {
                reason: "The page closed.".into(),
            },
        ));
        assert!(failed_cancelled.load(Ordering::Acquire));
        drop(failed_reserve);

        // Even if a late `Action::Reserved` still arrives, `release` removes
        // its private cache directory synchronously inside the release task.
        let late = Reserved::create(&root.path().join("cache"), "late.bin").unwrap();
        let cache_dir = late.path().parent().unwrap().to_path_buf();
        assert!(cache_dir.exists());
        let cleanup_task = app.update_browser_download(Action::Reserved(id, Ok(late)));
        let mut stream =
            iced::runtime::task::into_stream(cleanup_task).expect("release task must be returned");
        while stream.next().await.is_some() {}
        assert!(
            !cache_dir.exists(),
            "late Reserved after Cancel must synchronously remove its cache dir"
        );
    }

    #[tokio::test]
    async fn cancel_and_dismiss_during_saving_preserve_the_in_flight_save() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(221);

        drop(started(&mut app, id, false));
        let cached = accepted(&mut app, id, root.path());
        std::fs::write(&cached, b"payload").unwrap();
        drop(app.browser_download_updated(
            id,
            DownloadUpdate::Finished {
                path: cached,
                bytes: 7,
            },
        ));
        assert!(matches!(stage(&mut app, id), Stage::Saving));

        // Neither Cancel nor Dismiss drops an in-flight save.
        drop(app.update_browser_download(Action::Cancel(id)));
        assert!(matches!(stage(&mut app, id), Stage::Saving));
        drop(app.update_browser_download(Action::Dismiss(id)));
        assert!(matches!(stage(&mut app, id), Stage::Saving));

        let saved_path = root.path().join("Downloads/report.zip");
        drop(app.update_browser_download(Action::Saved(id, Ok(saved_path.clone()))));
        assert!(matches!(stage(&mut app, id), Stage::Saved(at) if at == &saved_path));
    }

    #[tokio::test]
    async fn downloads_outlive_closing_the_last_browser_pane() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Downloads");
        let (mut app, card) = app_with_browser();

        // Start a download into Receiving, a second into Reserving, and a third
        // into Unsaved, then remove the only browser card.
        let receiving = DownloadId::fixture(301);
        drop(started(&mut app, receiving, false));
        let recv_path = accepted(&mut app, receiving, root.path());
        std::fs::write(&recv_path, b"abc").unwrap();

        let reserving = DownloadId::fixture(302);
        drop(started(&mut app, reserving, false));

        let interrupted = DownloadId::fixture(303);
        drop(started(&mut app, interrupted, false));
        let _int_path = accepted(&mut app, interrupted, root.path());
        drop(app.browser_download_updated(
            interrupted,
            DownloadUpdate::Interrupted {
                reason: "The connection failed.".into(),
            },
        ));

        let unsaved = DownloadId::fixture(304);
        drop(started(&mut app, unsaved, false));
        let unsaved_cache = accepted(&mut app, unsaved, root.path());
        std::fs::write(&unsaved_cache, b"xyz").unwrap();
        let unsaved_file = {
            let Stage::Receiving {
                reserved: Some(reserved),
                ..
            } = stage(&mut app, unsaved)
            else {
                panic!("receiving");
            };
            reserved.clone().received(&unsaved_cache, 3).unwrap()
        };
        drop(app.browser_download_updated(
            unsaved,
            DownloadUpdate::Finished {
                path: unsaved_cache,
                bytes: 3,
            },
        ));
        drop(app.update_browser_download(Action::Saved(
            unsaved,
            Err((Some(unsaved_file), "Disk full".into())),
        )));

        let failed = DownloadId::fixture(305);
        drop(started(&mut app, failed, true));
        drop(app.browser_download_updated(
            failed,
            DownloadUpdate::Failed {
                reason: "The connection failed.".into(),
            },
        ));

        // Close the browser pane: zero browser cards remain in the window.
        assert!(app.has_live_person_browser());
        app.cards.remove(&card);
        assert!(!app.has_live_person_browser());

        // 1. Receiving download still progresses, finishes, saves, and opens.
        drop(app.browser_download_updated(
            receiving,
            DownloadUpdate::Progress {
                received: 2,
                total: Some(3),
            },
        ));
        let saved_target = {
            let Stage::Receiving {
                reserved: Some(reserved),
                received: 2,
                ..
            } = stage(&mut app, receiving)
            else {
                panic!("expected Receiving at 2 bytes");
            };
            let file = reserved.clone().received(&recv_path, 3).unwrap();
            save_into(&file, &folder, Placement::Move).unwrap()
        };
        drop(app.browser_download_updated(
            receiving,
            DownloadUpdate::Finished {
                path: recv_path,
                bytes: 3,
            },
        ));
        assert!(matches!(stage(&mut app, receiving), Stage::Saving));
        drop(app.update_browser_download(Action::Saved(receiving, Ok(saved_target.clone()))));
        assert!(matches!(stage(&mut app, receiving), Stage::Saved(at) if at == &saved_target));

        let opened = Arc::default();
        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        let open_task = app.update_browser_download(Action::Open(receiving));
        let mut stream = iced::runtime::task::into_stream(open_task).expect("open task");
        let _ = stream.next().await;
        assert_eq!(
            *opened.lock().unwrap(),
            vec![Url::from_file_path(&saved_target).unwrap()]
        );

        // 2. Reserving download finishes reservation and accepts on the bridge.
        let _ = accepted(&mut app, reserving, root.path());

        // 3. Interrupted download still resumes via the window bridge.
        drop(app.update_browser_download(Action::Retry(interrupted)));
        assert_eq!(sent(&app), [(interrupted, DownloadDecision::Resume)]);

        // 4. Unsaved download still retries moving into Downloads.
        drop(app.update_browser_download(Action::Retry(unsaved)));
        assert!(matches!(stage(&mut app, unsaved), Stage::Saving));

        // 5. Failed download does NOT delete its row or send Retry when no
        //    live person browser exists.
        drop(app.update_browser_download(Action::Retry(failed)));
        assert!(matches!(
            stage(&mut app, failed),
            Stage::Failed {
                retrying: false,
                ..
            }
        ));
        assert!(app.browser_downloads_handle.sent_retries().is_empty());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|n| n.message.contains("Open a browser pane"))
        );
    }

    #[tokio::test]
    async fn release_browser_parent_cancels_downloads_and_drops_reservations() {
        let (mut app, _card) = app_with_browser();
        let id = DownloadId::fixture(401);
        let reserve_task = started(&mut app, id, false);
        let cancelled = match stage(&mut app, id) {
            Stage::Reserving { _cancel, .. } => Arc::clone(&_cancel.0),
            _ => panic!("expected Reserving"),
        };
        assert!(!cancelled.load(Ordering::Acquire));

        app.release_browser_parent();

        assert!(app.browser_downloads_handle.take_cancel_all());
        assert!(app.browser_downloads.0.is_empty());
        assert!(
            cancelled.load(Ordering::Acquire),
            "window shutdown must cancel in-flight reservation workers"
        );
        drop(reserve_task);
    }

    fn strip_buttons(app: &Cagents) -> Vec<(String, bool, Option<String>)> {
        let mut element = app.browser_downloads_strip();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let nodes = super::super::tests::accessible_nodes(
            &mut element,
            &renderer,
            iced::Size::new(900.0, 400.0),
        );
        nodes
            .iter()
            .map(|node| node.node())
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .map(|node| {
                (
                    node.label().unwrap_or_default().to_owned(),
                    !node.is_disabled(),
                    node.description().map(str::to_owned),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn clear_completed_removes_finished_rows_and_preserves_active_and_unsaved() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _card) = app_with_browser();

        let saved = DownloadId::fixture(501);
        drop(started(&mut app, saved, false));
        let saved_cache = accepted(&mut app, saved, root.path());
        std::fs::write(&saved_cache, b"ok").unwrap();
        let saved_target = root.path().join("Downloads/done.zip");
        drop(app.browser_download_updated(
            saved,
            DownloadUpdate::Finished {
                path: saved_cache,
                bytes: 2,
            },
        ));
        drop(app.update_browser_download(Action::Saved(saved, Ok(saved_target))));

        // One row has its own Dismiss.
        let buttons = strip_buttons(&app);
        assert!(
            !buttons
                .iter()
                .any(|(label, _, _)| label == "Clear completed" || label == "Dismiss all"),
            "no bulk-clear button for a single clearable row: {buttons:?}"
        );

        let failed = DownloadId::fixture(502);
        drop(started(&mut app, failed, true));
        drop(app.browser_download_updated(
            failed,
            DownloadUpdate::Failed {
                reason: "The connection failed.".into(),
            },
        ));

        // Only completed/failed rows: header offers "Dismiss all".
        let buttons = strip_buttons(&app);
        assert!(
            buttons
                .iter()
                .any(|(label, enabled, _)| label == "Dismiss all" && *enabled),
            "strip should offer Dismiss all when every row is clearable: {buttons:?}"
        );

        // Add an active download and an unsaved file: header switches to "Clear completed".
        let active = DownloadId::fixture(503);
        drop(started(&mut app, active, true));
        let unsaved = DownloadId::fixture(504);
        drop(started(&mut app, unsaved, false));
        let unsaved_cache = accepted(&mut app, unsaved, root.path());
        std::fs::write(&unsaved_cache, b"xyz").unwrap();
        let unsaved_file = match stage(&mut app, unsaved) {
            Stage::Receiving {
                reserved: Some(reserved),
                ..
            } => reserved.clone().received(&unsaved_cache, 3).unwrap(),
            _ => panic!("expected Receiving"),
        };
        drop(app.browser_download_updated(
            unsaved,
            DownloadUpdate::Finished {
                path: unsaved_cache,
                bytes: 3,
            },
        ));
        drop(app.update_browser_download(Action::Saved(
            unsaved,
            Err((Some(unsaved_file), "Disk full".into())),
        )));
        let retrying = DownloadId::fixture(505);
        drop(started(&mut app, retrying, true));
        drop(app.browser_download_updated(
            retrying,
            DownloadUpdate::Failed {
                reason: "The connection failed.".into(),
            },
        ));
        drop(app.update_browser_download(Action::Retry(retrying)));
        assert!(matches!(
            stage(&mut app, retrying),
            Stage::Failed { retrying: true, .. }
        ));

        let buttons = strip_buttons(&app);
        assert!(
            buttons
                .iter()
                .any(|(label, enabled, _)| label == "Clear completed" && *enabled),
            "strip should offer Clear completed while active/unsaved/retrying rows remain: {buttons:?}"
        );

        drop(app.update_browser_download(Action::ClearCompleted));
        let remaining: Vec<DownloadId> = downloads(&mut app).0.iter().map(|d| d.id).collect();
        assert_eq!(remaining, vec![active, unsaved, retrying]);
        let buttons = strip_buttons(&app);
        assert!(
            !buttons
                .iter()
                .any(|(label, _, _)| label == "Clear completed" || label == "Dismiss all"),
            "no bulk-clear button once only active/unsaved rows remain: {buttons:?}"
        );
    }

    #[tokio::test]
    async fn failed_download_explains_disabled_retry_when_no_browser_is_open() {
        let (mut app, card) = app_with_browser();
        let failed = DownloadId::fixture(510);
        drop(started(&mut app, failed, true));
        drop(app.browser_download_updated(
            failed,
            DownloadUpdate::Failed {
                reason: "The connection failed.".into(),
            },
        ));

        let buttons = strip_buttons(&app);
        assert!(
            buttons
                .iter()
                .any(|(label, enabled, _)| label == "Try again" && *enabled),
            "failed row should have enabled Try again while a live browser exists: {buttons:?}"
        );

        // Close the browser pane: Try again stays visible, disabled, with an explanation.
        app.cards.remove(&card);
        let buttons = strip_buttons(&app);
        let retry = buttons
            .iter()
            .find(|(label, _, _)| label == "Try again")
            .expect("Try again must not silently vanish without a live browser");
        assert!(
            !retry.1,
            "Try again should be disabled without a live browser"
        );
        assert_eq!(
            retry.2.as_deref(),
            Some("Open a browser pane to download again")
        );
    }
}
