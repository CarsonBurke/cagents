//! Files the person's page downloads, in a strip under the page.
//!
//! Chromium downloads each file itself, so the page's cookies, redirects and
//! form posts apply, into a private directory of the browser cache made for
//! it, where nothing else sees a partial file. Once it is all there, it is
//! checked and moved into the person's Downloads folder, as any browser
//! saves a download, and its row offers to open it or show it there.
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

/// The most rows of downloads that ended a pane keeps; older ones go.
const ENDED_ROWS: usize = 8;

/// The width of a download's progress bar.
const PROGRESS_WIDTH: f32 = 120.0;

/// The pane's downloads, oldest first.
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
    Failed(String),
}

impl Stage {
    fn under_way(&self) -> bool {
        matches!(
            self,
            Self::Asking { .. } | Self::Reserving { .. } | Self::Receiving { .. } | Self::Saving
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
}

impl Downloads {
    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.0.iter_mut().find(|download| download.id == id)
    }

    fn remove(&mut self, id: DownloadId) -> Option<Download> {
        let index = self.0.iter().position(|download| download.id == id)?;
        Some(self.0.remove(index))
    }

    /// Lets the oldest rows of downloads that ended go, beyond
    /// [`ENDED_ROWS`].
    fn forget_old(&mut self) {
        let ended = self
            .0
            .iter()
            .filter(|download| !download.stage.under_way())
            .count();
        let mut excess = ended.saturating_sub(ENDED_ROWS);
        self.0.retain(|download| {
            let forget = excess > 0 && !download.stage.under_way();
            excess -= usize::from(forget);
            !forget
        });
    }
}

fn message(card: CardId, action: Action) -> Message {
    Message::BrowserDownload(card, action)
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
    fn browser_downloads_mut(&mut self, card: CardId) -> Option<&mut Downloads> {
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Browser(browser)) => Some(&mut browser.downloads),
            _ => None,
        }
    }

    fn browser_download_mut(&mut self, card: CardId, id: DownloadId) -> Option<&mut Download> {
        self.browser_downloads_mut(card)?.get_mut(id)
    }

    /// Tells the page what becomes of download `id`.
    fn decide_browser_download(&self, card: CardId, id: DownloadId, decision: DownloadDecision) {
        if let Some(CardRuntime::Browser(browser)) = self.cards.get(&card)
            && let Err(error) = browser.handle.decide_download(id, decision)
        {
            tracing::debug!(%error, "a download's page is gone");
        }
    }

    /// Makes download `id` a directory to be written into.
    fn reserve_browser_download(
        &mut self,
        card: CardId,
        id: DownloadId,
        total: Option<u64>,
    ) -> Task<Message> {
        let Some(download) = self.browser_download_mut(card, id) else {
            return Task::none();
        };
        let Some(cache) = crate::browser_cache::directory() else {
            download.stage = Stage::Failed("There's no cache folder to download into.".into());
            self.decide_browser_download(card, id, DownloadDecision::Cancel);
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
                message(card, Action::Reserved(id, result))
            },
        )
    }

    /// Download `id` ended, for the person's eyes: rows of older ones that
    /// ended go beyond [`ENDED_ROWS`].
    fn browser_download_ended(&mut self, card: CardId, id: DownloadId, stage: Stage) {
        if let Some(downloads) = self.browser_downloads_mut(card)
            && let Some(download) = downloads.get_mut(id)
        {
            download.stage = stage;
            downloads.forget_old();
        }
    }

    /// How download `id` of the page in `card` is getting on.
    pub(super) fn browser_download_updated(
        &mut self,
        card: CardId,
        id: DownloadId,
        update: DownloadUpdate,
    ) -> Task<Message> {
        let Some(downloads) = self.browser_downloads_mut(card) else {
            return Task::none();
        };
        match update {
            DownloadUpdate::Started {
                name,
                url,
                total,
                unasked,
            } => {
                downloads.0.push(Download {
                    id,
                    name: display_name(&name),
                    url,
                    stage: Stage::Asking { total },
                });
                if unasked {
                    Task::none()
                } else {
                    self.reserve_browser_download(card, id, total)
                }
            }
            DownloadUpdate::Refused { name } => {
                let name = display_name(&name);
                self.status = Some(TransientNotice::error(format!(
                    "{name} wasn't downloaded: the page has too many downloads under way"
                )));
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
                }) = downloads.get_mut(id)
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
                }) = downloads.get_mut(id)
                {
                    *interrupted = Some(reason);
                    *resuming = false;
                }
                Task::none()
            }
            DownloadUpdate::Finished { path, bytes } => {
                let Some(download) = downloads.get_mut(id) else {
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
                        message(card, Action::Saved(id, result))
                    },
                )
            }
            DownloadUpdate::Failed { reason } => {
                let Some(download) = downloads.get_mut(id) else {
                    return Task::none();
                };
                let stage = std::mem::replace(&mut download.stage, Stage::Failed(reason));
                downloads.forget_old();
                match stage {
                    Stage::Receiving {
                        reserved: Some(reserved),
                        ..
                    } => release(reserved),
                    _ => Task::none(),
                }
            }
        }
    }

    pub(super) fn update_browser_download(
        &mut self,
        card: CardId,
        action: Action,
    ) -> Task<Message> {
        match action {
            Action::Allow(id) => match self.browser_download_mut(card, id) {
                Some(Download {
                    stage: Stage::Asking { total },
                    ..
                }) => {
                    let total = *total;
                    self.reserve_browser_download(card, id, total)
                }
                _ => Task::none(),
            },
            Action::Reserved(id, result) => {
                let Some(download) = self
                    .browser_download_mut(card, id)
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
                        self.decide_browser_download(card, id, DownloadDecision::Accept(path));
                    }
                    Err(error) => {
                        self.browser_download_ended(
                            card,
                            id,
                            Stage::Failed(format!("The file couldn't be written: {error}")),
                        );
                        self.decide_browser_download(card, id, DownloadDecision::Cancel);
                    }
                }
                Task::none()
            }
            Action::Saved(id, result) => {
                if !self
                    .browser_download_mut(card, id)
                    .is_some_and(|download| matches!(download.stage, Stage::Saving))
                {
                    return Task::none();
                }
                let stage = match result {
                    Ok(path) => {
                        if let (Some(download), Some(name)) =
                            (self.browser_download_mut(card, id), path.file_name())
                        {
                            download.name = name.to_string_lossy().into_owned();
                        }
                        Stage::Saved(path)
                    }
                    Err((Some(file), reason)) => Stage::Unsaved(file, reason),
                    Err((None, reason)) => Stage::Failed(reason),
                };
                self.browser_download_ended(card, id, stage);
                Task::none()
            }
            Action::Cancel(id) => {
                let Some(downloads) = self.browser_downloads_mut(card) else {
                    return Task::none();
                };
                if !downloads.get_mut(id).is_some_and(|download| {
                    matches!(
                        download.stage,
                        Stage::Asking { .. } | Stage::Reserving { .. } | Stage::Receiving { .. }
                    )
                }) {
                    return Task::none();
                }
                let Some(download) = downloads.remove(id) else {
                    return Task::none();
                };
                self.decide_browser_download(card, id, DownloadDecision::Cancel);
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
                let Some(download) = self.browser_download_mut(card, id) else {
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
                        self.decide_browser_download(card, id, DownloadDecision::Resume);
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
                                message(card, Action::Saved(id, result))
                            },
                        )
                    }
                    Stage::Failed(_) => {
                        // It starts again as a download of its own.
                        let url = download.url.clone();
                        if let Some(downloads) = self.browser_downloads_mut(card) {
                            downloads.remove(id);
                        }
                        if let Some(CardRuntime::Browser(browser)) = self.cards.get(&card)
                            && let Err(error) = browser.handle.retry_download(url)
                        {
                            self.status = Some(TransientNotice::error(format!(
                                "The download couldn't start again: {error}"
                            )));
                        }
                        Task::none()
                    }
                    _ => Task::none(),
                }
            }
            Action::Open(id) => {
                let Some(Download {
                    stage: Stage::Saved(path),
                    ..
                }) = self.browser_download_mut(card, id)
                else {
                    return Task::none();
                };
                let Ok(url) = Url::from_file_path(&*path) else {
                    return Task::none();
                };
                let opened = self.system_url_opener.open_tracked(url);
                cosmic::task::future(async move {
                    Message::BrowserDocumentOpened(
                        opened.await.map(drop).map_err(|error| error.into_message()),
                    )
                })
            }
            Action::ShowSaved(id) => {
                let Some(Download {
                    stage: Stage::Saved(path),
                    ..
                }) = self.browser_download_mut(card, id)
                else {
                    return Task::none();
                };
                let path = path.clone();
                cosmic::task::future(async move {
                    Message::FileRevealed(file_manager::reveal(&path).await)
                })
            }
            Action::Dismiss(id) => {
                let Some(downloads) = self.browser_downloads_mut(card) else {
                    return Task::none();
                };
                if downloads
                    .get_mut(id)
                    .is_some_and(|download| download.stage.under_way())
                {
                    return self.update_browser_download(card, Action::Cancel(id));
                }
                // An unsaved file's cache goes off the UI thread.
                downloads.remove(id);
                Task::none()
            }
        }
    }

    /// The strip under the page, while there are downloads to show.
    pub(super) fn browser_downloads_view<'a>(
        &'a self,
        card: CardId,
        downloads: &'a Downloads,
    ) -> Option<Element<'a, Message>> {
        if downloads.0.is_empty() {
            return None;
        }
        let rows: Vec<Element<'a, Message>> = downloads
            .0
            .iter()
            .rev()
            .map(|download| download_row(card, download))
            .collect();
        let row_height = ROW_HEIGHT;
        let list = widget::scrollable(
            widget::container(widget::column::with_children(rows)).padding([0.0, space::S]),
        )
        .height(Length::Shrink);
        Some(
            widget::column::with_children(vec![
                crate::design::horizontal_rule(),
                widget::container(list)
                    .width(Length::Fill)
                    .max_height(VISIBLE_ROWS * row_height + space::XS * 2.0)
                    .padding([space::XS, 0.0])
                    .class(cosmic::theme::Container::Background)
                    .into(),
            ])
            .into(),
        )
    }
}

