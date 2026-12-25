//! What a browser pane shows for a PDF that Chromium's viewer cannot open
//! inline (an agent's pane).
//!
//! The PDF is fetched inside the CEF host using the pane's own request context
//! and read in the pane through [`PdfDocument`], or offered as a download or
//! to the application the desktop opens it with. The browser's page stays
//! loaded underneath, hidden, so its history, address and reload work as
//! before, and navigating anywhere else puts it back on screen.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::browser::{
    DocumentArrival, PdfFetchUpdate, Placement, ReceivedFile, Reserved, UnrenderableDocument,
    save_into,
};
use crate::pdf_viewer::{PdfAction, PdfDocument};

/// Identifies the current document and fetch attempt.
static GENERATIONS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchFailure {
    PreviewTooLarge,
    Other(String),
}

impl From<&str> for FetchFailure {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

pub(super) struct BrowserDocument {
    document: UnrenderableDocument,
    generation: u64,
    viewer: Option<PdfDocument>,
    fetch: Fetch,
    /// What the fetch running or finished was started for.
    intent: Intent,
    /// Where the reader saved the file, once they have.
    saved: Option<PathBuf>,
    saving: bool,
    /// Private cache directory reserved for a host-side CEF agent PDF fetch.
    reserved: Option<Reserved>,
    /// The pane hibernated under it, so the next document is this page opened
    /// again, not one that replaces it.
    slept: bool,
}

enum Fetch {
    Idle,
    Running {
        received: u64,
        total: Option<u64>,
    },
    Done(ReceivedFile),
    Failed(FetchFailure),
    /// The reader stopped loading a PDF.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    View,
    Save,
    Open,
}

#[derive(Debug, Clone)]
pub enum Action {
    Reserved(u64, Result<Reserved, String>),
    Fetched(u64, Result<ReceivedFile, FetchFailure>),
    Viewer(u64, PdfAction),
    Saved(u64, Result<PathBuf, String>),
    Download,
    OpenExternally,
    Retry,
    Cancel,
    ShowSaved,
}

impl BrowserDocument {
    pub(super) fn url(&self) -> &Url {
        &self.document.url
    }

    /// Whether this still answers for a page the browser reported again, as
    /// after hibernating: a document that failed is worth another try.
    pub(super) fn holds(&self, document: &UnrenderableDocument) -> bool {
        self.document.url == document.url
            && !matches!(self.fetch, Fetch::Failed(_) | Fetch::Stopped)
    }

    /// Renders the open PDF's pages again for a display of another density.
    pub(super) fn rescale(&mut self, card: CardId, scale_factor: f32) -> Task<Message> {
        let generation = self.generation;
        self.viewer.as_mut().map_or_else(Task::none, |viewer| {
            viewer.set_scale_factor(scale_factor).map(move |action| {
                cosmic::Action::App(Message::BrowserDocument(
                    card,
                    Action::Viewer(generation, action),
                ))
            })
        })
    }

    /// Renders the open PDF's pages again for `theme`, unless the reader
    /// chose a tone themselves.
    pub(super) fn retone(&mut self, card: CardId, theme: &cosmic::Theme) -> Task<Message> {
        let generation = self.generation;
        self.viewer.as_mut().map_or_else(Task::none, |viewer| {
            viewer
                .set_theme_tone(crate::pdf_viewer::theme_tone(theme))
                .map(move |action| {
                    cosmic::Action::App(Message::BrowserDocument(
                        card,
                        Action::Viewer(generation, action),
                    ))
                })
        })
    }
}

pub(super) fn downloads_directory() -> Option<PathBuf> {
    let dirs = directories::UserDirs::new()?;
    Some(
        dirs.download_dir()
            .map_or_else(|| dirs.home_dir().join("Downloads"), Path::to_path_buf),
    )
}

/// A file's name for the reader, from the URL when nothing has been fetched.
fn display_name(document: &UnrenderableDocument, fetch: &Fetch) -> String {
    if let Fetch::Done(fetched) = fetch {
        return fetched.file_name();
    }
    document
        .url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .map(str::to_owned)
        .or_else(|| document.url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "this file".to_owned())
}

fn suggested_pdf_name(url: &Url) -> String {
    let segment = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .unwrap_or("document.pdf");
    if segment.to_ascii_lowercase().ends_with(".pdf") {
        segment.to_owned()
    } else {
        format!("{segment}.pdf")
    }
}

impl Cagents {
    /// Cancels an active host-side PDF fetch on `card`, if any.
    fn cancel_host_pdf_fetch(&self, card: CardId, job: u64) {
        if let Some(CardRuntime::Browser(browser)) = self.cards.get(&card) {
            let _ = browser.handle.cancel_pdf_fetch(job);
        }
    }

