use super::*;
use crate::document_link::{self, DocumentLink};

/// In-flight external file/image opens and live edited device copies for [`Cagents`].
#[derive(Default)]
pub(super) struct ExternalOpensState {
    /// Device files being copied here to open in this computer's apps.
    pub(super) device_file_opens: HashMap<uuid::Uuid, DeviceFileOpen>,
    /// Device files open in this computer's app whose saves go back to the device.
    pub(super) device_copies: HashMap<uuid::Uuid, device_copy::EditedCopy>,
    /// Images the app stores itself being copied for another app, by
    /// digest, with the progress notice of one read from the device.
    pub(super) stored_image_opens: HashMap<String, Option<TransientNotice>>,
    /// Pages kept on this computer being checked before they open.
    pub(super) page_opens: Vec<crate::artifact::Shown>,
    /// The device's versions being read back over edited copies.
    pub(super) copy_refreshes: FetchHold,
}

impl ExternalOpensState {
    /// Ends every read of a device file, since the process waits for them:
    /// one can last as long as the device needs to read a large file.
    pub(super) fn end_fetches(&mut self) {
        self.device_file_opens.clear();
        self.copy_refreshes.0.cancel();
    }
}

/// Holds a read of a device file open: dropped, it closes the read's
/// connection.
#[derive(Default)]
pub(super) struct FetchHold(CancellationToken);

impl FetchHold {
    pub(super) fn token(&self) -> CancellationToken {
        self.0.clone()
    }
}

impl Drop for FetchHold {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Where a clicked file link opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileOpener {
    /// A file pane in this window.
    Editor,
    /// The application the system opens the file with.
    System,
}

/// A file an agent names in the home directory, as in `~/.config/app.toml`.
/// In a device window `~` is the device's home, where the agent runs, and the
/// file opens there as an absolute device link does.
fn home_file(relative: &str) -> Result<DocumentLink, String> {
    file_in_home(
        relative,
        crate::ui_controls::home_folder(),
        crate::device::is_remote(),
    )
}

fn file_in_home(relative: &str, home: Option<&Path>, remote: bool) -> Result<DocumentLink, String> {
    let home = home.ok_or_else(|| {
        if remote {
            format!(
                "Cannot open ~/{relative}: the device's home folder isn't known. Ask for an absolute file link."
            )
        } else {
            format!("Cannot open ~/{relative}: no home folder is set.")
        }
    })?;
    // Resolved as a relative link, so `%20` and `#heading` read as they do
    // in any other file link.
    document_link::resolve(&home.join(".link"), relative)
}

/// What the link `target` names. Chat paths use the conversation's working
/// directory; document paths use the open file's directory. Explicit file URLs
/// work in both. The line a path ends with, as in `src/lib.rs:42`, is its
/// fragment.
fn resolve_link(document: Option<&Path>, target: &str) -> Result<DocumentLink, String> {
    let (target, position) = document_link::file_position(target);
    let resolved = if let Some(relative) = target.strip_prefix("~/") {
        home_file(relative)
    } else if document.is_none()
        && !Path::new(target).is_absolute()
        && !Url::parse(target).is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "file"))
    {
        Err(format!(
            "Can't open {target:?}: this chat doesn't say which folder it's in. Ask the agent for the file's full path."
        ))
    } else {
        document_link::resolve(document.unwrap_or(Path::new("/")), target)
    };
    Ok(match resolved? {
        DocumentLink::Local { path, fragment } => DocumentLink::Local {
            path,
            fragment: position.or(fragment),
        },
        link => link,
    })
}

/// Whether the link `target` is to a file, wherever the file is.
pub(super) fn names_file(target: &str) -> bool {
    let (path, _) = document_link::file_position(target);
    !path.starts_with('#')
        && matches!(
            document_link::resolve(Path::new("/"), path),
            Ok(DocumentLink::Local { .. })
        )
}

/// The path to copy of the file the link `target` is to, without the line or
/// heading in it: the full one, or the one the link has where its folder isn't
/// known. `None` where it is to something else.
pub(super) fn link_path(document: Option<&Path>, target: &str) -> Option<String> {
    names_file(target).then(|| match resolve_link(document, target) {
        Ok(DocumentLink::Local { path, .. }) => path.to_string_lossy().into_owned(),
        _ => {
            let (path, _) = document_link::file_position(target);
            let path = path.find(['#', '?']).map_or(path, |end| &path[..end]);
            percent_encoding::percent_decode_str(path)
                .decode_utf8_lossy()
                .into_owned()
        }
    })
}

/// A device file being copied here to open in this computer's app.
pub(super) struct DeviceFileOpen {
    pub(super) source: DeviceFileSource,
    name: String,
    device: String,
    /// How far its notice last said the copy had come, in tenths.
    tenths: u64,
    /// Whether the device dialog's Files asked for the copy: its notices go to
    /// the dialog while the dialog is open, since the window's notices can't
    /// be opened over it.
    pub(super) in_dialog: bool,
    edited: EditedHere,
    /// The pane it was opened from, which ends the copy when it closes;
    /// none for a copy asked for elsewhere, or from more than one pane.
    pub(super) asker: Option<CardId>,
    /// Ends the copy when this open is forgotten.
    pub(super) fetch: FetchHold,
}

/// What the pane a copy was asked for in has of the file, when it edits it.
#[derive(Clone, Copy, Debug, Default)]
struct EditedHere {
    /// The version the pane last read or saved, so a press after a save
    /// copies the file again rather than joining a copy made before it.
    saved: Option<blake3::Hash>,
    /// Whether the pane holds unsaved edits, which the copy leaves out.
    unsaved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DeviceFileSource {
    File(PathBuf),
    ShownPage(PathBuf),
}

impl DeviceFileSource {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::ShownPage(path) => path,
        }
    }

    fn fetched(
        &self,
        copy: PathBuf,
        device: &str,
        read: impl FnOnce(&Path, &Path) -> Result<crate::device_service::copy_edits::Observed, ReadOnly>,
    ) -> Fetched {
        // Only ordinary files can be registered for saves back to the device.
        let save_back = match self {
            Self::File(path) => Some(
                crate::device_service::copy_edits::prepare(&copy, device, path, read).map(
                    |editable| super::device_copy::Writable {
                        record: editable.record,
                        hold: std::sync::Arc::new(editable.hold),
                    },
                ),
            ),
            Self::ShownPage(_) => None,
        };
        Fetched { copy, save_back }
    }
}

/// A device file copied here, with the save-back result for ordinary files.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub(crate) copy: PathBuf,
    pub(crate) save_back: Option<Result<super::device_copy::Writable, ReadOnly>>,
}

impl Fetched {
    /// Removes a copy nobody opens any more, with the folder made for it.
    fn discard(self) {
        let folder = super::device_copy::folder(&self.copy);
        if let Err(error) = std::fs::remove_dir_all(folder) {
            tracing::warn!(%error, "could not remove an unwanted copy of a device file");
        }
    }
}

pub(crate) use crate::device_service::copy_edits::ReadOnly;

/// Why the copy is read-only, for the person who opened it.
fn read_only_reason(reason: &ReadOnly, device: &str) -> String {
    match reason {
        ReadOnly::NotText => format!(
            "{device} runs an older cagents that takes back only text files up to {} KiB; update it from the device banner",
            crate::device_service::MAX_TEXT_BYTES / 1024
        ),
        ReadOnly::Outdated => format!(
            "{device} runs an older cagents that can't take edits back; update it from the device banner"
        ),
        ReadOnly::Unreadable(error) => format!("{device} can't save it ({error})"),
        ReadOnly::Local(error) => format!("this computer couldn't make it writable ({error})"),
    }
}

/// What is said of a copy once it has opened. `unsaved` is whether the pane
/// it was asked for in holds edits it leaves out.
fn copy_opened(name: &str, device: &str, unsaved: bool, writable: Result<(), &ReadOnly>) -> String {
    match (unsaved, writable) {
        (false, Ok(())) => {
            format!("Opened {name} in this computer's app. Saves there go back to {device}.")
        }
        (false, Err(reason)) => format!(
            "Opened a read-only copy of {name}: {}.",
            read_only_reason(reason, device)
        ),
        (true, Ok(())) => format!(
            "Opened {name} as saved on {device}, without your unsaved edits here; save first \
             to include them. Saves in this computer's app go back to {device}."
        ),
        (true, Err(reason)) => format!(
            "Opened {name} as saved on {device}, without your unsaved edits here; save first \
             to include them. The copy is read-only: {}.",
            read_only_reason(reason, device)
        ),
    }
}

impl DeviceFileOpen {
    fn notice(&self, id: uuid::Uuid, percent: Option<u64>) -> TransientNotice {
        let progress = percent.map_or_else(String::new, |percent| format!(" {percent}%"));
        TransientNotice::progress(
            Raised::Asked,
            NoticeKey::DeviceFileOpen(id),
            format!("Opening {} from {}…{progress}", self.name, self.device),
        )
    }
}

/// Why a file didn't open in its default app.
#[derive(Clone, Debug)]
pub enum NotOpened {
    /// Nothing is at its path any more.
    Gone,
    /// What the opener reported.
    Failed(String),
}

impl NotOpened {
    /// Why the file at `path`, which the opener failed on with `error`, didn't
    /// open. The disk is asked off the UI thread.
    pub(super) async fn of(path: &Path, error: String) -> Self {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        match tokio::fs::metadata(path).await {
            Err(missing) if matches!(missing.kind(), NotFound | NotADirectory) => Self::Gone,
            _ => Self::Failed(error),
        }
    }