fn download_row<'a>(card: CardId, download: &'a Download) -> Element<'a, Message> {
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
        Stage::Unsaved(_, reason) | Stage::Failed(reason) => (reason.clone(), glyph(Icon::Warning)),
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
        button.on_press(message(card, action)).into()
    };
    let close = |label: &'static str, action: Action| -> Element<'a, Message> {
        crate::ui_controls::icon_button(Icon::Close, label)
            .on_press(message(card, action))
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
            children.push(button("Show in folder", Action::ShowSaved(id), false));
            children.push(close("Dismiss", Action::Dismiss(id)));
        }
        Stage::Unsaved(..) => {
            children.push(button("Try again", Action::Retry(id), true));
            children.push(close("Discard", Action::Dismiss(id)));
        }
        Stage::Failed(_) => {
            children.push(button("Try again", Action::Retry(id), false));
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
                address_focused: false,
                address_error: false,
                cursor: None,
                load_state: None,
                document: None,
                downloads: Downloads::default(),
                profile: None,
                driven: false,
                agent_connected: false,
            })),
        );
        (app, card)
    }

    fn downloads(app: &mut Cagents, card: CardId) -> &mut Downloads {
        app.browser_downloads_mut(card).unwrap()
    }

    fn stage(app: &mut Cagents, card: CardId, id: DownloadId) -> &Stage {
        &downloads(app, card).get_mut(id).expect("a row").stage
    }

    fn sent(app: &Cagents, card: CardId) -> Vec<(DownloadId, DownloadDecision)> {
        match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.handle.sent_download_decisions(),
            _ => panic!("a browser"),
        }
    }

    fn started(app: &mut Cagents, card: CardId, id: DownloadId, unasked: bool) -> Task<Message> {
        app.browser_download_updated(
            card,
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
    fn accepted(app: &mut Cagents, card: CardId, id: DownloadId, root: &Path) -> PathBuf {
        let reserved = Reserved::create(&root.join("cache"), "report.zip").unwrap();
        let path = reserved.path().to_owned();
        if let Stage::Asking { total } = *stage(app, card, id) {
            let (_cancel, _) = ReservationCancel::new();
            downloads(app, card).get_mut(id).unwrap().stage = Stage::Reserving { total, _cancel };
        }
        drop(app.update_browser_download(card, Action::Reserved(id, Ok(reserved))));
        assert_eq!(
            sent(app, card),
            [(id, DownloadDecision::Accept(path.clone()))]
        );
        path
    }

    #[tokio::test]
    async fn a_finished_download_is_checked_and_moved_into_downloads() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(1);
        drop(started(&mut app, card, id, false));
        let path = accepted(&mut app, card, id, root.path());
        std::fs::write(&path, b"zip").unwrap();

        // What the blocking task does with the reservation.
        let Stage::Receiving {
            reserved: Some(reserved),
            ..
        } = stage(&mut app, card, id)
        else {
            panic!("receiving");
        };
        let file = reserved.clone().received(&path, 3).unwrap();
        let folder = root.path().join("Downloads");
        let saved = save_into(&file, &folder, Placement::Move).unwrap();
        drop(file);
        drop(app.browser_download_updated(
            card,
            id,
            DownloadUpdate::Finished {
                path: path.clone(),
                bytes: 3,
            },
        ));
        assert!(matches!(stage(&mut app, card, id), Stage::Saving));
        drop(app.update_browser_download(card, Action::Saved(id, Ok(saved.clone()))));
        assert!(matches!(stage(&mut app, card, id), Stage::Saved(at) if at == &saved));
        assert_eq!(std::fs::read(&saved).unwrap(), b"zip");
        assert!(!path.exists(), "moved out of the cache");
    }

    #[tokio::test]
    async fn one_the_page_starts_by_itself_waits_to_be_allowed_or_blocked() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, card) = app_with_browser();
        let blocked = DownloadId::fixture(2);
        drop(started(&mut app, card, blocked, true));
        assert!(matches!(
            stage(&mut app, card, blocked),
            Stage::Asking { .. }
        ));
        assert!(sent(&app, card).is_empty(), "nothing is decided yet");
        drop(app.update_browser_download(card, Action::Cancel(blocked)));
        assert_eq!(sent(&app, card), [(blocked, DownloadDecision::Cancel)]);
        assert!(downloads(&mut app, card).get_mut(blocked).is_none());

        let allowed = DownloadId::fixture(3);
        drop(started(&mut app, card, allowed, true));
        drop(app.update_browser_download(card, Action::Allow(allowed)));
        assert!(matches!(
            stage(&mut app, card, allowed),
            Stage::Reserving { total: Some(3), .. }
        ));
        accepted(&mut app, card, allowed, root.path());
    }

    #[tokio::test]
    async fn cancelling_tells_the_page_and_a_late_directory_is_let_go() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(4);
        drop(started(&mut app, card, id, false));
        drop(app.update_browser_download(card, Action::Cancel(id)));
        assert_eq!(sent(&app, card), [(id, DownloadDecision::Cancel)]);
        assert!(downloads(&mut app, card).0.is_empty());

        // The directory made meanwhile is not offered to the page.
        let reserved = Reserved::create(&root.path().join("cache"), "late.zip").unwrap();
        drop(app.update_browser_download(card, Action::Reserved(id, Ok(reserved))));
        assert!(sent(&app, card).is_empty());
    }

    #[tokio::test]
    async fn an_interrupted_download_resumes_and_a_failed_one_starts_again() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(5);
        drop(started(&mut app, card, id, false));
        accepted(&mut app, card, id, root.path());
        drop(app.browser_download_updated(
            card,
            id,
            DownloadUpdate::Interrupted {
                reason: "The connection failed.".into(),
            },
        ));
        drop(app.update_browser_download(card, Action::Retry(id)));
        assert_eq!(sent(&app, card), [(id, DownloadDecision::Resume)]);
        assert!(
            matches!(
                stage(&mut app, card, id),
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
            card,
            id,
            DownloadUpdate::Progress {
                received: 2,
                total: Some(3),
            },
        ));
        assert!(matches!(
            stage(&mut app, card, id),
            Stage::Receiving {
                interrupted: None,
                resuming: false,
                received: 2,
                ..
            }
        ));

        drop(app.browser_download_updated(
            card,
            id,
            DownloadUpdate::Failed {
                reason: "The page stopped, and the download with it.".into(),
            },
        ));
        assert!(matches!(stage(&mut app, card, id), Stage::Failed(_)));
        drop(app.update_browser_download(card, Action::Retry(id)));
        assert!(downloads(&mut app, card).get_mut(id).is_none());
    }

    #[tokio::test]
    async fn only_the_latest_ended_rows_are_kept() {
        let (mut app, card) = app_with_browser();
        for number in 0..ENDED_ROWS as u64 + 3 {
            let id = DownloadId::fixture(100 + number);
            drop(started(&mut app, card, id, true));
            drop(app.browser_download_updated(
                card,
                id,
                DownloadUpdate::Failed {
                    reason: "The connection failed.".into(),
                },
            ));
        }
        let waiting = DownloadId::fixture(99);
        drop(started(&mut app, card, waiting, true));
        let rows = &downloads(&mut app, card).0;
        assert_eq!(rows.len(), ENDED_ROWS + 1);
        assert_eq!(rows[0].id, DownloadId::fixture(103), "the oldest went");
        assert!(rows.iter().any(|row| row.id == waiting));
    }

    #[tokio::test]
    async fn a_refused_download_shows_a_notice_without_adding_a_row() {
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(200);
        drop(app.browser_download_updated(
            card,
            id,
            DownloadUpdate::Refused {
                name: "seventeenth.zip".into(),
            },
        ));
        assert!(downloads(&mut app, card).0.is_empty());
        let notice = app.status.as_ref().expect("status notice");
        assert!(
            notice.message.contains("seventeenth.zip"),
            "{}",
            notice.message
        );
    }

    #[tokio::test]
    async fn suggested_names_are_sanitized_before_they_are_shown() {
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(201);
        drop(app.browser_download_updated(
            card,
            id,
            DownloadUpdate::Started {
                name: "invoice\u{202E}fdp.exe".into(),
                url: "https://example.com/invoice".into(),
                total: None,
                unasked: true,
            },
        ));
        assert_eq!(
            downloads(&mut app, card).get_mut(id).unwrap().name,
            "invoice_fdp.exe"
        );

        drop(app.browser_download_updated(
            card,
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
        let (mut app, card) = app_with_browser();

        // First download completes and is saved into Downloads as `report.zip`.
        let first = DownloadId::fixture(210);
        drop(started(&mut app, card, first, false));
        let first_cache = accepted(&mut app, card, first, root.path());
        std::fs::write(&first_cache, b"one").unwrap();
        let first_saved = {
            let Stage::Receiving {
                reserved: Some(reserved),
                ..
            } = stage(&mut app, card, first)
            else {
                panic!("receiving");
            };
            let file = reserved.clone().received(&first_cache, 3).unwrap();
            save_into(&file, &folder, Placement::Move).unwrap()
        };
        drop(app.browser_download_updated(
            card,
            first,
            DownloadUpdate::Finished {
                path: first_cache,
                bytes: 3,
            },
        ));
        drop(app.update_browser_download(card, Action::Saved(first, Ok(first_saved.clone()))));
        assert!(matches!(stage(&mut app, card, first), Stage::Saved(at) if at == &first_saved));

        // Second download of the exact same suggested name enters `Stage::Saving`.
        let second = DownloadId::fixture(211);
        drop(started(&mut app, card, second, false));
        let second_cache = accepted(&mut app, card, second, root.path());
        std::fs::write(&second_cache, b"two").unwrap();
        let second_file = {
            let Stage::Receiving {
                reserved: Some(reserved),
                ..
            } = stage(&mut app, card, second)
            else {
                panic!("receiving");
            };
            reserved.clone().received(&second_cache, 3).unwrap()
        };
        drop(app.browser_download_updated(
            card,
            second,
            DownloadUpdate::Finished {
                path: second_cache,
                bytes: 3,
            },
        ));
        assert!(matches!(stage(&mut app, card, second), Stage::Saving));

        // Opening the first saved row while the second is still saving hands
        // the desktop the already-saved first file; Open/ShowSaved on the
        // still-saving second row emit nothing and never expose a half-moved
        // or colliding path (#8120).
        let opened = Arc::default();
        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        let open_first = app.update_browser_download(card, Action::Open(first));
        let open_second_while_saving = app.update_browser_download(card, Action::Open(second));
        let show_second_while_saving = app.update_browser_download(card, Action::ShowSaved(second));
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
            iced::runtime::Action::Output(cosmic::Action::App(Message::BrowserDocumentOpened(Ok(
                ()
            ))))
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
        drop(app.update_browser_download(card, Action::Saved(second, Ok(second_saved.clone()))));
        assert!(matches!(stage(&mut app, card, first), Stage::Saved(at) if at == &first_saved));
        assert!(matches!(stage(&mut app, card, second), Stage::Saved(at) if at == &second_saved));

        let open_second = app.update_browser_download(card, Action::Open(second));
        let mut stream = iced::runtime::task::into_stream(open_second).expect("open second task");
        let action = stream.next().await.expect("open second output");
        assert!(matches!(
            action,
            iced::runtime::Action::Output(cosmic::Action::App(Message::BrowserDocumentOpened(Ok(
                ()
            ))))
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
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(220);

        // Start a download into `Stage::Reserving`.
        let reserve_task = started(&mut app, card, id, false);
        let cancelled = match stage(&mut app, card, id) {
            Stage::Reserving { _cancel, .. } => Arc::clone(&_cancel.0),
            _ => panic!("expected Reserving"),
        };
        assert!(!cancelled.load(Ordering::Acquire));

        // Cancelling during reservation flips the atomic flag (via RAII Drop)
        // and removes the row.
        drop(app.update_browser_download(card, Action::Cancel(id)));
        assert!(cancelled.load(Ordering::Acquire));
        assert!(downloads(&mut app, card).get_mut(id).is_none());
        drop(reserve_task);

        // Failure during reservation also flips the atomic flag via RAII Drop.
        let failed_id = DownloadId::fixture(222);
        let failed_reserve = started(&mut app, card, failed_id, false);
        let failed_cancelled = match stage(&mut app, card, failed_id) {
            Stage::Reserving { _cancel, .. } => Arc::clone(&_cancel.0),
            _ => panic!("expected Reserving"),
        };
        assert!(!failed_cancelled.load(Ordering::Acquire));
        drop(app.browser_download_updated(
            card,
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
        let cleanup_task = app.update_browser_download(card, Action::Reserved(id, Ok(late)));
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
        let (mut app, card) = app_with_browser();
        let id = DownloadId::fixture(221);

        drop(started(&mut app, card, id, false));
        let cached = accepted(&mut app, card, id, root.path());
        std::fs::write(&cached, b"payload").unwrap();
        drop(app.browser_download_updated(
            card,
            id,
            DownloadUpdate::Finished {
                path: cached,
                bytes: 7,
            },
        ));
        assert!(matches!(stage(&mut app, card, id), Stage::Saving));

        // Neither Cancel nor Dismiss drops an in-flight save.
        drop(app.update_browser_download(card, Action::Cancel(id)));
        assert!(matches!(stage(&mut app, card, id), Stage::Saving));
        drop(app.update_browser_download(card, Action::Dismiss(id)));
        assert!(matches!(stage(&mut app, card, id), Stage::Saving));

        let saved_path = root.path().join("Downloads/report.zip");
        drop(app.update_browser_download(card, Action::Saved(id, Ok(saved_path.clone()))));
        assert!(matches!(stage(&mut app, card, id), Stage::Saved(at) if at == &saved_path));
    }
}