    /// The browser loaded a page it could not show.
    pub(super) fn browser_document_found(
        &mut self,
        card: CardId,
        document: UnrenderableDocument,
    ) -> Task<Message> {
        let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        if browser
            .document
            .as_ref()
            .is_some_and(|current| current.holds(&document))
        {
            return Task::none();
        }
        let prior_job = browser.document.as_ref().and_then(|current| {
            matches!(current.fetch, Fetch::Running { .. }).then_some(current.generation)
        });
        let pdf = document.is_pdf();
        browser.document = Some(Box::new(BrowserDocument {
            document,
            generation: GENERATIONS.fetch_add(1, Ordering::Relaxed),
            fetch: Fetch::Idle,
            intent: Intent::View,
            viewer: None,
            saved: None,
            saving: false,
            reserved: None,
            slept: false,
        }));
        if let Some(job) = prior_job {
            self.cancel_host_pdf_fetch(card, job);
        }
        if pdf {
            self.start_browser_document_fetch(card, Intent::View)
        } else {
            Task::none()
        }
    }

    /// The browser moved to `url`; a document for another page is put away.
    /// A fragment, such as a PDF link's `#page=2`, is the same document.
    pub(super) fn browser_document_left(&mut self, card: CardId, url: &Url) {
        let without_fragment = |url: &Url| {
            let mut url = url.clone();
            url.set_fragment(None);
            url
        };
        if self
            .browser_document_mut(card, None)
            .is_some_and(|document| without_fragment(document.url()) != without_fragment(url))
        {
            self.put_browser_document_away(card);
        }
    }

    /// The browser of `card` closed until the pane is shown again.
    pub(super) fn browser_document_slept(&mut self, card: CardId) {
        if let Some(document) = self.browser_document_mut(card, None) {
            document.slept = true;
        }
    }

    /// The browser began a new document, even at the same address, as a reload
    /// does: what the last one showed is put away, and the browser reports the
    /// new one if it can't show it either. A page opened again after its pane
    /// hibernated keeps its document, and the reader their place in it; one
    /// that failed to load then starts nothing, and is reloaded.
    pub(super) fn browser_document_replaced(&mut self, card: CardId, arrival: DocumentArrival) {
        if self
            .browser_document_mut(card, None)
            .is_some_and(|document| {
                let slept = std::mem::take(&mut document.slept);
                !slept || arrival == DocumentArrival::Reload
            })
        {
            self.put_browser_document_away(card);
        }
    }

    /// Puts `card`'s document away and shows its page, stopping a fetch under
    /// way.
    fn put_browser_document_away(&mut self, card: CardId) {
        let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) else {
            return;
        };
        if let Some(document) = browser.document.take()
            && matches!(document.fetch, Fetch::Running { .. })
        {
            self.cancel_host_pdf_fetch(card, document.generation);
        }
    }