    /// Says so of the file called `name`.
    pub(super) fn notice(self, name: &str) -> TransientNotice {
        match self {
            Self::Gone => {
                TransientNotice::error(Raised::Asked, format!("{name} no longer exists."))
            }
            Self::Failed(error) => TransientNotice::failure(
                Raised::Asked,
                format!("Couldn't open {name} in its default app."),
                error,
            ),
        }
    }
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

impl Cagents {
    /// All file links share the editor path, independently of web-link preferences.
    pub(super) fn open_document_link(
        &mut self,
        source: Option<CardId>,
        target: &str,
    ) -> Task<Message> {
        if source.is_some_and(|card| self.workspace.card(card).is_none()) {
            return Task::none();
        }
        let document = source
            .and_then(|card| match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) => runtime
                    .selected_path()
                    .map(|path| runtime.descriptor.worktree.join(path)),
                Some(CardRuntime::Chat(runtime)) => Some(
                    runtime
                        .session
                        .launch
                        .recipe
                        .working_directory
                        .join(".chat"),
                ),
                _ => None,
            })
            .or_else(|| {
                if !crate::device::is_remote() {
                    return None;
                }
                source
                    .and_then(|card| self.card_state(card))
                    .and_then(|card| self.card_worktree(card))
                    .or(self.active_workspace.as_deref())
                    .map(|directory| directory.join(".link"))
            });
        self.open_document_link_from(source, document.as_deref(), target)
    }

    /// A chat renderer captures its own origin before dispatching a click.
    /// A child with no verified cwd must not borrow its parent's directory.
    pub(super) fn open_document_link_from(
        &mut self,
        source: Option<CardId>,
        document: Option<&Path>,
        target: &str,
    ) -> Task<Message> {
        self.open_document_link_in(source, document, target, FileOpener::Editor)
    }

    /// [`Self::open_document_link_from`] for a link the person clicked: the
    /// gesture that sends a web link to the system browser sends a file to
    /// the application the system opens it with, as an HTML page in the
    /// person's browser. A plain click opens it here, as before.
    pub(super) fn open_clicked_document_link_from(
        &mut self,
        source: Option<CardId>,
        document: Option<&Path>,
        target: &str,
    ) -> Task<Message> {
        let opener = if self.clicked_link_gesture() == Some(self.settings.link_open_gesture) {
            FileOpener::System
        } else {
            FileOpener::Editor
        };
        self.open_document_link_in(source, document, target, opener)
    }

    fn open_document_link_in(
        &mut self,
        source: Option<CardId>,
        document: Option<&Path>,
        target: &str,
        opener: FileOpener,
    ) -> Task<Message> {
        if source.is_some_and(|card| self.workspace.card(card).is_none()) {
            return Task::none();
        }
        // A link in a pane on another device names that device's files.
        if source.is_some_and(|card| self.refuse_card_elsewhere(card)) {
            return Task::none();
        }
        match resolve_link(document, target) {
            Ok(DocumentLink::Local { path, .. }) if opener == FileOpener::System => {
                self.open_in_system(path, source)
            }
            Ok(DocumentLink::Local { path, .. }) if names_folder(&path) => {
                self.show_linked_folder(source, path)
            }
            // A device's file opens in a pane, which reads it on the device.
            Ok(DocumentLink::Local { path, fragment }) => {
                self.open_file_in_pane(source, path, fragment)
            }
            Ok(DocumentLink::External(url)) => self.open_clicked_pull_request_or_link(source, url),
            Err(error) => {
                self.status = Some(TransientNotice::error(Raised::Asked, error));
                Task::none()
            }
        }
    }

    /// Shows the files of the folder a link in pane `source` names, the same
    /// way on every computer, beside that pane or in its own inspector.
    fn show_linked_folder(&mut self, source: Option<CardId>, path: PathBuf) -> Task<Message> {
        match source.or_else(|| self.placement_anchor()) {
            Some(card) => self.show_named_folder(card, &path),
            // There is no pane to show it beside.
            None if crate::device::is_remote() => {
                self.update_device(super::device_ui::Action::OpenAt(path))
            }
            None => self.open_file_in_pane(None, path, None),
        }
    }

    /// Shows the files of the folder at `path`, which `card` names, as Show
    /// files does for the folder `card` is in: see
    /// [`Self::show_folder_files`].
    pub(super) fn show_named_folder(&mut self, card: CardId, path: &Path) -> Task<Message> {
        if self.workspace_inputs_blocked()
            || self.refuse_card_elsewhere(card)
            || self.refuse_in_deleting_worktree(path)
        {
            return Task::none();
        }
        // The slash a link ends a folder with is no part of its name.
        let folder: PathBuf = path.components().collect();
        // Unlike Show files, this isn't pressed in the inspector, which may
        // be closed.
        let reveal = if self.lists_files_of(card, &self.files_holding(&folder)) {
            self.reveal_context_section(card, super::context_sections::Section::Workspace)
        } else {
            Task::none()
        };
        let show = self.show_folder_files(card, &folder);
        Task::batch([reveal, show])
    }

    /// Opens the copy the daemon kept of a page an agent showed, never the
    /// file the agent named, which it may since have changed. The page is
    /// the agent's, so it runs only in a browser with a process of its own:
    /// a browser pane where the engine is the separate CEF host and links
    /// open in panes, the system browser otherwise. The card's details are
    /// what a command printed, so a page kept here opens only when its record
    /// has them too. A device's copy is brought here first, as its other
    /// files are.
    pub(super) fn open_artifact(
        &mut self,
        shown: &crate::artifact::Shown,
        asker: CardId,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        if crate::device::is_remote() {
            if !crate::artifact::is_page_path(&shown.path, shown.id) {
                self.status = Some(TransientNotice::error(
                    Raised::Asked,
                    "This page's saved copy isn't where cagents keeps pages, so it wasn't opened.",
                ));
                return Task::none();
            }
            return self.copy_device_item_to_system(
                DeviceFileSource::ShownPage(shown.path.clone()),
                false,
                Some(asker),
            );
        }
        let Some(directory) = crate::artifact::store_directory() else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "Pages can't be opened: this account has no data directory.",
            ));
            return Task::none();
        };
        let destination = self.settings.link_destination(self.clicked_link_gesture());
        self.open_kept_page(directory, shown.clone(), destination)
    }

    /// Checks the copy in the store at `directory` of the page a card shows,
    /// off the UI thread, then opens it. Pressing the card again meanwhile
    /// starts nothing new.
    fn open_kept_page(
        &mut self,
        directory: PathBuf,
        shown: crate::artifact::Shown,
        destination: LinkOpenDestination,
    ) -> Task<Message> {
        use crate::artifact::{kept, page_name};

        if self.external_opens.page_opens.contains(&shown) {
            return Task::none();
        }
        self.external_opens.page_opens.push(shown.clone());
        cosmic::task::future(async move {
            let card = shown.clone();
            let result = tokio::task::spawn_blocking(move || {
                kept::shown_page(&directory, &card).map(|_| directory.join(page_name(card.id)))
            })
            .await
            .unwrap_or_else(|error| Err(kept::NotKept::Unreadable(error.to_string())));
            Message::PageChecked {
                shown,
                destination,
                result,
            }
        })
    }

    /// The page a card shows was found to be the one kept, at a path to
    /// open where the press asked for, or why it can't be opened.
    pub(super) fn page_checked(
        &mut self,
        shown: &crate::artifact::Shown,
        destination: LinkOpenDestination,
        result: Result<PathBuf, crate::artifact::kept::NotKept>,
    ) -> Task<Message> {
        use crate::artifact::kept::NotKept;

        let opens = &mut self.external_opens.page_opens;
        let Some(at) = opens.iter().position(|open| open == shown) else {
            return Task::none();
        };
        opens.swap_remove(at);
        let title = &shown.title;
        self.status = Some(match result {
            Ok(path) => {
                if cfg!(target_os = "linux")
                    && destination == LinkOpenDestination::IntegratedBrowser
                    && let Ok(url) = Url::from_file_path(&path)
                {
                    return self.add_browser(url);
                }
                return self.hand_to_system_as(&path, title.clone(), false);
            }
            Err(NotKept::Gone) => TransientNotice::error(
                Raised::Asked,
                format!("The saved copy of “{title}” is no longer on this computer."),
            ),
            Err(NotKept::Another) => TransientNotice::error(
                Raised::Asked,
                format!("The saved page this card points to isn't “{title}”, so it wasn't opened."),
            ),
            Err(NotKept::Unreadable(cause)) => TransientNotice::failure(
                Raised::Asked,
                format!("The saved copy of “{title}” couldn't be opened."),
                cause,
            ),
        });
        Task::none()
    }

    /// Opens `path` with the application the system opens it with. In a
    /// device window it names the device's file: a file is copied here
    /// first, unless `asker`, the pane it was opened from, closes meanwhile,
    /// and a folder's files are shown here.
    pub(super) fn open_in_system(&mut self, path: PathBuf, asker: Option<CardId>) -> Task<Message> {
        match system_open(crate::device::is_remote(), &path) {
            SystemOpen::Here => self.open_file_in_system(path),
            SystemOpen::DeviceCopy => self.open_device_file_in_system(path, asker),
            SystemOpen::DeviceFolder => self.show_linked_folder(asker, path),
        }
    }

    /// Opens a local file, or folder, with the application the system
    /// chooses for it, through the same opener as a web link.
    pub(super) fn open_file_in_system(&mut self, path: PathBuf) -> Task<Message> {
        if self.workspace_inputs_blocked() || self.refuse_in_deleting_worktree(&path) {
            return Task::none();
        }
        self.hand_to_system(&path, false)
    }

    fn hand_to_system(&mut self, path: &Path, in_dialog: bool) -> Task<Message> {
        self.hand_to_system_as(path, file_name(path), in_dialog)
    }

    /// [`Self::hand_to_system`] for a file a failure calls `name`, such as
    /// a copy whose own name means nothing to the person opening it.
    pub(super) fn hand_to_system_as(
        &mut self,
        path: &Path,
        name: String,
        in_dialog: bool,
    ) -> Task<Message> {
        let Ok(url) = Url::from_file_path(path) else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "That link doesn't lead to a file on this computer.",
            ));
            return Task::none();
        };
        let opened = self.system_url_opener.open_item(url);
        let path = path.to_owned();
        cosmic::task::future(async move {
            Message::SystemFileOpened {
                name,
                in_dialog,
                result: match opened.await {
                    Ok(opened) => Ok(opened),
                    Err(error) => Err(NotOpened::of(&path, error).await),
                },
            }
        })
    }

    /// Reports a device file open in the device dialog when the dialog
    /// started it and is still open, and in the window's notices otherwise.
    pub(super) fn report_file_open(&mut self, in_dialog: bool, notice: TransientNotice) {
        if in_dialog && self.device_ui.open {
            self.device_ui.notice = Some(notice.into_text());
        } else {
            self.status = Some(notice);
        }
    }

    /// Opens a file on the device this window works on with the application
    /// this computer opens it with: copies it here in parts off the UI
    /// thread, saying how far it has come, then hands the copy to the
    /// system's opener as a local file is. A text copy the device's editor
    /// can save is writable, and its saves go back to the device; any other
    /// is read-only. The copy ends when `asker`, the pane it was opened
    /// from, closes.
    pub(super) fn open_device_file_in_system(
        &mut self,
        path: PathBuf,
        asker: Option<CardId>,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() || self.refuse_in_deleting_worktree(&path) {
            return Task::none();
        }
        self.copy_device_item_to_system(DeviceFileSource::File(path), false, asker)
    }

    /// [`Self::open_device_file_in_system`] for a control in the dialog that
    /// covers the workspace, such as the device dialog's Files, which the
    /// workspace's input guard would refuse.
    pub(super) fn copy_device_file_to_system(&mut self, path: PathBuf) -> Task<Message> {
        self.copy_device_item_to_system(DeviceFileSource::File(path), true, None)
    }

    /// What the pane `asker` has of the device's file at `path`.
    fn edited_here(&self, asker: Option<CardId>, path: &Path) -> EditedHere {
        match asker.and_then(|card| self.cards.get(&card)) {
            Some(CardRuntime::Repository(runtime))
                if runtime
                    .selected_path()
                    .is_some_and(|shown| runtime.descriptor.worktree.join(shown) == path) =>
            {
                EditedHere {
                    saved: runtime.saved_version(),
                    unsaved: runtime.is_dirty(),
                }
            }
            _ => EditedHere::default(),
        }
    }

    fn copy_device_item_to_system(
        &mut self,
        source: DeviceFileSource,
        in_dialog: bool,
        asker: Option<CardId>,
    ) -> Task<Message> {
        let edited = match &source {
            DeviceFileSource::File(path) => self.edited_here(asker, path),
            DeviceFileSource::ShownPage(_) => EditedHere::default(),
        };
        if let Some((id, open)) = self
            .external_opens
            .device_file_opens
            .iter_mut()
            .find(|(_, open)| open.source == source && open.edited.saved == edited.saved)
        {
            open.edited = edited;
            // What now shows the copy on its way is told how it ends.
            open.in_dialog |= in_dialog;
            if open.asker != asker {
                open.asker = None;
            }
            // Already on its way: say again how far it has come, in case
            // its notice was dismissed.
            let notice = open.notice(*id, (open.tenths > 0).then_some(open.tenths * 10));
            self.report_file_open(in_dialog, notice);
            return Task::none();
        }
        let id = uuid::Uuid::new_v4();
        let open = DeviceFileOpen {
            name: file_name(source.path()),
            device: crate::device::selected()
                .map_or_else(|| "the device".to_owned(), |device| device.name.clone()),
            source: source.clone(),
            tenths: 0,
            in_dialog,
            edited,
            asker,
            fetch: FetchHold::default(),
        };
        let device = open.device.clone();
        let cancel = open.fetch.token();
        self.report_file_open(open.in_dialog, open.notice(id, None));
        self.external_opens.device_file_opens.insert(id, open);
        use cosmic::iced::futures::SinkExt;
        cosmic::task::stream(cosmic::iced::stream::channel(
            4,
            async move |mut output: cosmic::iced::futures::channel::mpsc::Sender<Message>| {
                let (sender, receiver) = async_channel::bounded(2);
                let work = async {
                    let fetched = tokio::task::spawn_blocking(move || {
                        let copy = crate::device_service::file_download::fetch(
                            Path::new("/"),
                            source.path(),
                            &cancel,
                            |received, total| {
                                let _ = sender.try_send((received, total));
                            },
                        )?;
                        let fetched = source.fetched(copy, &device, |root, path| {
                            crate::device_service::request_observed_unless(root, path, &cancel)
                        });
                        // Whoever asked has gone, and maybe the window too, so
                        // nothing would take the copy.
                        if cancel.is_cancelled() {
                            fetched.discard();
                            return Err("Nobody waits for the file any more".to_owned());
                        }
                        Ok(fetched)
                    })
                    .await
                    .unwrap_or_else(|error| Err(format!("The file copy stopped: {error}")));
                    receiver.close();
                    fetched
                };
                let mut reports = output.clone();
                let forward = async {
                    while let Ok((received, total)) = receiver.recv().await {
                        let _ = reports
                            .send(Message::DeviceFileProgress(id, received, total))
                            .await;
                    }
                };
                let (fetched, ()) = cosmic::iced::futures::future::join(work, forward).await;
                let fetched = fetched.map(Box::new);
                let _ = output.send(Message::DeviceFileFetched(id, fetched)).await;
            },
        ))
    }

    /// Ends the copies whose pane has closed. A closed pane keeps its record,
    /// so having one doesn't mean it is still there.
    pub(super) fn cancel_stale_device_opens(&mut self) {
        let stale: Vec<_> = self
            .external_opens
            .device_file_opens
            .iter()
            .filter(|(_, open)| {
                open.asker.is_some_and(|card| {
                    self.is_put_away(card)
                        || !self
                            .card_state(card)
                            .is_some_and(|state| state.existence.is_open())
                })
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.external_opens.device_file_opens.remove(&id);
            self.resolve_notice(NoticeKey::DeviceFileOpen(id));
        }
    }

    /// Says how far a device file's copy has come, in tenths, for one large
    /// enough to take a while.
    pub(super) fn device_file_progress(&mut self, id: uuid::Uuid, received: u64, total: u64) {
        let Some(open) = self.external_opens.device_file_opens.get_mut(&id) else {
            return;
        };
        let tenths = received.saturating_mul(10) / total.max(1);
        if total > crate::device_service::file_download::PART_BYTES as u64
            && received < total
            && tenths > open.tenths
        {
            open.tenths = tenths;
            let notice = open.notice(id, Some(tenths * 10));
            let in_dialog = open.in_dialog;
            self.report_file_open(in_dialog, notice);
        }
    }

    pub(super) fn device_file_fetched(
        &mut self,
        id: uuid::Uuid,
        fetched: Result<Box<Fetched>, String>,
    ) -> Task<Message> {
        let Some(open) = self.external_opens.device_file_opens.remove(&id) else {
            // Its pane closed as the copy arrived.
            return fetched.map_or_else(
                |_| Task::none(),
                |unwanted| {
                    iced::Task::future(async move {
                        let _ = tokio::task::spawn_blocking(move || unwanted.discard()).await;
                    })
                    .discard()
                },
            );
        };
        let in_dialog = open.in_dialog;
        match fetched {
            Ok(fetched) => {
                let Fetched { copy, save_back } = *fetched;
                // The app opening is the answer; a failure to open says so.
                self.resolve_notice(NoticeKey::DeviceFileOpen(id));
                let Some(writable) = save_back else {
                    return self.hand_to_system(&copy, in_dialog);
                };
                let unsaved = open.edited.unsaved;
                let opened = copy_opened(
                    &open.name,
                    &open.device,
                    unsaved,
                    writable.as_ref().map(|_| ()),
                );
                if in_dialog && self.device_ui.open {
                    self.device_ui.notice = Some(opened);
                } else if unsaved || writable.is_err() {
                    // A file someone may expect to edit, or to hold what
                    // they typed.
                    self.status = Some(TransientNotice::warning(Raised::Asked, opened));
                }
                if let Ok(writable) = writable {
                    self.watch_device_copy(copy.clone(), writable, in_dialog);
                }
                self.hand_to_system(&copy, in_dialog)
            }
            Err(error) => {
                // A progress notice posted to the window, while the dialog
                // was closed, gives way to the failure wherever it goes.
                self.resolve_notice(NoticeKey::DeviceFileOpen(id));
                self.report_file_open(
                    in_dialog,
                    TransientNotice::error(Raised::Asked, error)
                        .with_key(NoticeKey::DeviceFileOpen(id)),
                );
                Task::none()
            }
        }
    }

    /// Open a provider-reported filesystem path without applying URL semantics,
    /// jumping to an optional fragment such as `L42`.
    /// Local callers resolve symlinks off-thread before creating the pane;
    /// device callers retain components for resolution by the owning daemon.
    pub(super) fn open_file_path_at(
        &mut self,
        source: CardId,
        path: PathBuf,
        fragment: Option<String>,
    ) -> Task<Message> {
        if self.workspace.card(source).is_none() || self.workspace_inputs_blocked() {
            return Task::none();
        }
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "That isn't a file's full path, so it can't be opened.",
            ));
            return Task::none();
        }
        if self.refuse_in_deleting_worktree(&path) {
            return Task::none();
        }
        self.open_file_in_pane(Some(source), path, fragment)
    }

    /// Opens `path` in a file pane. In a device window the pane reads and
    /// saves the device's file.
    pub(super) fn open_file_in_pane(
        &mut self,
        source: Option<CardId>,
        path: PathBuf,
        fragment: Option<String>,
    ) -> Task<Message> {
        self.open_file_in_pane_with_result(source, path, fragment).1
    }

    /// [`Self::open_file_in_pane`], also reporting whether a pane was opened
    /// or focused (`true`) versus refused (`false`).
    pub(super) fn open_file_in_pane_with_result(
        &mut self,
        source: Option<CardId>,
        path: PathBuf,
        fragment: Option<String>,
    ) -> (bool, Task<Message>) {
        if self.workspace_inputs_blocked() || self.refuse_in_deleting_worktree(&path) {
            return (false, Task::none());
        }
        let Some((directory, name)) = path.parent().zip(path.file_name()) else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "That link doesn't lead to a file.",
            ));
            return (false, Task::none());
        };
        let source = source.or_else(|| self.placement_anchor());
        // A path a pane on another device names is that device's, not this
        // computer's, and this computer's file has no place in its channel.
        if source.is_some_and(|card| self.refuse_card_elsewhere(card)) {
            return (false, Task::none());
        }
        // With nothing to place it beside, it opens in the active channel.
        if source.is_none()
            && let Some(channel) = self.durable.active_channel
            && self.refuse_channel_elsewhere(channel)
        {
            return (false, Task::none());
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| match source {
                Some(source) => channel.cards.contains(&source),
                None => !self.slots_shown() && self.durable.active_channel == Some(channel.id),
            })
            .map(|channel| (channel.id, channel.project_id));
        let scope = if channel.is_some() {
            None
        } else {
            source
                .and_then(|id| self.card_state(id))
                .and_then(|card| self.card_worktree(card))
                .map(Path::to_path_buf)
                .or_else(|| self.active_workspace.clone())
        };
        let project = channel
            .map(|(_, project)| project)
            .or_else(|| {
                source
                    .and_then(|id| self.card_state(id))
                    .and_then(|card| match &card.kind {
                        CardKind::Repository(view) => Some(view.project),
                        _ => None,
                    })
            })
            .or_else(|| {
                scope.as_deref().and_then(|scope| {
                    self.worktree_at(scope)
                        .map(|key| key.project_id)
                        .or_else(|| {
                            self.sidebar_model
                                .projects
                                .iter()
                                .find(|project| project.repository == scope)
                                .map(|project| project.id)
                        })
                })
            })
            .unwrap_or_else(ProjectId::new);
        // A pane already showing the file, even dirty, shows it again,
        // wherever it is in the strip, so one file never opens twice.
        // Otherwise only a dedicated, clean file pane is replaced, and only
        // the source itself or the pane directly after it, which the source's
        // last link opened: what a link opens appears beside it. Repository
        // browsing is separate.
        let in_scope = |card: CardId| {
            let owner = self
                .durable
                .channels
                .iter()
                .find(|channel| channel.cards.contains(&card));
            owner.map(|channel| channel.id) == channel.map(|(id, _)| id)
                && (channel.is_some()
                    || self
                        .card_state(card)
                        .and_then(|state| self.card_worktree(state))
                        == scope.as_deref())
        };
        let file_pane = |card: CardId| match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) if in_scope(card) => Some(runtime),
            _ => None,
        };
        let exact = self.workspace.order().find(|card| {
            file_pane(*card).is_some_and(|runtime| {
                runtime
                    .selected_path()
                    .is_some_and(|selected| runtime.descriptor.worktree.join(selected) == path)
            })
        });
        let beside = source
            .filter(|source| self.workspace.card(*source).is_some())
            .and_then(|source| {
                let next = self
                    .workspace
                    .order()
                    .skip_while(|card| *card != source)
                    .nth(1);
                [Some(source), next].into_iter().flatten().find(|card| {
                    file_pane(*card).is_some_and(|runtime| {
                        // Edits kept for a file come back once it is read, so
                        // until then nothing says whether the pane has any.
                        runtime.descriptor.selected_file.is_some()
                            && !runtime.document_opening()
                            && !runtime.blocks_navigation()
                    })
                })
            });
        let candidate = exact
            .map(|card| (card, true))
            .or_else(|| beside.map(|card| (card, false)));
        if let Some((card, true)) = candidate {
            self.shared_views.pending_reveals.remove(&card);
            let jump = match (self.cards.get_mut(&card), fragment) {
                (Some(CardRuntime::Repository(runtime)), Some(fragment)) => {
                    Some(repository_task(runtime.preview_fragment(card, &fragment)))
                }
                _ => None,
            };
            let jump = match jump {
                Some(task) => Task::batch([task, self.note_editor_place(card)]),
                None => Task::none(),
            };
            let update = self
                .workspace
                .focus(card)
                .unwrap_or_else(|_| ViewportUpdate::unchanged());
            return (
                true,
                Task::batch([jump, self.apply_viewport(update, true, DurableChange::None)]),
            );
        }
        let view = RepositoryView {
            project,
            repository: directory.to_path_buf(),
            worktree: directory.to_path_buf(),
            selected_file: Some(name.into()),
            reveal: None,
        };
        let card = candidate.map_or_else(CardId::new, |(card, _)| card);
        self.shared_views.pending_reveals.remove(&card);
        let title = normalize_card_name(&name.to_string_lossy()).unwrap_or_else(|| "File".into());
        self.retire_lsp_card(card);
        if candidate.is_none() {
            let mut runtime = RepositoryRuntime::new_directory(view.clone());
            runtime.set_auto_save(self.settings.editor_auto_save);
            runtime.set_auto_close(self.settings.editor_auto_close);
            drop(runtime.set_wrap(self.settings.editor_wrap()));
            runtime.set_syntax_theme(self.settings.syntax_theme());
            runtime.set_external_editors((*self.sidebar_model.external_editors).clone());
            self.cards
                .insert(card, CardRuntime::Repository(Box::new(runtime)));
        }
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return (false, Task::none());
        };
        let load = repository_task(runtime.retarget_file(card, view.clone()));
        let jump = fragment.map_or_else(Task::none, |fragment| {
            repository_task(runtime.preview_fragment(card, &fragment))
        });
        let update = if candidate.is_some() {
            if let Some(state) = self.card_state_mut(card) {
                state.title = title.clone();
                state.kind = CardKind::Repository(view);
            }
            let _ = self.workspace.rename_card(card, title);
            self.workspace.focus(card)
        } else {
            let (index, durable_index) = source.map_or_else(
                || self.pane_insertion_indices(),
                |source| self.pane_insertion_indices_after(source),
            );
            let width = self.new_pane_fraction(self.settings.default_column_fraction);
            let state = CardState {
                id: card,
                generation: self.durable.generation,
                title: title.clone(),
                width_fraction: width,
                existence: Existence::Open,
                kind: CardKind::Repository(view),
            };
            let durable = Arc::make_mut(&mut self.durable);
            durable.cards.insert(durable_index, state);
            if let Some(scope) = scope {
                durable.card_scopes.insert(card, scope.clone());
                self.worktree_owners.insert(card, scope);
            }
            if source.is_none() {
                self.register_channel_card(card);
            } else if let Some((owner, _)) = channel
                && let Some(channel) = Arc::make_mut(&mut self.durable)
                    .channels
                    .iter_mut()
                    .find(|channel| channel.id == owner)
            {
                channel.cards.push(card);
                channel.focused = Some(card);
            }
            self.retain_beside_local(card, source);
            self.set_presence(card, Exposure::Visible, Residency::Hot);
            self.hold_repository_pane(card);
            self.workspace.add_card(
                WorkspaceCard::new(card, title, CardWidth::Fraction(width))
                    .expect("file pane is valid"),
                index,
                true,
            )
        }
        .unwrap_or_else(|_| ViewportUpdate::unchanged());
        (
            true,
            Task::batch([
                load,
                jump,
                self.apply_viewport(update, true, DurableChange::Content),
            ]),
        )
    }

    pub(super) fn open_page_in_browser(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let Some(path) = runtime.selected_path() else {
            return Task::none();
        };
        if runtime.blocks_navigation() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Save the file before opening it in the browser",
            ));
            return Task::none();
        }
        let page = runtime.descriptor.worktree.join(path);
        // The integrated browser reads this computer's disk, so a device's
        // page is copied here for the system's browser.
        if runtime.files_on_device() {
            if self.refuse_card_elsewhere(card) {
                return Task::none();
            }
            return self.open_device_file_in_system(page, Some(card));
        }
        let Ok(url) = Url::from_file_path(page) else {
            return Task::none();
        };
        // The press is explicit; bypass the normal file-link route back to source.
        self.add_browser(url)
    }
}