    /// Progress or outcome of an agent pane's host-side PDF fetch.
    pub(super) fn browser_document_pdf_fetch(
        &mut self,
        card: CardId,
        job: u64,
        update: PdfFetchUpdate,
    ) -> Task<Message> {
        let Some(document) = self
            .browser_document_mut(card, Some(job))
            .filter(|document| matches!(document.fetch, Fetch::Running { .. }))
        else {
            return Task::none();
        };
        match update {
            PdfFetchUpdate::Progress { received, total } => {
                document.fetch = Fetch::Running { received, total };
                Task::none()
            }
            PdfFetchUpdate::TooLarge => {
                document.reserved = None;
                document.fetch = Fetch::Failed(FetchFailure::PreviewTooLarge);
                Task::none()
            }
            PdfFetchUpdate::Failed { reason } => {
                document.reserved = None;
                document.fetch = Fetch::Failed(FetchFailure::Other(reason));
                Task::none()
            }
            PdfFetchUpdate::Finished { path, bytes } => {
                let Some(reserved) = document.reserved.take() else {
                    return Task::none();
                };
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        reserved.received(&path, bytes).and_then(|file| {
                            if file.is_pdf {
                                Ok(file)
                            } else {
                                Err("The site didn't send a PDF.".to_owned())
                            }
                        })
                    })
                    .await
                    .unwrap_or_else(|_| Err("The file couldn't be checked.".to_owned()))
                    .map_err(FetchFailure::Other);
                    Message::BrowserDocument(card, Action::Fetched(job, result))
                })
            }
        }
    }

    fn browser_document_mut(
        &mut self,
        card: CardId,
        generation: Option<u64>,
    ) -> Option<&mut BrowserDocument> {
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Browser(browser)) => {
                browser.document.as_deref_mut().filter(|document| {
                    generation.is_none_or(|generation| document.generation == generation)
                })
            }
            _ => None,
        }
    }

    fn start_browser_document_fetch(&mut self, card: CardId, intent: Intent) -> Task<Message> {
        let Some(cache) = crate::browser_cache::directory() else {
            if let Some(document) = self.browser_document_mut(card, None) {
                document.fetch = Fetch::Failed("There's no cache folder to download into.".into());
            }
            return Task::none();
        };
        let Some(document) = self.browser_document_mut(card, None) else {
            return Task::none();
        };
        let prior_job =
            matches!(document.fetch, Fetch::Running { .. }).then_some(document.generation);
        let generation = GENERATIONS.fetch_add(1, Ordering::Relaxed);
        document.generation = generation;
        document.intent = intent;
        document.reserved = None;
        document.fetch = Fetch::Running {
            received: 0,
            total: None,
        };
        let suggested = suggested_pdf_name(&document.document.url);
        if let Some(job) = prior_job {
            self.cancel_host_pdf_fetch(card, job);
        }
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::browser_cache::prune(&cache, std::time::SystemTime::now());
                Reserved::create(&cache, &suggested).map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(|_| Err("The download was interrupted.".to_owned()));
            Message::BrowserDocument(card, Action::Reserved(generation, result))
        })
    }

    pub(super) fn update_browser_document(
        &mut self,
        card: CardId,
        action: Action,
    ) -> Task<Message> {
        match action {
            Action::Reserved(generation, result) => {
                let Some(document) = self
                    .browser_document_mut(card, Some(generation))
                    .filter(|document| matches!(document.fetch, Fetch::Running { .. }))
                else {
                    // Cancelled or navigated away meanwhile; dropping Reserved
                    // removes its cache directory off the UI thread.
                    return Task::none();
                };
                match result {
                    Ok(reserved) => {
                        let path = reserved.path().to_owned();
                        let url = document.document.url.as_str().to_owned();
                        let user_agent = document.document.user_agent().to_owned();
                        let max_bytes = (document.intent == Intent::View)
                            .then_some(cagents_ui_kit::editor::MAX_DOCUMENT_BYTES);
                        document.reserved = Some(reserved);
                        if let Some(CardRuntime::Browser(browser)) = self.cards.get(&card)
                            && let Err(error) = browser
                                .handle
                                .fetch_pdf(generation, url, user_agent, path, max_bytes)
                            && let Some(document) =
                                self.browser_document_mut(card, Some(generation))
                        {
                            document.reserved = None;
                            document.fetch = Fetch::Failed(FetchFailure::Other(format!(
                                "The browser couldn't fetch the PDF: {error}"
                            )));
                        }
                    }
                    Err(error) => {
                        document.fetch = Fetch::Failed(FetchFailure::Other(format!(
                            "The file couldn't be written: {error}"
                        )));
                    }
                }
                Task::none()
            }
            Action::Fetched(generation, result) => {
                let tone = crate::pdf_viewer::theme_tone(&cosmic::theme::active());
                let scale = effective_surface_scale(
                    self.window_geometry.scale_factor,
                    self.settings.ui_scale,
                );
                let Some(document) = self
                    .browser_document_mut(card, Some(generation))
                    .filter(|document| matches!(document.fetch, Fetch::Running { .. }))
                else {
                    return Task::none();
                };
                match result {
                    Err(failure) => {
                        document.fetch = Fetch::Failed(failure);
                        Task::none()
                    }
                    Ok(fetched) => {
                        let intent = document.intent;
                        let path = fetched.path.clone();
                        let pdf = fetched.is_pdf;
                        document.fetch = Fetch::Done(fetched);
                        match intent {
                            // A server that called something a PDF is not
                            // believed until the bytes agree; anything else
                            // is still offered as a file.
                            Intent::View if pdf => {
                                let (viewer, task) = PdfDocument::open(path, tone, scale);
                                document.viewer = Some(viewer);
                                task.map(move |action| {
                                    cosmic::Action::App(Message::BrowserDocument(
                                        card,
                                        Action::Viewer(generation, action),
                                    ))
                                })
                            }
                            Intent::View => Task::none(),
                            Intent::Save => self.save_browser_document(card, downloads_directory),
                            Intent::Open => self.open_browser_document(card),
                        }
                    }
                }
            }
            Action::Viewer(generation, action) => {
                let Some(viewer) = self
                    .browser_document_mut(card, Some(generation))
                    .and_then(|document| document.viewer.as_mut())
                else {
                    return Task::none();
                };
                let opening = viewer.page_count() == 0;
                let task = viewer.update(action).map(move |action| {
                    cosmic::Action::App(Message::BrowserDocument(
                        card,
                        Action::Viewer(generation, action),
                    ))
                });
                if opening && viewer.page_count() > 0 {
                    Task::batch([task, self.focus_browser_pdf(card)])
                } else {
                    task
                }
            }
            Action::Download => self.save_browser_document(card, downloads_directory),
            Action::OpenExternally => self.open_browser_document(card),
            Action::Retry => {
                let tone = crate::pdf_viewer::theme_tone(&cosmic::theme::active());
                let scale = effective_surface_scale(
                    self.window_geometry.scale_factor,
                    self.settings.ui_scale,
                );
                let Some(document) = self.browser_document_mut(card, None) else {
                    return Task::none();
                };
                // A PDF that was fetched but failed to open is opened again;
                // anything else is fetched again.
                if let (Some(viewer), Fetch::Done(fetched)) = (&document.viewer, &document.fetch)
                    && viewer.failure().is_some()
                {
                    let generation = document.generation;
                    let (viewer, task) = PdfDocument::open(fetched.path.clone(), tone, scale);
                    document.viewer = Some(viewer);
                    return task.map(move |action| {
                        cosmic::Action::App(Message::BrowserDocument(
                            card,
                            Action::Viewer(generation, action),
                        ))
                    });
                }
                let intent = document.intent;
                self.start_browser_document_fetch(card, intent)
            }
            Action::Cancel => {
                let cancel_job = if let Some(document) = self.browser_document_mut(card, None)
                    && matches!(document.fetch, Fetch::Running { .. })
                {
                    document.reserved = None;
                    document.fetch = match document.intent {
                        Intent::View => Fetch::Stopped,
                        Intent::Save | Intent::Open => Fetch::Idle,
                    };
                    Some(document.generation)
                } else {
                    None
                };
                if let Some(job) = cancel_job {
                    self.cancel_host_pdf_fetch(card, job);
                }
                Task::none()
            }
            Action::Saved(generation, result) => {
                let Some(document) = self.browser_document_mut(card, Some(generation)) else {
                    return Task::none();
                };
                document.saving = false;
                match result {
                    Ok(path) => {
                        // A PDF viewer still uses the cache path. Other
                        // previews can switch to the saved copy.
                        if let Fetch::Done(fetched) = &mut document.fetch
                            && document.viewer.is_none()
                        {
                            fetched.use_saved_copy(&path);
                        }
                        let name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let folder = folder_name(&path);
                        document.saved = Some(path);
                        self.status = Some(TransientNotice::success(
                            Raised::Asked,
                            format!("Saved {name} to {folder}"),
                        ));
                    }
                    Err(message) => {
                        self.status = Some(TransientNotice::error(Raised::Asked, message));
                    }
                }
                Task::none()
            }
            Action::ShowSaved => {
                let Some(path) = self
                    .browser_document_mut(card, None)
                    .and_then(|document| document.saved.clone())
                else {
                    return Task::none();
                };
                cosmic::task::future(async move {
                    Message::FileRevealed(file_manager::reveal(&path).await)
                })
            }
        }
    }

    /// The PDF pane `card` shows, once there are pages to read.
    pub(super) fn browser_pdf(&self, card: CardId) -> Option<(u64, &PdfDocument)> {
        let Some(CardRuntime::Browser(browser)) = self.cards.get(&card) else {
            return None;
        };
        let document = browser.document.as_ref()?;
        document
            .viewer
            .as_ref()
            .filter(|viewer| viewer.page_count() > 0)
            .map(|viewer| (document.generation, viewer))
    }

    /// Gives the PDF pane `card` shows the keyboard its page would have, so
    /// the keys that scroll a page scroll it: once its pages open, and once
    /// the address or find bar lets go. Any other control in use keeps it.
    pub(super) fn focus_browser_pdf(&self, card: CardId) -> Task<Message> {
        let typing = match self.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.typing.is_some(),
            _ => return Task::none(),
        };
        if typing || self.browser_pdf(card).is_none() || !self.card_holds_keyboard(card) {
            return Task::none();
        }
        workspace_widget::focus_after_loading(
            self.card_header_widget_id(card),
            self.card_keyboard_focus(card),
        )
        .map(cosmic::Action::App)
    }

    /// Saves the file into the reader's downloads folder, fetching it first
    /// when it has not been.
    fn save_browser_document(
        &mut self,
        card: CardId,
        downloads_directory: impl FnOnce() -> Option<PathBuf>,
    ) -> Task<Message> {
        let Some(document) = self.browser_document_mut(card, None) else {
            return Task::none();
        };
        let Fetch::Done(fetched) = &document.fetch else {
            if matches!(document.fetch, Fetch::Running { .. }) {
                document.intent = Intent::Save;
                return Task::none();
            }
            return self.start_browser_document_fetch(card, Intent::Save);
        };
        if document.saving {
            return Task::none();
        }
        let Some(downloads) = downloads_directory() else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "There's no Downloads folder to save into.".to_owned(),
            ));
            return Task::none();
        };
        document.saving = true;
        let fetched = fetched.clone();
        let generation = document.generation;
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                save_into(&fetched, &downloads, Placement::Copy)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()))
            .map_err(|error| format!("The file couldn't be saved: {error}"));
            Message::BrowserDocument(card, Action::Saved(generation, result))
        })
    }

    /// Opens the file with the desktop's application for it, fetching it
    /// first when it has not been.
    fn open_browser_document(&mut self, card: CardId) -> Task<Message> {
        let Some(document) = self.browser_document_mut(card, None) else {
            return Task::none();
        };
        let (path, cached) = match (&document.saved, &document.fetch) {
            (Some(saved), _) => (saved, None),
            (None, Fetch::Done(fetched)) => (&fetched.path, Some(fetched.clone())),
            (None, Fetch::Running { .. }) => {
                document.intent = Intent::Open;
                return Task::none();
            }
            (None, Fetch::Idle | Fetch::Failed(_) | Fetch::Stopped) => {
                return self.start_browser_document_fetch(card, Intent::Open);
            }
        };
        let Ok(url) = Url::from_file_path(path) else {
            return Task::none();
        };
        let name = super::file_ui::file_name(path);
        let opened = self.system_url_opener.open_tracked(url);
        cosmic::task::future(async move {
            let lease = cached.map(ReceivedFile::begin_external_open);
            let result = opened.await;
            if let Some(lease) = lease {
                lease.finish(
                    result
                        .as_ref()
                        .err()
                        .is_none_or(|error| error.may_have_opened()),
                );
            }
            Message::BrowserDocumentOpened {
                name,
                result: result.map_err(|error| error.into_message()),
            }
        })
    }

    /// The pane's content while it holds a document, drawn over the hidden
    /// page.
    pub(super) fn browser_document_view<'a>(
        &'a self,
        card: CardId,
        document: &'a BrowserDocument,
    ) -> Element<'a, Message> {
        let generation = document.generation;
        let content: Element<'a, Message> = match (&document.viewer, &document.fetch) {
            // The first page brings every page's size, so until it lands
            // there is no column to lay out.
            (Some(viewer), _) if viewer.page_count() == 0 && viewer.failure().is_none() => {
                crate::ui_controls::placeholder("Loading PDF")
                    .icon(Icon::TextFile)
                    .into()
            }
            (Some(viewer), _) if viewer.failure().is_none() => {
                let mut controls: Vec<Element<'a, Message>> = viewer
                    .controls()
                    .into_iter()
                    .map(|control| {
                        control.map(move |action| {
                            Message::BrowserDocument(card, Action::Viewer(generation, action))
                        })
                    })
                    .collect();
                controls.push(
                    widget::row::with_children(self.browser_document_file_actions(card, document))
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into(),
                );
                // Groups wrap onto another line in a narrow pane rather than
                // pushing the file actions out of reach.
                widget::column::with_children(vec![
                    widget::container(
                        widget::row::with_children(controls)
                            .align_y(Alignment::Center)
                            .spacing(space::L)
                            .wrap()
                            .vertical_spacing(space::XXS),
                    )
                    .width(Length::Fill)
                    // One line is as tall as the browser's own toolbar.
                    .padding([
                        (BROWSER_TOOLBAR_HEIGHT - design::PRIMARY_CONTROL_SIZE) / 2.0,
                        space::S,
                    ])
                    .class(cosmic::theme::Container::Background)
                    .into(),
                    crate::design::horizontal_rule(),
                    viewer.view().map(move |action| {
                        Message::BrowserDocument(card, Action::Viewer(generation, action))
                    }),
                ])
                .height(Length::Fill)
                .into()
            }
            (Some(viewer), _) => crate::ui_controls::placeholder("This PDF can't be shown")
                .icon(Icon::Warning)
                .detail(viewer.failure().unwrap_or_default())
                .action(
                    widget::column::with_children(vec![
                        self.browser_document_fallbacks(card, document),
                        crate::ui_controls::button::secondary("Try again")
                            .on_press(Message::BrowserDocument(card, Action::Retry))
                            .into(),
                    ])
                    .spacing(space::S)
                    .align_x(Alignment::Center),
                )
                .into(),
            (None, Fetch::Running { received, total }) => {
                let progress = match total {
                    Some(total) => format!(
                        "{} of {}",
                        crate::chat::approximate_size(*received),
                        crate::chat::approximate_size(*total)
                    ),
                    None => crate::chat::approximate_size(*received),
                };
                let (title, icon) = match document.intent {
                    Intent::View => ("Loading PDF", Icon::TextFile),
                    Intent::Save | Intent::Open => ("Downloading", Icon::Download),
                };
                crate::ui_controls::placeholder(title)
                    .icon(icon)
                    .detail(progress)
                    .action(
                        crate::ui_controls::button::secondary("Cancel")
                            .on_press(Message::BrowserDocument(card, Action::Cancel)),
                    )
                    .into()
            }
            (None, Fetch::Failed(FetchFailure::Other(message))) => {
                let title = match document.intent {
                    Intent::View => "This PDF couldn't be loaded",
                    Intent::Save | Intent::Open => "This file couldn't be downloaded",
                };
                crate::ui_controls::placeholder(title)
                    .icon(Icon::Warning)
                    .detail(message.as_str())
                    .action(retry_actions(card))
                    .into()
            }
            (None, Fetch::Failed(FetchFailure::PreviewTooLarge)) => {
                crate::ui_controls::placeholder("This PDF is too large to preview")
                    .icon(Icon::Warning)
                    .action(self.browser_document_fallbacks(card, document))
                    .into()
            }
            (None, Fetch::Stopped) => crate::ui_controls::placeholder("Stopped loading")
                .icon(Icon::Stop)
                .detail(display_name(&document.document, &document.fetch))
                .action(retry_actions(card))
                .into(),
            (None, fetch) => {
                let name = display_name(&document.document, fetch);
                let (title, detail) = match (fetch, &document.saved) {
                    // Once saved, the panel says where the file went, so the
                    // reader knows what Open and Show in folder act on.
                    (_, Some(saved)) => (
                        format!("Saved to {}", folder_name(saved)),
                        saved
                            .file_name()
                            .map_or(name, |name| name.to_string_lossy().into_owned()),
                    ),
                    _ => (
                        "The browser can't show this file".to_owned(),
                        format!("{name} · {}", document.document.content_type),
                    ),
                };
                crate::ui_controls::placeholder(title)
                    .icon(Icon::TextFile)
                    .detail(detail)
                    .action(self.browser_document_fallbacks(card, document))
                    .into()
            }
        };
        widget::container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .class(cosmic::theme::Container::Background)
            .into()
    }

    /// Download and Open, as compact toolbar controls beside a PDF.
    fn browser_document_file_actions<'a>(
        &self,
        card: CardId,
        document: &BrowserDocument,
    ) -> Vec<Element<'a, Message>> {
        let mut actions = Vec::with_capacity(3);
        if document.saved.is_some() {
            actions.push(
                crate::ui_controls::icon_button(Icon::OpenFolder, "Show in folder")
                    .on_press(Message::BrowserDocument(card, Action::ShowSaved))
                    .into(),
            );
        } else {
            actions.push(
                crate::ui_controls::icon_button(Icon::Download, "Download")
                    .on_press_maybe(
                        (!document.saving)
                            .then_some(Message::BrowserDocument(card, Action::Download)),
                    )
                    .into(),
            );
        }
        actions.push(
            crate::ui_controls::icon_button(Icon::PopOut, "Open in default app")
                .on_press(Message::BrowserDocument(card, Action::OpenExternally))
                .into(),
        );
        actions
    }

    /// Download and Open as the way out of a panel; once the file is saved,
    /// Open and Show in folder.
    fn browser_document_fallbacks<'a>(
        &self,
        card: CardId,
        document: &BrowserDocument,
    ) -> Element<'a, Message> {
        let buttons: Vec<Element<'a, Message>> = if document.saved.is_some() {
            vec![
                crate::ui_controls::button::primary("Open")
                    .on_press(Message::BrowserDocument(card, Action::OpenExternally))
                    .into(),
                crate::ui_controls::button::secondary("Show in folder")
                    .on_press(Message::BrowserDocument(card, Action::ShowSaved))
                    .into(),
            ]
        } else {
            vec![
                crate::ui_controls::button::primary("Download")
                    .on_press_maybe(
                        (!document.saving)
                            .then_some(Message::BrowserDocument(card, Action::Download)),
                    )
                    .into(),
                crate::ui_controls::button::secondary("Open in default app")
                    .on_press(Message::BrowserDocument(card, Action::OpenExternally))
                    .into(),
            ]
        };
        widget::row::with_children(buttons).spacing(space::S).into()
    }
}

/// The name of the folder a saved file went into, such as Downloads.
pub(super) fn folder_name(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Downloads".to_owned())
}

/// The way back from a fetch that failed or was stopped: another try, or the
/// system browser, which may manage what this one couldn't.
fn retry_actions<'a>(card: CardId) -> Element<'a, Message> {
    widget::row::with_children(vec![
        crate::ui_controls::button::primary("Try again")
            .on_press(Message::BrowserDocument(card, Action::Retry))
            .into(),
        crate::ui_controls::button::secondary("Open in system browser")
            .on_press(Message::OpenBrowserInSystem(card))
            .into(),
    ])
    .spacing(space::S)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_save_and_open_survive_leaving_the_preview() {
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let page = Url::parse("https://example.test/paper.pdf").unwrap();
        let document = UnrenderableDocument::agent_pdf(
            page.clone(),
            "application/octet-stream".into(),
            String::new(),
        );
        let fetched = runtime.block_on(async {
            let reserved = Reserved::create(&root.path().join("cache"), "paper.pdf").unwrap();
            std::fs::write(reserved.path(), b"%PDF-").unwrap();
            let path = reserved.path().to_owned();
            reserved.received(&path, 5).unwrap()
        });
        let path = fetched.path.clone();
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards.insert(
            card,
            CardRuntime::Browser(Box::new(BrowserRuntime {
                handle: BrowserHandle::fixture(),
                ime: None,
                lifecycle: BrowserLifecycle::Visible,
                address: BrowserAddress::location(&page),
                typing: None,
                address_error: false,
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
            })),
        );
        let opened = Arc::default();
        app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        drop(app.browser_document_found(card, document));
        app.browser_document_mut(card, None).unwrap().fetch = Fetch::Done(fetched);

        let downloads = root.path().join("Downloads");
        let save = app.save_browser_document(card, || Some(downloads.clone()));
        let open = app.open_browser_document(card);
        app.browser_document_left(card, &page.join("another-page").unwrap());
        assert!(app.browser_document_mut(card, None).is_none());

        use super::super::tests::task_app_message;
        let saved = downloads.join("paper.pdf");
        assert!(matches!(
            task_app_message(save),
            Message::BrowserDocument(_, Action::Saved(_, Ok(ref result))) if result == &saved
        ));
        assert!(matches!(
            task_app_message(open),
            Message::BrowserDocumentOpened { name, result: Ok(file_manager::Opened::WithApplication) }
                if name == "paper.pdf"
        ));
        drop(runtime);
        assert_eq!(
            *opened.lock().unwrap(),
            [Url::from_file_path(&path).unwrap()]
        );
        assert_eq!(std::fs::read(path).unwrap(), b"%PDF-");
        assert_eq!(std::fs::read(saved).unwrap(), b"%PDF-");
    }

    /// The pages of a PDF scroll and zoom from the keyboard, as the page they
    /// stand in for would.
    #[test]
    fn an_opened_pdf_takes_the_keys_its_page_had() {
        use super::super::tests::{app_showing_a_page, task_focuses, task_focuses_from};
        use cagents_ui_kit::editor::{DocumentPage, PageSize, PdfPage};
        let (mut app, card) = app_showing_a_page();
        let header = app.card_header_widget_id(card);
        let page = Url::parse("https://example.test/paper.pdf").unwrap();
        drop(app.browser_document_found(
            card,
            UnrenderableDocument::agent_pdf(page, "application/pdf".into(), String::new()),
        ));
        let (viewer, rendering) =
            PdfDocument::open("paper.pdf".into(), crate::editor::PdfTone::Original, 1.0);
        drop(rendering);
        let pages = viewer.focus_id();
        let document = app.browser_document_mut(card, None).unwrap();
        document.viewer = Some(viewer);
        let generation = document.generation;
        assert_eq!(app.card_keyboard_focus(card), header, "no pages yet");

        let size = PageSize {
            width: 612.0,
            height: 792.0,
        };
        let opened = app.update_browser_document(
            card,
            Action::Viewer(
                generation,
                PdfAction::Rendered {
                    page: 0,
                    request: 1,
                    result: Ok(DocumentPage {
                        pages: 1,
                        sizes: [size].into(),
                        page: PdfPage {
                            index: 0,
                            width: 1,
                            height: 1,
                            points_wide: size.width,
                            rgba: vec![255; 4].into(),
                        },
                    }),
                },
            ),
        );
        assert_eq!(app.card_keyboard_focus(card), pages);
        assert_eq!(task_focuses_from(opened, &pages, &header), (true, false));
        assert_eq!(
            task_focuses(app.focus_browser_pdf(card), &pages),
            (false, true),
            "a control in use keeps the keyboard"
        );
        let pressed = app.focus_pane_keyboard_after_press(card);
        assert!(
            cosmic::iced::runtime::task::into_stream(pressed).is_some(),
            "a press on the viewer's own buttons returns the keyboard to it"
        );
        drop(app.update(Message::FocusBrowserAddress(card)));
        assert_eq!(
            task_focuses_from(app.focus_browser_pdf(card), &pages, &header),
            (false, true),
            "the address keeps what is typed in it"
        );
        let left = app.update(Message::BrowserTyping {
            card,
            control: None,
        });
        assert_eq!(task_focuses_from(left, &pages, &header), (true, false));
        let returned = app.focus_pane_keyboard(card);
        assert_eq!(task_focuses(returned, &pages), (true, false));

        let zoom = |app: &mut Cagents, step| {
            drop(app.update_browser_view(card, browser_view::Action::Zoom(step)));
            app.browser_pdf(card).unwrap().1.zoom_fraction()
        };
        let fitted = zoom(&mut app, 0);
        assert!(zoom(&mut app, 1) > fitted);
        assert!(zoom(&mut app, -1) < zoom(&mut app, 1));
        assert_eq!(zoom(&mut app, 0), fitted);
    }

    /// A larger interface draws the pages larger, so they are rendered again
    /// at the resolution that takes.
    #[test]
    fn an_open_pdf_is_sharp_at_a_new_interface_scale() {
        use super::super::tests::app_showing_a_page;
        use cagents_ui_kit::editor::{DocumentPage, PageSize, PdfPage};
        let (mut app, card) = app_showing_a_page();
        drop(app.browser_document_found(
            card,
            UnrenderableDocument::agent_pdf(
                Url::parse("https://example.test/paper.pdf").unwrap(),
                "application/pdf".into(),
                String::new(),
            ),
        ));
        // In the tone the theme gives it, which the change of scale applies
        // again.
        let theme = crate::theme::resolve_theme(app.settings.app_theme, app.core.system_theme());
        let (viewer, rendering) = PdfDocument::open(
            "paper.pdf".into(),
            crate::pdf_viewer::theme_tone(&theme),
            effective_surface_scale(app.window_geometry.scale_factor, app.settings.ui_scale),
        );
        drop(rendering);
        let document = app.browser_document_mut(card, None).unwrap();
        document.viewer = Some(viewer);
        let generation = document.generation;
        // Only an answer to a render that was asked for is taken.
        let render = |app: &mut Cagents, request, pages| {
            let size = PageSize {
                width: 612.0,
                height: 792.0,
            };
            drop(app.update_browser_document(
                card,
                Action::Viewer(
                    generation,
                    PdfAction::Rendered {
                        page: 0,
                        request,
                        result: Ok(DocumentPage {
                            pages,
                            sizes: vec![size; pages].into(),
                            page: PdfPage {
                                index: 0,
                                width: 1,
                                height: 1,
                                points_wide: size.width,
                                rgba: vec![255; 4].into(),
                            },
                        }),
                    },
                ),
            ));
            app.browser_pdf(card).unwrap().1.page_count()
        };
        assert_eq!(render(&mut app, 1, 1), 1);
        assert_eq!(render(&mut app, 2, 2), 1, "the page is sharp as it is");

        drop(app.apply_setting_input(SettingsField::UiScale, "1.5".into()));
        assert_eq!(render(&mut app, 2, 2), 2, "it was asked for again");
    }

    #[tokio::test]
    async fn agent_pdf_fetches_go_through_the_host_and_cancel_on_leave() {
        let root = tempfile::tempdir().unwrap();
        let page = Url::parse("https://example.test/private.pdf").unwrap();
        let document = UnrenderableDocument::agent_pdf(
            page.clone(),
            "application/pdf".into(),
            "CustomAgent/1.0".into(),
        );
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards.insert(
            card,
            CardRuntime::Browser(Box::new(BrowserRuntime {
                handle: BrowserHandle::fixture(),
                ime: None,
                lifecycle: BrowserLifecycle::Visible,
                address: BrowserAddress::location(&page),
                typing: None,
                address_error: false,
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
            })),
        );

        drop(app.browser_document_found(card, document));
        let generation = app.browser_document_mut(card, None).unwrap().generation;
        assert!(matches!(
            app.browser_document_mut(card, None).unwrap().fetch,
            Fetch::Running { .. }
        ));

        // Reserve a cache path and dispatch FetchPdf to the host.
        let reserved = Reserved::create(&root.path().join("cache"), "private.pdf").unwrap();
        let path = reserved.path().to_owned();
        drop(app.update_browser_document(card, Action::Reserved(generation, Ok(reserved))));
        let sent = match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.handle.sent_pdf_fetches(),
            _ => panic!("a browser"),
        };
        assert_eq!(sent, [(generation, Some(path.clone()))]);

        // Progress updates while running.
        drop(app.browser_document_pdf_fetch(
            card,
            generation,
            PdfFetchUpdate::Progress {
                received: 4,
                total: Some(8),
            },
        ));
        assert!(matches!(
            app.browser_document_mut(card, None).unwrap().fetch,
            Fetch::Running {
                received: 4,
                total: Some(8)
            }
        ));

        // TooLarge switches to PreviewTooLarge.
        drop(app.browser_document_pdf_fetch(card, generation, PdfFetchUpdate::TooLarge));
        assert!(matches!(
            app.browser_document_mut(card, None).unwrap().fetch,
            Fetch::Failed(FetchFailure::PreviewTooLarge)
        ));

        // Retrying starts a new generation and leaving cancels it in the host.
        drop(app.update_browser_document(card, Action::Retry));
        let next_gen = app.browser_document_mut(card, None).unwrap().generation;
        assert_ne!(next_gen, generation);
        app.browser_document_left(card, &Url::parse("https://example.test/other").unwrap());
        let sent = match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.handle.sent_pdf_fetches(),
            _ => panic!("a browser"),
        };
        assert_eq!(sent, [(next_gen, None)]);
    }

    #[tokio::test]
    async fn a_reload_puts_a_pdf_away_and_waking_the_pane_keeps_it() {
        use super::super::tests::app_showing_a_page;
        use crate::browser::BrowserEvent;
        let (mut app, card) = app_showing_a_page();
        let page = Url::parse("https://example.test/report.pdf").unwrap();
        let found = || {
            BrowserEvent::Unrenderable(UnrenderableDocument::agent_pdf(
                page.clone(),
                "application/pdf".into(),
                String::new(),
            ))
        };
        let shown = |app: &mut Cagents| {
            app.browser_document_mut(card, None)
                .map(|document| document.generation)
        };
        drop(app.handle_browser_event(card, found()));
        let first = shown(&mut app).unwrap();

        // Its pane hibernates and is shown again, at the same page.
        let sleep_and_wake = |app: &mut Cagents| {
            for lifecycle in [
                BrowserLifecycle::Hibernated,
                BrowserLifecycle::Restoring,
                BrowserLifecycle::Visible,
            ] {
                drop(app.handle_browser_event(card, BrowserEvent::LifecycleChanged(lifecycle)));
            }
        };
        sleep_and_wake(&mut app);
        drop(app.handle_browser_event(card, BrowserEvent::DocumentStarted(DocumentArrival::Other)));
        drop(app.handle_browser_event(card, found()));
        assert_eq!(shown(&mut app), Some(first));

        // Reloaded, the page may be anything until the browser says.
        drop(
            app.handle_browser_event(card, BrowserEvent::DocumentStarted(DocumentArrival::Reload)),
        );
        assert_eq!(shown(&mut app), None);
        let Some(CardRuntime::Browser(browser)) = app.cards.get(&card) else {
            panic!("a browser");
        };
        assert_eq!(browser.handle.sent_pdf_fetches(), [(first, None)]);
        drop(app.handle_browser_event(card, found()));
        let second = shown(&mut app).unwrap();
        assert_ne!(second, first);

        // Woken while its server was away, it started no document until then.
        sleep_and_wake(&mut app);
        assert_eq!(shown(&mut app), Some(second));
        drop(
            app.handle_browser_event(card, BrowserEvent::DocumentStarted(DocumentArrival::Reload)),
        );
        assert_eq!(shown(&mut app), None);
        drop(app.handle_browser_event(card, found()));
        assert!(shown(&mut app).is_some_and(|again| again != second));
    }
}