/// Where the open-with-system-app gesture takes a local file link.
#[derive(Debug, PartialEq, Eq)]
enum SystemOpen {
    /// This computer's file, handed to its opener.
    Here,
    /// A device file, copied here first, since this computer's apps can't
    /// reach the device.
    DeviceCopy,
    /// A device folder, whose files are shown in cagents.
    DeviceFolder,
}

/// Whether the link to `path` says that it is a folder, by a slash at its end.
fn names_folder(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().ends_with(b"/")
}

fn system_open(remote: bool, path: &Path) -> SystemOpen {
    if !remote {
        SystemOpen::Here
    } else if names_folder(path) {
        SystemOpen::DeviceFolder
    } else {
        SystemOpen::DeviceCopy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::repository_runtime as runtime;
    use cosmic::iced::futures::StreamExt;

    fn app() -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.settings.editor_auto_save = false;
        app.settings.link_open_destination = LinkOpenDestination::SystemDefault;
        app.workspace.resize_viewport(1200.0);
        app
    }

    async fn settle(app: &mut Cagents, task: Task<Message>) {
        let mut pending = vec![task];
        while let Some(task) = pending.pop() {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(
                        message @ Message::Repository(_),
                    )) = action
                    {
                        pending.push(app.update(message));
                    }
                }
            }
        }
    }

    #[test]
    fn shown_page_copies_skip_the_device_editor() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        let copy = folder.path().join("page.html");
        let html = b"<p>Shown page</p>";
        std::fs::write(&copy, html).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o400)).unwrap();
        let path = PathBuf::from("/device/artifacts/page.html");

        let fetched = DeviceFileSource::ShownPage(path.clone()).fetched(copy, "device", |_, _| {
            panic!("a shown page must never reach the device editor")
        });
        assert!(fetched.save_back.is_none());
        assert_eq!(std::fs::read(&fetched.copy).unwrap(), html);
        assert_eq!(
            std::fs::metadata(&fetched.copy)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);

        let ordinary =
            DeviceFileSource::File(path).fetched(fetched.copy, "device", |root, name| {
                assert_eq!(root, Path::new("/device/artifacts"));
                assert_eq!(name, Path::new("page.html"));
                Ok(crate::device_service::copy_edits::Observed {
                    content: "<p>Shown page</p>".into(),
                    revision: None,
                })
            });
        assert!(matches!(ordinary.save_back, Some(Err(ReadOnly::Outdated))));
    }

    #[test]
    fn the_system_app_gesture_copies_a_device_file_here_and_shows_a_device_folder() {
        let file = Path::new("/var/tmp/report.pdf");
        assert_eq!(system_open(false, file), SystemOpen::Here);
        assert_eq!(system_open(false, Path::new("/var/tmp/")), SystemOpen::Here);
        assert_eq!(system_open(true, file), SystemOpen::DeviceCopy);
        assert_eq!(
            system_open(true, Path::new("/var/tmp/")),
            SystemOpen::DeviceFolder
        );
    }

    /// A file's path is copied whole and without the line a link gives, and
    /// what isn't a file has none.
    #[test]
    fn a_link_to_a_file_gives_the_files_path() {
        let chat = Some(Path::new("/work/app/.chat"));
        for (link, path) in [
            ("src/lib.rs", "/work/app/src/lib.rs"),
            ("src/lib.rs:42:7", "/work/app/src/lib.rs"),
            ("src/lib.rs#L42", "/work/app/src/lib.rs"),
            ("/etc/hosts:3", "/etc/hosts"),
            ("file:///work/my%20plan.md", "/work/my plan.md"),
        ] {
            assert_eq!(link_path(chat, link).as_deref(), Some(path), "{link}");
        }
        // A subagent's chat doesn't say which folder it is in.
        for (link, path) in [
            ("src/lib.rs:42", "src/lib.rs"),
            ("src/lib.rs#L42", "src/lib.rs"),
            ("../notes/my%20plan.md", "../notes/my plan.md"),
            ("a%23b.md#a%20heading", "a#b.md"),
        ] {
            assert_eq!(link_path(None, link).as_deref(), Some(path), "{link}");
        }
        for link in [
            "https://example.com/a.rs",
            "mailto:person@example.com",
            "javascript:alert(1)",
            "#heading",
        ] {
            assert_eq!(link_path(chat, link), None, "{link}");
        }
        assert!(names_file("~/notes/plan.md"));
    }

    /// A run's result names files as an agent writes them. One under the
    /// run's own folder isn't guessed at: that may be a worktree's copy.
    #[tokio::test]
    async fn a_run_result_opens_a_file_by_its_full_path() {
        use crate::automation_ui::Action;
        if crate::repository_widget::test_support::isolated_test(
            "app::file_ui::tests::a_run_result_opens_a_file_by_its_full_path",
        ) {
            return;
        }
        let mut app = app();
        crate::worktree_cleanup::prepare_standalone_editor_protection();
        let directory = tempfile::tempdir().unwrap();
        let report = directory.path().join("report.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([217, 0, 217, 255]))
            .save(&report)
            .unwrap();
        let before = app.workspace.order().count();
        for (link, said) in [
            ("src/main.rs:12", "Can't open \"src/main.rs\" from here."),
            ("main.rs:12", "Can't open \"main.rs\" from here."),
            ("mailto:someone@example.com", "Only web links and files"),
        ] {
            drop(app.update_automation_ui(Action::OpenLink(link.into())));
            let status = &app.status.as_ref().unwrap().message;
            assert!(status.starts_with(said), "{status}");
            assert_eq!(app.workspace.order().count(), before);
        }
        let link = report.to_str().unwrap().to_owned();
        let task = app.update_automation_ui(Action::OpenLink(link));
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert_eq!(app.card_state(card).unwrap().title, "report.png");
    }

    #[tokio::test]
    async fn missing_known_source_directory_retargets_the_file_pane_to_a_contextual_error() {
        if crate::repository_widget::test_support::isolated_test(
            "app::file_ui::tests::missing_known_source_directory_retargets_the_file_pane_to_a_contextual_error",
        ) {
            return;
        }
        let mut app = app();
        crate::worktree_cleanup::prepare_standalone_editor_protection();
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("old.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([217, 0, 217, 255]))
            .save(&old)
            .unwrap();
        let task = app.open_document_link(None, old.to_str().unwrap());
        settle(&mut app, task).await;
        let card = app.workspace.focused().unwrap();
        assert_eq!(
            runtime(&app, card).inspector_context().document,
            "Image preview"
        );
        assert_eq!(app.card_state(card).unwrap().title, "old.png");
        let before = app.workspace.order().count();

        // A known but unavailable source directory is different from an
        // unverified child cwd: resolve the former exactly, then show its own
        // failure. Neither route may borrow another repository's image.
        let missing = directory.path().join("retired-history");
        assert!(!missing.exists());
        let document = missing.join(".chat");
        let task = app.open_document_link_from(Some(card), Some(&document), "./image.png");
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(card));
        assert_eq!(app.workspace.order().count(), before);
        assert_eq!(app.card_state(card).unwrap().title, "image.png");
        let runtime = runtime(&app, card);
        assert_eq!(runtime.descriptor.worktree, missing);
        assert_eq!(runtime.selected_path(), Some(Path::new("image.png")));
        let context = runtime.inspector_context();
        assert_eq!(context.document, "Unavailable");
        let error = context.document_error.expect("explicit-file error");
        assert!(error.contains(&missing.join("image.png").display().to_string()));
        assert!(error.contains("on this device"));
        assert!(error.contains("os error 2"));
        assert!(runtime.editor_text().is_none());
    }

    #[tokio::test]
    async fn chat_image_links_keep_the_rendered_worktree_after_project_and_launch_changes() {
        use super::super::chat_ui::{Action, Target};
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().join("repository");
        let worktree = repository.join(".worktrees/review");
        let selected = directory.path().join("other-project");
        std::fs::create_dir_all(worktree.join("docs/screens")).unwrap();
        std::fs::create_dir_all(&selected).unwrap();
        for path in [
            worktree.join("image.png"),
            worktree.join("docs/screens/image.png"),
            worktree.parent().unwrap().join("parent.png"),
            worktree.join("docs/screens/été 界 #1%25.png"),
            worktree.join("docs/screens/literal * {one,two}.png"),
        ] {
            image::RgbaImage::from_pixel(2, 2, image::Rgba([7, 23, 42, 255]))
                .save(path)
                .unwrap();
        }
        for (link, expected) in [
            ("./image.png", worktree.join("image.png")),
            (
                "docs/screens/image.png",
                worktree.join("docs/screens/image.png"),
            ),
            (
                "../parent.png",
                worktree.parent().unwrap().join("parent.png"),
            ),
            (
                "docs/screens/été%20界%20%231%2525.png",
                worktree.join("docs/screens/été 界 #1%25.png"),
            ),
            (
                "docs/screens/literal%20*%20%7Bone,two%7D.png",
                worktree.join("docs/screens/literal * {one,two}.png"),
            ),
        ] {
            let mut app = app();
            drop(app.new_native_chat(crate::agent::Provider::Codex, Some(worktree.clone())));
            let source = app.workspace.focused().unwrap();
            let target: Target = match app.cards.get_mut(&source).unwrap() {
                CardRuntime::Chat(runtime) => {
                    // Simulate a later selection/launch change after rendering.
                    runtime.session.launch.recipe.working_directory = selected.clone();
                    runtime.target
                }
                _ => panic!("draft chat"),
            };
            app.active_workspace = Some(selected.clone());
            let click = Action::OpenDocumentFrom(target, Some(worktree.join(".chat")), link.into());
            let task = app.handle_chat_ui(click);
            settle(&mut app, task).await;
            let file = runtime(&app, app.workspace.focused().unwrap());
            assert_eq!(
                file.descriptor.worktree.join(file.selected_path().unwrap()),
                expected
            );
            assert_eq!(
                image::open(expected).unwrap().width(),
                2,
                "real PNG fixture"
            );
        }
    }

    /// `src/lib.rs:12` in a chat opens the file with its caret on line 12, as
    /// a range that starts there does.
    #[tokio::test]
    async fn chat_file_position_links_open_at_their_line() {
        use super::super::chat_ui::{Action, Target};
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory.path().to_path_buf();
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        let text: String = (1..=40).map(|line| format!("line {line}\n")).collect();
        std::fs::write(worktree.join("src/lib.rs"), text).unwrap();
        for link in ["src/lib.rs:12", "src/lib.rs:12-18", "src/lib.rs#L12-L18"] {
            let mut app = app();
            drop(app.new_native_chat(crate::agent::Provider::Codex, Some(worktree.clone())));
            let source = app.workspace.focused().unwrap();
            let target: Target = match app.cards.get(&source).unwrap() {
                CardRuntime::Chat(runtime) => runtime.target,
                _ => panic!("draft chat"),
            };
            let click = Action::OpenDocumentFrom(target, Some(worktree.join(".chat")), link.into());
            let task = app.handle_chat_ui(click);
            settle(&mut app, task).await;
            let file = runtime(&app, app.workspace.focused().unwrap());
            assert_eq!(
                file.descriptor.worktree.join(file.selected_path().unwrap()),
                worktree.join("src/lib.rs"),
                "{link}"
            );
            assert_eq!(file.cursor_position().map(|at| at.line), Some(11), "{link}");
        }
    }

    /// The gesture that sends a web link to the system browser sends a file
    /// an agent names to the application the system opens it with; the
    /// other gesture, and a plain click, open it here.
    #[tokio::test]
    async fn the_system_gesture_opens_a_chat_file_in_its_default_app() {
        use super::super::chat_ui::{Action, Target};
        use cosmic::iced::keyboard::Modifiers;
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory.path().to_path_buf();
        std::fs::write(worktree.join("index.html"), "<p>report</p>").unwrap();
        for (modifiers, gesture, system) in [
            (Modifiers::COMMAND, LinkOpenGesture::ControlClick, true),
            (
                Modifiers::COMMAND | Modifiers::SHIFT,
                LinkOpenGesture::ControlShiftClick,
                true,
            ),
            (
                Modifiers::COMMAND | Modifiers::SHIFT,
                LinkOpenGesture::ControlClick,
                false,
            ),
            (Modifiers::empty(), LinkOpenGesture::ControlClick, false),
        ] {
            let mut app = app();
            let opened: Arc<std::sync::Mutex<Vec<Url>>> = Arc::default();
            app.system_url_opener =
                cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
            app.settings.link_open_gesture = gesture;
            drop(app.new_native_chat(crate::agent::Provider::Codex, Some(worktree.clone())));
            let source = app.workspace.focused().unwrap();
            let target: Target = match app.cards.get(&source).unwrap() {
                CardRuntime::Chat(runtime) => runtime.target,
                _ => panic!("draft chat"),
            };
            app.keyboard_modifiers = modifiers;
            let cards = app.workspace.cards().len();
            let click =
                Action::OpenDocumentFrom(target, Some(worktree.join(".chat")), "index.html".into());
            let task = app.handle_chat_ui(click);
            settle(&mut app, task).await;
            let case = format!("{modifiers:?} with {gesture:?}");
            if system {
                assert_eq!(
                    *opened.lock().unwrap(),
                    [Url::from_file_path(worktree.join("index.html")).unwrap()],
                    "{case}"
                );
                assert_eq!(app.workspace.cards().len(), cards, "{case}: no pane opens");
            } else {
                assert!(opened.lock().unwrap().is_empty(), "{case}");
                let file = runtime(&app, app.workspace.focused().unwrap());
                assert_eq!(
                    file.descriptor.worktree.join(file.selected_path().unwrap()),
                    worktree.join("index.html"),
                    "{case}"
                );
            }
        }
    }

    /// The system gesture refuses a file in a worktree being deleted as
    /// opening it in a pane does, and says so in the same words.
    #[tokio::test]
    async fn the_system_gesture_opens_nothing_in_a_worktree_being_deleted() {
        use super::super::chat_ui::{Action, Target};
        use cosmic::iced::keyboard::Modifiers;
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory.path().to_path_buf();
        std::fs::write(worktree.join("index.html"), "<p>report</p>").unwrap();
        for modifiers in [Modifiers::COMMAND, Modifiers::empty()] {
            let mut app = app();
            let opened: Arc<std::sync::Mutex<Vec<Url>>> = Arc::default();
            app.system_url_opener =
                cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
            app.settings.link_open_gesture = LinkOpenGesture::ControlClick;
            drop(app.new_native_chat(crate::agent::Provider::Codex, Some(worktree.clone())));
            let source = app.workspace.focused().unwrap();
            let target: Target = match app.cards.get(&source).unwrap() {
                CardRuntime::Chat(runtime) => runtime.target,
                _ => panic!("draft chat"),
            };
            app.project_ui.begin_deleting(worktree.clone());
            app.keyboard_modifiers = modifiers;
            let cards = app.workspace.cards().len();
            let click =
                Action::OpenDocumentFrom(target, Some(worktree.join(".chat")), "index.html".into());
            let task = app.handle_chat_ui(click);
            settle(&mut app, task).await;
            assert!(opened.lock().unwrap().is_empty(), "{modifiers:?}");
            assert_eq!(app.workspace.cards().len(), cards, "{modifiers:?}");
            assert_eq!(
                app.status.as_ref().map(|notice| notice.message.as_str()),
                Some("That worktree is being deleted."),
                "{modifiers:?}"
            );
        }
    }

    /// A card's ID, title and size are what a command printed. Only the page
    /// they all name opens; any other says why in the card's words.
    #[tokio::test]
    async fn a_card_opens_only_the_page_it_names() {
        use crate::artifact::{Kind, Record, Shown, page_name};
        use std::os::unix::fs::PermissionsExt;

        /// What pressing the card says, once its page is checked.
        async fn press(app: &mut Cagents, store: &Path, shown: &Shown) -> Option<String> {
            let press = |app: &mut Cagents| {
                app.open_kept_page(
                    store.to_path_buf(),
                    shown.clone(),
                    LinkOpenDestination::SystemDefault,
                )
            };
            let mut checking = iced::runtime::task::into_stream(press(app)).unwrap();
            // Pressed again before the answer, it opens once.
            assert_eq!(press(app).units(), 0);
            while let Some(action) = checking.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    let Message::PageChecked {
                        shown,
                        destination,
                        result,
                    } = message
                    else {
                        panic!("the page's check");
                    };
                    let again = app.page_checked(&shown, destination, result.clone());
                    settle(app, again).await;
                    assert_eq!(app.page_checked(&shown, destination, result).units(), 0);
                }
            }
            app.status.take().map(|notice| notice.message)
        }

        let store = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let write = |name: String, bytes: &[u8]| {
            let path = store.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let id = uuid::Uuid::from_u128(7);
        let body = b"<p>report</p>";
        let record = Record {
            version: 1,
            id,
            kind: Kind::Html,
            title: "Report".into(),
            session: uuid::Uuid::from_u128(9),
            source: "report.html".into(),
            bytes: body.len() as u64,
            sha256: cagents::digest::sha256_hex(body),
            created_ms: 0,
        };
        write(page_name(id), body);
        write(
            format!("{}.json", id.as_hyphenated()),
            &serde_json::to_vec(&record).unwrap(),
        );
        let shown = Shown {
            id,
            title: "Report".into(),
            path: store.path().join(page_name(id)),
            bytes: body.len() as u64,
        };
        let mut app = app();
        let opened: Arc<std::sync::Mutex<Vec<Url>>> = Arc::default();
        app.system_url_opener =
            cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));

        assert_eq!(press(&mut app, store.path(), &shown).await, None);
        let page = Url::from_file_path(store.path().join(page_name(id))).unwrap();
        assert_eq!(*opened.lock().unwrap(), [page]);
        opened.lock().unwrap().clear();

        let other = Shown {
            title: "Budget".into(),
            ..shown.clone()
        };
        assert_eq!(
            press(&mut app, store.path(), &other).await.as_deref(),
            Some("The saved page this card points to isn't “Budget”, so it wasn't opened.")
        );
        let removed = Shown {
            id: uuid::Uuid::from_u128(8),
            ..shown.clone()
        };
        assert_eq!(
            press(&mut app, store.path(), &removed).await.as_deref(),
            Some("The saved copy of “Report” is no longer on this computer.")
        );
        write(page_name(id), b"<p>changed</p>");
        assert_eq!(
            press(&mut app, store.path(), &shown).await.as_deref(),
            Some("The saved copy of “Report” couldn't be opened.")
        );
        assert!(opened.lock().unwrap().is_empty());
        assert!(app.external_opens.page_opens.is_empty());
    }

    /// In a device window `~/` names the device's home, never this computer's.
    #[test]
    fn a_home_relative_link_in_a_device_window_names_the_devices_home() {
        let device = Path::new("/home/device-user");
        let Ok(DocumentLink::Local { path, fragment }) =
            file_in_home("notes/my%20plan.md#next", Some(device), true)
        else {
            panic!("a device file");
        };
        assert_eq!(path, device.join("notes/my plan.md"));
        assert_eq!(fragment.as_deref(), Some("next"));
        // Until the device has said where its home is, the link is refused
        // rather than read against this computer's home.
        let refused = file_in_home("notes/a.md", None, true).unwrap_err();
        assert!(
            refused.contains("device's home folder isn't known"),
            "{refused}"
        );
    }

    /// `~/` names the home folder, not a folder of that name in the
    /// conversation's working directory.
    #[tokio::test]
    async fn a_home_relative_chat_file_opens_from_the_home_folder() {
        use super::super::chat_ui::{Action, Target};
        let directory = tempfile::tempdir().unwrap();
        let mut app = app();
        let opened: Arc<std::sync::Mutex<Vec<Url>>> = Arc::default();
        app.system_url_opener =
            cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        drop(app.new_native_chat(
            crate::agent::Provider::Codex,
            Some(directory.path().to_path_buf()),
        ));
        let target: Target = match app.cards.get(&app.workspace.focused().unwrap()).unwrap() {
            CardRuntime::Chat(runtime) => runtime.target,
            _ => panic!("draft chat"),
        };
        app.keyboard_modifiers = cosmic::iced::keyboard::Modifiers::COMMAND;
        let click = Action::OpenDocumentFrom(
            target,
            Some(directory.path().join(".chat")),
            "~/.config/app/my%20settings.toml:3".into(),
        );
        let task = app.handle_chat_ui(click);
        settle(&mut app, task).await;
        let home = directories::UserDirs::new().unwrap().home_dir().to_owned();
        assert_eq!(
            *opened.lock().unwrap(),
            [Url::from_file_path(home.join(".config/app/my settings.toml")).unwrap()]
        );
    }

    /// A link to a file that is gone says so, rather than what the desktop
    /// made of it. Any other failure keeps the desktop's own words.
    #[tokio::test]
    async fn a_file_that_is_gone_says_so_when_opened() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = app();
        // The desktop's own opener fails on such a file before it starts
        // anything.
        app.system_url_opener = cagents_ui_kit::file_manager::SystemUrlOpener::Desktop;
        for (gone, name) in [("plan.md", "plan.md"), ("removed/notes.md", "notes.md")] {
            let task = app.open_file_in_system(directory.path().join(gone));
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            let Some(iced::runtime::Action::Output(cosmic::Action::App(message))) =
                stream.next().await
            else {
                panic!("the opener's answer");
            };
            drop(app.update(message));
            let notice = super::super::tests::last_notice(&app).unwrap().clone();
            assert_eq!(notice.into_text(), format!("{name} no longer exists."));
        }

        let kept = directory.path().join("kept.md");
        std::fs::write(&kept, "kept").unwrap();
        let why = NotOpened::of(&kept, "no application handles it".into()).await;
        assert_eq!(
            why.notice("kept.md").into_text(),
            "Couldn't open kept.md in its default app.\nno application handles it"
        );
    }

    #[tokio::test]
    async fn a_worktrees_folder_opens_through_the_shared_opener() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = app();
        let opened: Arc<std::sync::Mutex<Vec<Url>>> = Arc::default();
        app.system_url_opener =
            cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        let task = app.update(Message::PullRequestUi(
            super::super::pull_request_ui::Action::OpenFolder(directory.path().to_path_buf()),
        ));
        settle(&mut app, task).await;
        assert_eq!(
            *opened.lock().unwrap(),
            [Url::from_directory_path(directory.path()).unwrap()]
        );
    }

    /// An item the desktop only selects says why, however it was opened: the
    /// person asked to open it.
    #[test]
    fn an_item_shown_instead_of_opened_says_why() {
        use cagents_ui_kit::file_manager::{Held, Opened};

        let shown = Opened::ShownInFolder(Held::Program);
        let named = "tool.AppImage can run as a program, so it is shown in your file manager \
                     instead of opened";
        let unnamed = "This file can run as a program, so it is shown in your file manager \
                       instead of opened";
        for (message, expected) in [
            (
                Message::SystemFileOpened {
                    name: "tool.AppImage".into(),
                    in_dialog: false,
                    result: Ok(shown),
                },
                named,
            ),
            #[cfg(target_os = "linux")]
            (
                Message::BrowserDocumentOpened {
                    name: "tool.AppImage".into(),
                    result: Ok(shown),
                },
                named,
            ),
            (Message::ExternalUrlOpened(Ok(shown)), unnamed),
            #[cfg(target_os = "linux")]
            (
                Message::BrowserFallbackOpened {
                    result: Ok(shown),
                    reason: crate::capability::BrowserUnavailable::NotWayland,
                },
                unnamed,
            ),
        ] {
            let mut app = app();
            drop(app.update(message));
            assert_eq!(
                app.notices
                    .recent()
                    .map(|entry| entry.notice.message.as_str())
                    .collect::<Vec<_>>(),
                [expected]
            );
        }
    }

    #[tokio::test]
    async fn unknown_child_directory_refuses_relative_links_without_reading_parent_files() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("image.png"),
            "parent's unrelated file",
        )
        .unwrap();
        let mut app = app();
        let source = app.workspace.focused().unwrap();
        let before = app.workspace.cards().len();
        let task = app.open_document_link_from(Some(source), None, "image.png");
        settle(&mut app, task).await;
        assert_eq!(app.workspace.cards().len(), before);
        assert_eq!(app.workspace.focused(), Some(source));
        assert!(app.status.as_ref().is_some_and(|notice| {
            notice.message.contains("image.png")
                && notice.message.contains("doesn't say which folder it's in")
        }));
        let absolute = directory.path().join("absolute.txt");
        std::fs::write(&absolute, "explicit child artifact").unwrap();
        let task = app.open_document_link_from(Some(source), None, absolute.to_str().unwrap());
        settle(&mut app, task).await;
        assert_eq!(
            runtime(&app, app.workspace.focused().unwrap())
                .editor_text()
                .as_deref(),
            Some("explicit child artifact")
        );
    }

    #[tokio::test]
    async fn nul_file_links_refuse_editor_creation_and_preserve_workspace_save() {
        let directory = tempfile::tempdir().unwrap();
        let valid = directory.path().join("valid.txt");
        std::fs::write(&valid, "existing editor content").unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.editor_auto_save = false;
        app.workspace.resize_viewport(1200.0);
        let task = app.open_document_link(None, Url::from_file_path(&valid).unwrap().as_str());
        settle(&mut app, task).await;
        let editor = app.workspace.focused().unwrap();
        let before = Arc::clone(&app.durable);
        let store = crate::persistence::StateStore::open(
            directory.path().join("state.sqlite3"),
            crate::model::BootId::new("owned-invalid-link-proof"),
        )
        .unwrap();
        let empty = std::collections::BTreeMap::new();
        let committed = store
            .save_workspace(
                &before,
                crate::persistence::SnapshotBase {
                    workspace: 0,
                    cards: &empty,
                },
            )
            .unwrap();
        let task = app.open_document_link(None, "file:///owned/bad%00.txt");
        settle(&mut app, task).await;
        assert_eq!(app.workspace.cards().len(), 1);
        assert_eq!(app.workspace.focused(), Some(editor));
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("existing editor content")
        );
        assert_eq!(app.durable, before);
        let committed = store
            .save_workspace(
                &app.durable,
                crate::persistence::SnapshotBase {
                    workspace: committed.generation,
                    cards: &committed.card_generations,
                },
            )
            .unwrap();
        let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
        assert_eq!(saved.generation, committed.generation);
        assert_eq!(saved.cards.len(), 1);
        let CardKind::Repository(view) = &saved.cards[0].kind else {
            panic!("existing editor missing")
        };
        assert_eq!(view.selected_file.as_deref(), Some(Path::new("valid.txt")));
    }

    #[tokio::test]
    async fn escaped_file_link_persists_and_restores_the_exact_selected_file() {
        #[cfg(target_os = "linux")]
        use std::os::unix::ffi::OsStringExt;
        let directory = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let name = std::ffi::OsString::from_vec(b"byte-\xff.txt".to_vec());
        #[cfg(target_os = "macos")] // APFS requires valid UTF-8 filenames.
        let name = std::ffi::OsString::from("byte-雪.txt");
        let path = directory.path().join(&name);
        std::fs::write(&path, "owned raw filename content").unwrap();
        let target = Url::from_file_path(&path).unwrap().to_string();
        #[cfg(target_os = "linux")]
        assert!(target.contains("%FF"));
        #[cfg(target_os = "macos")]
        assert!(target.contains("%E9%9B%AA"));
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.settings.editor_auto_save = false;
        app.workspace.resize_viewport(1200.0);
        let store = crate::persistence::StateStore::open(
            directory.path().join("state.sqlite3"),
            crate::model::BootId::new("owned-byte-path-proof"),
        )
        .unwrap();
        let empty = std::collections::BTreeMap::new();
        let before = store
            .save_workspace(
                &app.durable,
                crate::persistence::SnapshotBase {
                    workspace: 0,
                    cards: &empty,
                },
            )
            .unwrap();
        let task = app.open_document_link(None, &target);
        settle(&mut app, task).await;
        let editor = app
            .workspace
            .focused()
            .expect("real file link opened an editor");
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("owned raw filename content")
        );
        assert_eq!(
            runtime(&app, editor).descriptor.selected_file.as_deref(),
            Some(Path::new(&name))
        );
        let result = store.save_workspace(
            &app.durable,
            crate::persistence::SnapshotBase {
                workspace: before.generation,
                cards: &before.card_generations,
            },
        );
        let committed =
            result.expect("raw selected filenames must not reject the workspace snapshot");
        let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
        assert_eq!(saved.generation, committed.generation);
        let CardKind::Repository(view) = saved
            .cards
            .iter()
            .find(|card| card.id == editor)
            .unwrap()
            .kind
            .clone()
        else {
            panic!("saved editor missing")
        };
        assert_eq!(view.selected_file.as_deref(), Some(Path::new(&name)));
        let mut restored = RepositoryRuntime::new(view);
        let task = repository_task(restored.initial_load(editor));
        app.cards
            .insert(editor, CardRuntime::Repository(Box::new(restored)));
        settle(&mut app, task).await;
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("owned raw filename content")
        );
        println!("actual nonUTF8 file link persisted and restored byte-exact selected_file");
    }

    #[tokio::test]
    async fn file_links_open_source_beside_the_terminal_reuse_and_restore_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("report one.html");
        let second = directory.path().join("next.txt");
        std::fs::write(&first, "<h1>Local result</h1>").unwrap();
        std::fs::write(&second, "second file").unwrap();
        let mut app = app();
        let terminal = app.workspace.focused().unwrap();
        let scope = PathBuf::from("/source-worktree");
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(terminal, scope.clone());
        app.worktree_owners.insert(terminal, scope.clone());
        let task = app.update(Message::OpenLink(
            terminal,
            Url::from_file_path(&first).unwrap(),
            LinkOpenGesture::ControlClick,
        ));
        settle(&mut app, task).await;
        let editor = app.workspace.focused().unwrap();
        assert_ne!(editor, terminal);
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            vec![terminal, editor]
        );
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("<h1>Local result</h1>")
        );
        assert!(runtime(&app, editor).is_directory_only());
        assert_eq!(app.durable.card_scopes.get(&editor), Some(&scope));
        assert_eq!(
            app.card_state(editor).unwrap().width_fraction,
            app.settings.default_column_fraction
        );
        assert!(
            app.workspace.is_animating(),
            "exercise reuse before the focused editor's reveal animation finishes"
        );

        let task = app.update(Message::OpenDocumentLink(
            terminal,
            Url::from_file_path(&second).unwrap().into(),
        ));
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(editor));
        assert_eq!(app.workspace.cards().len(), 2);
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("second file")
        );

        let saved: WorkspaceState =
            serde_json::from_slice(&serde_json::to_vec(&*app.durable).unwrap()).unwrap();
        let CardKind::Repository(view) = saved
            .cards
            .iter()
            .find(|state| state.id == editor)
            .unwrap()
            .kind
            .clone()
        else {
            panic!()
        };
        assert_eq!(view.selected_file, Some(PathBuf::from("next.txt")));
        let mut restored = RepositoryRuntime::new(view);
        let task = restored.initial_load(editor);
        app.cards
            .insert(editor, CardRuntime::Repository(Box::new(restored)));
        settle(&mut app, repository_task(task)).await;
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("second file")
        );
    }

    /// A link opens beside its terminal even when a clean file pane further
    /// along could take it, and a file already open is shown where it is.
    #[tokio::test]
    async fn file_links_open_beside_their_source_not_in_a_further_file_pane() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.txt");
        let second = directory.path().join("second.txt");
        std::fs::write(&first, "first file").unwrap();
        std::fs::write(&second, "second file").unwrap();
        let mut app = app();
        let terminal = app.workspace.focused().unwrap();
        let scope = PathBuf::from("/source-worktree");
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(terminal, scope.clone());
        app.worktree_owners.insert(terminal, scope);
        let link = |app: &mut Cagents, path: &Path| {
            app.update(Message::OpenDocumentLink(
                terminal,
                Url::from_file_path(path).unwrap().into(),
            ))
        };
        let task = link(&mut app, &first);
        settle(&mut app, task).await;
        let far = app.workspace.focused().unwrap();
        // A copy of the terminal now sits between it and the file.
        drop(app.update(Message::FocusCard(terminal)));
        drop(app.clone_focused_pane());
        let between = app.workspace.focused().unwrap();
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [terminal, between, far]
        );

        drop(app.update(Message::FocusCard(terminal)));
        let task = link(&mut app, &second);
        settle(&mut app, task).await;
        let beside = app.workspace.focused().unwrap();
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [terminal, beside, between, far]
        );
        assert_eq!(
            runtime(&app, far).editor_text().as_deref(),
            Some("first file")
        );

        drop(app.update(Message::FocusCard(terminal)));
        let task = link(&mut app, &first);
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(far));
        assert_eq!(app.workspace.cards().len(), 4);
        assert_eq!(
            runtime(&app, beside).editor_text().as_deref(),
            Some("second file")
        );
    }

    #[tokio::test]
    async fn dirty_file_links_preserve_buffers_and_channel_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.md");
        let second = directory.path().join("second.txt");
        std::fs::write(&first, "first").unwrap();
        std::fs::write(&second, "second").unwrap();
        let mut app = app();
        let terminal = app.workspace.focused().unwrap();
        let channel = crate::model::ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: ProjectId::new(),
            title: "Results".into(),
            ordinal: 0,
            shared: false,
            cards: vec![terminal],
            focused: Some(terminal),
            checkout: None,
        });
        durable.active_channel = Some(channel);
        let task = app.open_document_link(
            Some(terminal),
            Url::from_file_path(&first).unwrap().as_str(),
        );
        settle(&mut app, task).await;
        let first_card = app.workspace.focused().unwrap();
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: first_card,
                action: repository_widget::EditorAction::Edit(
                    repository_widget::EditorEdit::Insert('!'),
                ),
            })),
        );
        assert!(runtime(&app, first_card).is_dirty());
        let dirty = runtime(&app, first_card).editor_text();
        let task = app.open_document_link(
            Some(terminal),
            Url::from_file_path(&first).unwrap().as_str(),
        );
        settle(&mut app, task).await;
        assert_eq!(app.workspace.focused(), Some(first_card));
        assert_eq!(runtime(&app, first_card).editor_text(), dirty);
        let task = app.open_document_link(
            Some(terminal),
            Url::from_file_path(&second).unwrap().as_str(),
        );
        settle(&mut app, task).await;
        let second_card = app.workspace.focused().unwrap();
        assert_ne!(first_card, second_card);
        assert_eq!(runtime(&app, first_card).editor_text(), dirty);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        let channel = &app.durable.channels[0];
        assert!(channel.cards.contains(&first_card) && channel.cards.contains(&second_card));
    }

    #[tokio::test]
    async fn document_link_coordinates_survive_dispatch_and_file_loading() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.md");
        let target = directory.path().join("target.txt");
        let encoded_name = directory.path().join("target#part?.txt");
        let numeric_name = directory.path().join("target.txt:12:3");
        let text: String = (1..=16)
            .map(|line| format!("line {line:02} content\n"))
            .collect();
        std::fs::write(&source, "[target](target.txt#L12:3)\n").unwrap();
        std::fs::write(&target, &text).unwrap();
        std::fs::write(&encoded_name, &text).unwrap();
        std::fs::write(&numeric_name, &text).unwrap();
        let file_url = Url::from_file_path(&target).unwrap();
        for (uri, expected_path, line, column) in [
            ("target.txt#L12:3".to_owned(), &target, 11, 2),
            (format!("{}#L12:3", target.display()), &target, 11, 2),
            (format!("{file_url}#L12:3"), &target, 11, 2),
            ("target.txt:12:3".to_owned(), &target, 11, 2),
            ("target.txt?revision=7:3".to_owned(), &target, 0, 0),
            ("target.txt?revision=7:3#L12:3".to_owned(), &target, 11, 2),
            ("target%23part%3F.txt:12:3".to_owned(), &encoded_name, 11, 2),
            (
                format!("file:{}", numeric_name.display()),
                &numeric_name,
                0,
                0,
            ),
            (
                format!("FILE:{}", numeric_name.display()),
                &numeric_name,
                0,
                0,
            ),
        ] {
            let mut app = app();
            let terminal = app.workspace.focused().unwrap();
            let task = app.update(Message::OpenDocumentLink(
                terminal,
                Url::from_file_path(&source).unwrap().into(),
            ));
            settle(&mut app, task).await;
            let editor = app.workspace.focused().unwrap();
            assert_ne!(editor, terminal);
            assert_eq!(
                runtime(&app, editor).selected_path(),
                Some(Path::new("source.md"))
            );

            // Use the actual rendered-document action and loader callbacks;
            // the fragment must also survive the deferred Loading state.
            let task = app.update(Message::Repository(RepositoryAction::MarkdownLink {
                card: editor,
                uri: uri.clone(),
            }));
            settle(&mut app, task).await;
            let runtime = runtime(&app, editor);
            assert_eq!(app.workspace.focused(), Some(editor), "{uri}");
            assert_eq!(
                runtime
                    .descriptor
                    .worktree
                    .join(runtime.selected_path().unwrap()),
                *expected_path,
                "{uri}"
            );
            assert_eq!(
                runtime.editor_text().as_deref(),
                Some(text.as_str()),
                "{uri}"
            );
            assert_eq!(
                runtime.cursor_position(),
                Some(crate::lsp::LspPosition::new(line, column)),
                "{uri}"
            );
            assert!(!runtime.is_dirty(), "navigation must not edit {uri}");
            assert_eq!(
                std::fs::read_to_string(expected_path).unwrap(),
                text,
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn local_document_links_resolve_relative_paths_but_chat_rejects_remote_files() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.md");
        std::fs::write(&first, "[next](next%20file.md#result)").unwrap();
        std::fs::write(directory.path().join("next file.md"), "# Result\nEvidence").unwrap();
        let mut app = app();
        let terminal = app.workspace.focused().unwrap();
        let task =
            app.open_document_link(Some(terminal), Url::from_file_path(first).unwrap().as_str());
        settle(&mut app, task).await;
        let editor = app.workspace.focused().unwrap();
        let task = app.update(Message::Repository(RepositoryAction::MarkdownLink {
            card: editor,
            uri: "next%20file.md#result".into(),
        }));
        settle(&mut app, task).await;
        assert_eq!(
            runtime(&app, editor).editor_text().as_deref(),
            Some("# Result\nEvidence")
        );
        assert_eq!(
            runtime(&app, editor).inspector_context().markdown_mode,
            Some("Preview")
        );
        for link in [
            "file://remote/etc/passwd",
            "javascript:alert(1)",
            "relative.txt",
        ] {
            let task = app.update(Message::OpenDocumentLink(terminal, link.into()));
            settle(&mut app, task).await;
            assert_eq!(app.workspace.cards().len(), 2);
            assert_eq!(
                runtime(&app, editor).editor_text().as_deref(),
                Some("# Result\nEvidence")
            );
            assert!(!app.notices.entries.is_empty());
        }
    }

    #[tokio::test]
    async fn source_ownership_beats_sidebar_selection_and_other_visible_file_scopes() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("one.txt");
        let second = directory.path().join("two.txt");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();
        let mut app = app();
        app.workspace.resize_viewport(1600.0);
        let source_a = app.workspace.focused().unwrap();
        app.workspace
            .set_card_width(source_a, CardWidth::Fixed(180.0))
            .unwrap();
        let [project_a, project_b] = [ProjectId::new(), ProjectId::new()];
        let [scope_a, scope_b] = [PathBuf::from("/scope-a"), PathBuf::from("/scope-b")];
        for (project, scope) in [(project_a, &scope_a), (project_b, &scope_b)] {
            app.sidebar_model.projects.push(SidebarProject::new(
                project,
                RepositoryId::new(),
                "Project".into(),
                scope.clone(),
                vec![SidebarWorktree::from_durable(
                    crate::model::WorktreeId::new(),
                    scope.clone(),
                    None,
                )],
                Vec::new(),
            ));
        }
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(source_a, scope_a.clone());
        app.worktree_owners.insert(source_a, scope_a.clone());
        drop(
            app.add_repository_card(project_b, scope_b.clone(), scope_b.clone(), None)
                .1,
        );
        let browser = app.workspace.focused().unwrap();
        app.workspace
            .set_card_width(browser, CardWidth::Fixed(180.0))
            .unwrap();
        let key = app.sidebar_model.worktree_at(&scope_b).unwrap();
        app.sidebar_state.apply(&SidebarAction::OpenWorktree {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            path: scope_b.clone(),
        });
        let task =
            app.open_document_link(Some(source_a), Url::from_file_path(first).unwrap().as_str());
        settle(&mut app, task).await;
        let file_a = app.workspace.focused().unwrap();
        assert_ne!(file_a, browser);
        assert!(runtime(&app, browser).selected_path().is_none());
        assert_eq!(runtime(&app, file_a).descriptor.project, project_a);
        assert_eq!(app.durable.card_scopes.get(&file_a), Some(&scope_a));
        // Repository loading does not advance the pane's layout/reveal animation.
        let update = app.workspace.tick(std::time::Duration::from_secs(1));
        drop(app.apply_viewport(update, true, DurableChange::None));
        assert_eq!(
            app.workspace.visibility(file_a),
            Some(VisibilityClass::Visible)
        );
        let task =
            app.open_document_link(Some(browser), Url::from_file_path(second).unwrap().as_str());
        settle(&mut app, task).await;
        let file_b = app.workspace.focused().unwrap();
        assert_ne!(
            file_a, file_b,
            "a file pane owned by another scope cannot be repurposed"
        );
        assert_eq!(runtime(&app, file_a).editor_text().as_deref(), Some("one"));
        assert_eq!(runtime(&app, file_b).editor_text().as_deref(), Some("two"));
        assert_eq!(runtime(&app, file_b).descriptor.project, project_b);
        assert_eq!(app.durable.card_scopes.get(&file_b), Some(&scope_b));
    }

    fn pull_request_link_app(
        numbers: &[u64],
    ) -> (
        Cagents,
        ProjectId,
        super::super::chat_ui::Target,
        Arc<std::sync::Mutex<Vec<Url>>>,
    ) {
        let (mut app, project) = super::super::tests::pull_request_test_app(numbers);
        app.settings.link_open_destination = LinkOpenDestination::SystemDefault;
        let opened = Arc::<std::sync::Mutex<Vec<Url>>>::default();
        app.system_url_opener =
            cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        drop(app.new_native_chat(crate::agent::Provider::Codex, Some(PathBuf::from("/repo"))));
        let chat_card = app.workspace.focused().unwrap();
        let target = match app.cards.get(&chat_card).unwrap() {
            CardRuntime::Chat(runtime) => runtime.target,
            _ => panic!("draft chat"),
        };
        (app, project, target, opened)
    }

    #[test]
    fn chat_pull_request_links_open_and_reuse_native_review_pane_under_review_target() {
        use super::super::chat_ui::Action;

        let (mut app, _project, target, opened) = pull_request_link_app(&[7, 8]);
        app.settings.pull_request_open_target = PullRequestOpenTarget::Review;

        // Clicking a PR link in chat markdown opens the native review pane.
        drop(app.handle_chat_ui(Action::OpenDocumentFrom(
            target,
            Some(PathBuf::from("/repo/.chat")),
            "https://github.com/o/r/pull/7".into(),
        )));
        let review_card = app
            .pull_requests_card(Path::new("/repo"))
            .expect("native PR review pane opens for matching local project");
        match app.cards.get(&review_card) {
            Some(CardRuntime::PullRequests(pane)) => assert!(pane.review.is_on(7)),
            _ => panic!("expected pull request review pane"),
        }
        assert!(opened.lock().unwrap().is_empty());

        // Clicking another PR link in the same repo (via OpenSharedUrl) reuses the existing pane.
        drop(app.handle_chat_ui(Action::OpenSharedUrl(
            target,
            "https://github.com/o/r/pull/8".into(),
        )));
        assert_eq!(
            app.pull_requests_card(Path::new("/repo")),
            Some(review_card)
        );
        assert_eq!(
            app.durable
                .cards
                .iter()
                .filter(|card| matches!(card.kind, CardKind::PullRequests(_)))
                .count(),
            1,
            "reuses existing review pane rather than opening a duplicate"
        );
        match app.cards.get(&review_card) {
            Some(CardRuntime::PullRequests(pane)) => assert!(pane.review.is_on(8)),
            _ => panic!("expected pull request review pane"),
        }
        assert!(opened.lock().unwrap().is_empty());

        // Direct Action::OpenUrl also reuses the native review pane.
        drop(app.handle_chat_ui(Action::OpenUrl("https://github.com/o/r/pull/7".into())));
        assert_eq!(
            app.pull_requests_card(Path::new("/repo")),
            Some(review_card)
        );
        match app.cards.get(&review_card) {
            Some(CardRuntime::PullRequests(pane)) => assert!(pane.review.is_on(7)),
            _ => panic!("expected pull request review pane"),
        }
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn chat_pull_request_links_open_external_url_under_link_target_and_gesture() {
        use super::super::chat_ui::Action;
        use cosmic::iced::keyboard::Modifiers;

        let url = "https://github.com/o/r/pull/7";
        let (mut app, _project, target, opened) = pull_request_link_app(&[7]);
        app.settings.pull_request_open_target = PullRequestOpenTarget::Link;

        let task = app.handle_chat_ui(Action::OpenDocumentFrom(
            target,
            Some(PathBuf::from("/repo/.chat")),
            url.into(),
        ));
        settle(&mut app, task).await;
        assert!(app.pull_requests_card(Path::new("/repo")).is_none());
        assert_eq!(*opened.lock().unwrap(), [Url::parse(url).unwrap()]);

        // Under Review target, holding the browser-link gesture still opens externally.
        opened.lock().unwrap().clear();
        app.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        app.keyboard_modifiers = Modifiers::CTRL;
        let task = app.handle_chat_ui(Action::OpenSharedUrl(target, url.into()));
        settle(&mut app, task).await;
        assert!(app.pull_requests_card(Path::new("/repo")).is_none());
        assert_eq!(*opened.lock().unwrap(), [Url::parse(url).unwrap()]);
    }

    #[tokio::test]
    async fn an_issue_link_opens_it_here_and_its_page_on_github_opens_there() {
        use super::super::chat_ui::Action;
        use crate::pull_request_review::{self, issues};

        let url = "https://github.com/o/r/issues/9";
        let (mut app, _project, target, opened) = pull_request_link_app(&[7]);
        app.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        drop(app.handle_chat_ui(Action::OpenDocumentFrom(
            target,
            Some(PathBuf::from("/repo/.chat")),
            url.into(),
        )));
        let card = app
            .pull_requests_card(Path::new("/repo"))
            .expect("the project's pane opens");
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("expected the project's pane");
        };
        assert_eq!(pane.review.open_issue(), Some(9));
        assert!(opened.lock().unwrap().is_empty());

        let task = app.apply_pull_request_review(
            card,
            pull_request_review::Action::Issues(issues::Action::OnGitHub),
        );
        settle(&mut app, task).await;
        assert_eq!(*opened.lock().unwrap(), [Url::parse(url).unwrap()]);
    }

    #[tokio::test]
    async fn chat_links_for_unknown_remote_non_pr_or_subpage_fall_back_to_external_url() {
        use super::super::chat_ui::Action;

        // Unknown / closed repository falls back to external URL.
        let (mut app, _project, target, opened) = pull_request_link_app(&[7]);
        app.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        for url in [
            "https://github.com/other/repo/pull/7",
            "https://github.com/other/repo/issues/7",
            "https://github.com/o/r/issues/7#issuecomment-1",
            "https://github.com/o/r",
            "https://github.com/o/r/pull/7/files",
            "https://github.com/o/r/pull/7/checks",
            "https://github.com/o/r/pull/7#issuecomment-1",
            "https://github.com/o/r/pull/7?w=1",
        ] {
            opened.lock().unwrap().clear();
            let task = app.handle_chat_ui(Action::OpenDocumentFrom(
                target,
                Some(PathBuf::from("/repo/.chat")),
                url.into(),
            ));
            settle(&mut app, task).await;
            assert!(
                app.pull_requests_card(Path::new("/repo")).is_none(),
                "{url} must not open native review pane"
            );
            assert_eq!(*opened.lock().unwrap(), [Url::parse(url).unwrap()], "{url}");
        }

        // Closed repository (no open project in sidebar) falls back to external URL.
        opened.lock().unwrap().clear();
        app.sidebar_model.projects.clear();
        let url = "https://github.com/o/r/pull/7";
        let task = app.handle_chat_ui(Action::OpenDocumentFrom(
            target,
            Some(PathBuf::from("/repo/.chat")),
            url.into(),
        ));
        settle(&mut app, task).await;
        assert!(app.pull_requests_card(Path::new("/repo")).is_none());
        assert_eq!(*opened.lock().unwrap(), [Url::parse(url).unwrap()]);

        // Remote-device project falls back to external URL instead of refusing or opening locally.
        let (mut remote_app, remote_project, remote_target, remote_opened) =
            pull_request_link_app(&[7]);
        remote_app.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        remote_app
            .project_devices
            .assign(remote_project, super::super::device_keys::away());
        let task = remote_app.handle_chat_ui(Action::OpenSharedUrl(remote_target, url.into()));
        settle(&mut remote_app, task).await;
        assert!(remote_app.pull_requests_card(Path::new("/repo")).is_none());
        assert!(remote_app.status.is_none());
        assert_eq!(*remote_opened.lock().unwrap(), [Url::parse(url).unwrap()]);
    }

    #[tokio::test]
    async fn pull_request_hover_card_open_action_respects_open_target_setting() {
        let url = Url::parse("https://github.com/o/r/pull/7").unwrap();
        let repository = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
        let open_action = || {
            Message::PullRequestUi(super::super::pull_request_ui::Action::Open {
                repository: repository.clone(),
                number: 7,
                url: url.clone(),
                changes: false,
            })
        };

        let (mut app, _project, _target, opened) = pull_request_link_app(&[7]);
        app.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        drop(app.update(open_action()));
        let review_card = app
            .pull_requests_card(Path::new("/repo"))
            .expect("hover card open action opens native review pane under Review");
        match app.cards.get(&review_card) {
            Some(CardRuntime::PullRequests(pane)) => assert!(pane.review.is_on(7)),
            _ => panic!("expected pull request review pane"),
        }
        assert!(opened.lock().unwrap().is_empty());

        let (mut link_app, _project, _target, link_opened) = pull_request_link_app(&[7]);
        link_app.settings.pull_request_open_target = PullRequestOpenTarget::Link;
        let task = link_app.update(open_action());
        settle(&mut link_app, task).await;
        assert!(link_app.pull_requests_card(Path::new("/repo")).is_none());
        assert_eq!(*link_opened.lock().unwrap(), [url]);
    }
}
