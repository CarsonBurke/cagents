use cagents::{
    fs_safety::FileRevision,
    github::GitHubService,
    model::{CardId, EditorNavigation, ProjectId, RepositoryView, WorktreeId},
    process::ProcessExecutor,
    repository::{
        CancellationToken, CommitOutcome, CommitRequest, DiffBasis, Discarded, MutationFailure,
        MutationOutcome, Oid, OperationKind, PathSelection, PushOutcome, PushRequest, RepoPath,
        RepositoryError, RepositoryId, RepositoryService, RepositorySnapshot, SavedDiscard,
        StageRequest, UnstageRequest, editor_file::ReplaceRefusal,
    },
    settings::{self, AppSettings, AppTheme},
};
use cagents_source_control::{CommitAll, HistoryMutations, Index, commit_all, upstream};
use cagents_ui_kit::settings_widgets::{Setting, field as settings_field, group as settings_group};
use cagents_ui_kit::{
    design,
    editor::{Written, language::DocumentLanguage},
    editor_assistance::{
        self, AttachmentState, OpenDocument, RoutedEvent, RuntimeEventOutcome, RuntimeEventPolicy,
    },
    lsp::{LspDocumentId, LspEvent, LspManager, LspPosition},
    pull_request_review::{self, ReviewSource},
    repository_widget::{
        self, ClosingSave, CompletionTarget, HunkStaging, LspIntent, RepositoryAction,
        RepositoryFile, RepositoryRuntime, UnsavedText,
    },
    sidebar::{
        self, ActiveWorktreeKey, FileCommand, FileSearch, FolderListing, MutationKind,
        SidebarAction, SidebarFocus, SidebarMode, SidebarModel, SidebarProject, SidebarState,
        SidebarWorktree, SourceControlModel, WorktreePanel,
    },
    splitter::{self, Splitter},
    ui_controls::{self, Icon, icon_button, popover, toolbar_actions},
    workspace_widget,
};
use cosmic::app::ApplicationExt;
use cosmic::{
    Application, Core, Element,
    app::Task,
    iced::{self, Length, Subscription, keyboard, window},
    widget,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// The toolbar control that opens the notices.
const NOTICES_CONTROL_ID: &str = "ceditor.notices";
/// The notices popover's own close button, where the keyboard goes when the
/// command it was on goes away.
const NOTICES_CLOSE_ID: &str = "ceditor.notices.close";
/// Why a preference can't be saved, or settings reset, while the settings
/// file that failed to load stays unwritten.
const SETTINGS_UNWRITABLE: &str =
    "The settings file couldn't be read, so preferences can't be saved until it is repaired.";

mod checkout;
mod file_operations;
use file_operations::FileOperationDialog;
#[cfg(test)]
use file_operations::{FileOperationKind, file_operation_destination, new_entry_destination};
mod chrome;
mod language;
mod launched;
mod navigation;
mod tabs;
use navigation::{Direction, History};
mod notification_ui;
mod operation_recovery_ui;
mod quick_open;
use quick_open::{LineTarget, Palette};

#[derive(Clone)]
pub struct Flags {
    pub notification_window: Option<String>,
    /// What the command line named, opened after the saved tabs.
    pub targets: Vec<crate::launch::Target>,
    /// Whether something waits for what the command line named, so the
    /// window closes with its last tab.
    pub closes_with_tabs: bool,
    pub settings_path: PathBuf,
    /// Whether this editor reopens and saves the saved tabs, which only one
    /// editor at a time does.
    pub owns_session: bool,
    /// What later launches hand over; see [`crate::launch`].
    pub launch_requests: Option<async_channel::Receiver<crate::launch::Handoff>>,
    /// Why this editor runs apart from the one that keeps the saved tabs.
    pub launch_notice: Option<String>,
    /// Keeps worktree cleanup away from the folders of these paths, before
    /// any of them opens.
    pub protect_folders: fn(&[PathBuf]) -> std::io::Result<()>,
    /// The size, in logical pixels, and maximized state main opened the
    /// window with; see [`opening_window`].
    pub window: (iced::Size, bool),
}

#[derive(Debug, Clone)]
pub struct Opened {
    root: PathBuf,
    file: Option<PathBuf>,
    snapshot: Option<Arc<RepositorySnapshot>>,
    /// The language the reader already chose for `file`, in an earlier
    /// session or before saving an untitled note as it.
    language: Option<DocumentLanguage>,
    /// Symlink entries (with canonical parent directories) traversed while
    /// resolving the path this tab was opened from.
    symlinks: Vec<PathBuf>,
}

/// A resolved in-tab file open: its canonical target path and any symlink
/// entries traversed to reach it.
#[derive(Debug, Clone)]
pub struct ResolvedFile {
    pub canonical: PathBuf,
    pub symlinks: Vec<PathBuf>,
}

/// Completed sidebar file operation result, including any post-rename symlink
/// resolutions computed off the UI thread alongside the rename.
#[derive(Debug, Clone)]
pub struct FileOperationOutcome {
    pub destination: PathBuf,
    pub resolved_links: HashMap<PathBuf, (Option<PathBuf>, Vec<PathBuf>)>,
}

impl FileOperationOutcome {
    pub fn new(destination: PathBuf) -> Self {
        Self {
            destination,
            resolved_links: HashMap::new(),
        }
    }
}

#[cfg(test)]
impl From<PathBuf> for ResolvedFile {
    fn from(canonical: PathBuf) -> Self {
        Self {
            canonical,
            symlinks: Vec::new(),
        }
    }
}

#[cfg(test)]
impl From<&str> for ResolvedFile {
    fn from(canonical: &str) -> Self {
        Self::from(PathBuf::from(canonical))
    }
}

/// Walks `path` in POSIX component order and returns every symbolic link
/// entry traversed (each with its canonical parent directory), deduplicated
/// in traversal order.
pub(super) fn traversed_symlinks(path: &Path) -> Vec<PathBuf> {
    use std::{collections::VecDeque, ffi::OsString, path::Component};

    enum Step {
        Prefix(OsString),
        Root,
        Parent,
        Normal(OsString),
    }

    let push_front = |queue: &mut VecDeque<Step>, target: &Path| {
        for component in target.components().rev() {
            let step = match component {
                Component::Prefix(prefix) => Step::Prefix(prefix.as_os_str().to_os_string()),
                Component::RootDir => Step::Root,
                Component::CurDir => continue,
                Component::ParentDir => Step::Parent,
                Component::Normal(name) => Step::Normal(name.to_os_string()),
            };
            queue.push_front(step);
        }
    };

    let start = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        return Vec::new();
    };

    let mut queue = VecDeque::new();
    push_front(&mut queue, &start);
    let mut current = PathBuf::new();
    let mut symlinks = Vec::new();
    let mut hops = 0usize;

    while let Some(step) = queue.pop_front() {
        match step {
            Step::Prefix(prefix) => current.push(prefix),
            Step::Root => current.push(std::path::MAIN_SEPARATOR_STR),
            Step::Parent => {
                current.pop();
            }
            Step::Normal(name) => {
                let candidate = current.join(&name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        hops += 1;
                        if hops > 64 {
                            break;
                        }
                        if !symlinks.contains(&candidate) {
                            symlinks.push(candidate.clone());
                        }
                        let Ok(target) = std::fs::read_link(&candidate) else {
                            break;
                        };
                        if target.is_absolute() {
                            current = PathBuf::new();
                        }
                        push_front(&mut queue, &target);
                    }
                    Ok(_) => current = candidate,
                    Err(_) => break,
                }
            }
        }
    }
    symlinks
}

/// Shares worktree snapshots while opening one batch in durable order.
struct OpenBatch<E> {
    git: RepositoryService<E>,
    snapshots: HashMap<PathBuf, Arc<RepositorySnapshot>>,
}

impl<E: ProcessExecutor> OpenBatch<E> {
    fn new(git: RepositoryService<E>) -> Self {
        Self {
            git,
            snapshots: HashMap::new(),
        }
    }

    fn resolve(&mut self, path: PathBuf) -> Result<Opened, String> {
        let original = path.clone();
        let path = path
            .canonicalize()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let symlinks = traversed_symlinks(&original);
        let is_directory = path.is_dir();
        let directory = if is_directory {
            path.clone()
        } else {
            if !path.is_file() {
                return Err(format!("{} is not a regular file", path.display()));
            }
            std::fs::File::open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            path.parent()
                .ok_or("File has no parent directory")?
                .to_path_buf()
        };
        let token = CancellationToken::default();
        // A repository can appear between tabs, even for the same directory.
        // One that can't be found or read still permits editing an ordinary
        // directory.
        let repository = if is_directory {
            self.git.discover_worktree_root(&directory, &token)
        } else {
            self.git.discover_file_worktree_root(&directory, &token)
        }
        .ok()
        .flatten()
        .and_then(|root| {
            let snapshot = self.snapshot(&root, &token)?;
            Some((root, snapshot))
        });
        let (root, snapshot) = match repository {
            Some((root, snapshot)) => (root, Some(snapshot)),
            None => (directory, None),
        };
        let file = (!is_directory)
            .then(|| path.strip_prefix(&root).map(Path::to_path_buf))
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(Opened {
            root,
            file,
            snapshot,
            language: None,
            symlinks,
        })
    }

    /// The repository at `root`, or `None` when Git can't read it.
    fn snapshot(
        &mut self,
        root: &Path,
        token: &CancellationToken,
    ) -> Option<Arc<RepositorySnapshot>> {
        if let Some(snapshot) = self.snapshots.get(root) {
            return Some(Arc::clone(snapshot));
        }
        match self.git.snapshot(root, token) {
            Ok(snapshot) => {
                let snapshot = Arc::new(snapshot);
                self.snapshots
                    .insert(root.to_path_buf(), Arc::clone(&snapshot));
                Some(snapshot)
            }
            Err(error) => {
                tracing::warn!(root = %root.display(), %error, "opening a folder without its repository");
                None
            }
        }
    }

    fn restore(&mut self, paths: Vec<crate::preferences::StartupPath>) -> Vec<RestoredTab> {
        paths
            .into_iter()
            .map(|start| RestoredTab {
                focus: start.focus,
                view: start.view,
                opened: self.resolve(start.path).map(|opened| Opened {
                    language: start.language,
                    ..opened
                }),
            })
            .collect()
    }
}

/// Adds a line to the window's notices, keeping the ones not yet read. One
/// already waiting to be read isn't repeated.
fn add_notice(notices: &mut Option<String>, added: String) {
    *notices = Some(match notices.take() {
        Some(previous) if format!("\n{previous}\n").contains(&format!("\n{added}\n")) => previous,
        Some(previous) => format!("{previous}\n{added}"),
        None => added,
    });
}

/// What can say that its own notice no longer holds. Each has one notice at a
/// time, which only it replaces or takes back.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum NoticeSource {
    /// Reading the repository at this worktree.
    Repository(PathBuf),
    /// Git actions in this worktree.
    Git(PathBuf),
    /// The review alert being opened.
    RequestedReview,
    /// The connection review alerts arrive over.
    ReviewWatch,
    /// Passing on the review requests this window found.
    ReviewReport,
    /// The shortcut being typed in Settings.
    Shortcut,
    /// Copying an image: that it worked, or why not.
    ImageCopy,
    /// Showing a file in the file manager: that it worked, or why not.
    FileReveal,
    /// Why Save as asks for a place again.
    SaveAs,
    /// Why the definition or references asked for can't be looked up.
    LanguageServer,
}

struct SourcedNotice {
    text: String,
    /// Kept once dismissed, so a condition that lasts isn't told again.
    dismissed: bool,
}

/// A saved tab, reopened at startup.
#[derive(Debug, Clone)]
pub struct RestoredTab {
    focus: bool,
    /// Where its file was left.
    view: Option<crate::preferences::TabView>,
    opened: Result<Opened, String>,
}

/// The window's size the first time ceditor opens, and the smallest it can
/// be made.
pub const DEFAULT_WINDOW_SIZE: iced::Size = iced::Size::new(1280.0, 860.0);
pub const MINIMUM_WINDOW_SIZE: iced::Size = iced::Size::new(720.0, 480.0);

/// The size and maximized state the window opens with: as it was left, or
/// the default.
pub fn opening_window(geometry: Option<crate::preferences::WindowGeometry>) -> (iced::Size, bool) {
    geometry
        .and_then(|geometry| {
            let (width, height) =
                geometry.size((MINIMUM_WINDOW_SIZE.width, MINIMUM_WINDOW_SIZE.height))?;
            Some((iced::Size::new(width, height), geometry.maximized))
        })
        .unwrap_or((DEFAULT_WINDOW_SIZE, false))
}

/// An untitled note or a file whose Save as chooser is open.
struct PendingSaveAs {
    /// The file whose text is saved as another, or `None` for a note or a
    /// deleted file, which moves there instead.
    original: Option<PathBuf>,
    /// The note's scratch file, which identifies it: its tab can move on to
    /// another note while the chooser is up.
    scratch: Option<PathBuf>,
    /// The note's text when the chooser opened. The chooser does not block
    /// editing, so a note still open in its tab is saved from the live buffer;
    /// this stands in only once the tab has closed it.
    text: String,
    /// The note's chosen language when the chooser opened, standing in the
    /// same way.
    language: Option<DocumentLanguage>,
    /// Whether the close prompt asked for it: once saved, the note closes.
    close: bool,
    /// The version of the chosen file that was there when the reader agreed in
    /// the chooser to replace it.
    replaces: Option<FileRevision>,
}

/// A note or a file saved as another file, on its way to opening there.
#[derive(Debug, Clone)]
pub struct SavedNote {
    /// The file whose text this is; see [`PendingSaveAs::original`].
    original: Option<PathBuf>,
    /// The tab that showed the note, which the file takes over in place.
    card: CardId,
    selection_epoch: u64,
    /// The note's scratch file; see [`PendingSaveAs::scratch`].
    scratch: Option<PathBuf>,
    path: PathBuf,
    /// What was written to `path`.
    text: String,
    /// Where the caret, scroll, preview, and Find bar stood when saved.
    view: crate::preferences::TabView,
    /// How many times opening waited for a write of the note to finish.
    waits: u8,
    /// Whether the disk didn't confirm the file.
    unconfirmed: bool,
}

/// A file saved as another, whose edits go once the copy is on screen.
struct SavedCopy {
    original: CardId,
    /// The file `original` showed when it was saved.
    file: PathBuf,
    copy: CardId,
    path: PathBuf,
}

impl SavedNote {
    /// Brings the file up to `text`, unless something else has written it
    /// since the note was saved there. Answers as [`replace_version`] does.
    ///
    /// [`replace_version`]: cagents_ui_kit::editor::replace_version
    fn write_since(&self, text: &str) -> Result<Written, ReplaceRefusal> {
        // Taken first, so that a write after the read makes it another version.
        let version = file_version(&self.path).ok_or(ReplaceRefusal::Changed)?;
        let on_disk = std::fs::read(&self.path).map_err(|error| error.to_string())?;
        if on_disk != self.text.as_bytes() {
            return Err(ReplaceRefusal::Changed);
        }
        cagents_ui_kit::editor::replace_version(&self.path, version, text)
    }
}

#[derive(Clone, Copy)]
enum OpenOrigin {
    /// A tab's first file, opened where the reader left it when known.
    Initial(Option<EditorNavigation>),
    Visit,
    History(Direction, u64),
}

struct PendingFile {
    origin: OpenOrigin,
    path: PathBuf,
    request: u64,
    canonical: Option<PathBuf>,
    /// Symlink entries traversed from `path` (or the initial open path) to
    /// `canonical`, each with its canonical parent directory.
    symlinks: Vec<PathBuf>,
    /// Where to put the caret once the file opens, as `path:line` names it.
    line: Option<LineTarget>,
    /// The Changes group to open `path` from, as its working diff, rather
    /// than as the file.
    change: Option<cagents::repository::ChangeArea>,
    /// Whether the open waits on the save that leaving the current file
    /// started; it is dropped if that save fails.
    awaits_save: bool,
    /// Whether opening this file moves keyboard focus into the editor surface.
    /// False for sidebar-driven reopens (renaming the open file, or creating a
    /// new file from the sidebar) so focus stays on the sidebar row.
    focus_editor: bool,
}

struct Tab {
    id: CardId,
    title: String,
    runtime: RepositoryRuntime,
    sidebar: SidebarModel,
    navigation: SidebarState,
    pending_file: Option<PendingFile>,
    pending_fragment: Option<String>,
    /// Restored Markdown preview scroll waiting until the file loads and the
    /// tab is shown (`Some(0.0)` restores Preview at the top).
    pending_preview_scroll: Option<f32>,
    /// Restored open Find bar query waiting until the file loads and the tab
    /// is shown.
    pending_find: Option<String>,
    owned_file: Option<PathBuf>,
    /// Symlink entries (with canonical parent directories) traversed when
    /// opening the file currently shown in this tab.
    opened_symlinks: Vec<PathBuf>,
    /// Symlink entries traversed when opening this tab's folder root directly.
    root_symlinks: Vec<PathBuf>,
    next_open: u64,
    files_loaded: bool,
    git: bool,
    /// Whether the tab holds an untitled note, decided when it opens: a
    /// saved note reopens as a tab of its own.
    note: bool,
    attachment: AttachmentState,
    lsp_error: Option<String>,
    /// The definitions or references listed under the editor.
    locations: Option<language::LocationList>,
    mutation: Option<MutationKind>,
    snapshot_loading: bool,
    snapshot_refresh_pending: bool,
    /// The problems panel has opened for this file, and stays open until
    /// the file closes, so diagnostics clearing and returning as the reader
    /// types, saves and reloads don't grow and shrink the editor above it.
    problems_shown: bool,
    /// The file the language server was last given, which a Reload that
    /// keeps its buffer gives it again.
    lsp_path: Option<PathBuf>,
    /// The canonical file path currently open in this tab's editable buffer,
    /// tracked independently of whether language-server assistance is enabled.
    open_buffer_path: Option<PathBuf>,
    /// Closing waits on the save started for it, and finishes when it lands.
    close_when_saved: bool,
    /// Back or Forward to this tab's folder waits on the save started for
    /// it: the step to take, and the selection it was asked for from, which
    /// any later choice of a file or tab supersedes.
    leaving_for_folder: Option<(Direction, u64)>,
    /// The reader chose to discard this tab's edits as the window closes.
    /// They go once every tab is settled, since cancelling a later question
    /// keeps the window.
    discard_on_exit: bool,
    /// The open file was deleted from the sidebar while it held unsaved
    /// edits: saving offers a new file rather than recreating it.
    deleted: bool,
    /// Unsaved edits of a file renamed from the sidebar, to put over it once
    /// it opens under its new name, which is the first field.
    carried_text: Option<(PathBuf, UnsavedText)>,
    /// Sidebar row to return keyboard focus to once an async tree refresh
    /// reflects a completed file operation.
    pending_sidebar_focus: Option<file_operations::PendingSidebarFocus>,
    /// File path whose next `FileLoaded` completion must not steal keyboard
    /// focus away from the sidebar row.
    suppress_editor_focus: Option<PathBuf>,
    /// The pull request review behind the sidebar's Pull requests panel. It
    /// lists the GitHub repository the worktree's remotes name and drives
    /// `runtime` through the files of whichever pull request is open.
    review: pull_request_review::State,
}

impl Tab {
    /// The file the tab shows, unless it was deleted from under its unsaved
    /// edits: that path names nothing now, or a new file of the same name.
    fn shown_file(&self) -> Option<&Path> {
        self.owned_file.as_deref().filter(|_| !self.deleted)
    }

    /// The absolute path of the file currently selected in `runtime`, which
    /// differs from [`Self::shown_file`] when opened through an in-worktree
    /// symlink.
    fn selected_absolute(&self) -> Option<PathBuf> {
        self.runtime
            .selected_path()
            .map(|path| self.runtime.descriptor.worktree.join(path))
    }

    /// Whether mutating `prefix` requires reopening this tab's runtime because
    /// it is currently mounted on a symlink path that passes through `prefix`,
    /// rather than directly on its surviving canonical target.
    fn reopens_for_path(&self, prefix: &Path) -> bool {
        let Some(canonical) = self.shown_file() else {
            return false;
        };
        if canonical.starts_with(prefix) {
            return false;
        }
        let Some(selected) = self.selected_absolute() else {
            return false;
        };
        selected != canonical
            && (selected.starts_with(prefix)
                || self
                    .opened_symlinks
                    .iter()
                    .any(|link| link.starts_with(prefix)))
    }

    /// Clears deferred preview/fragment/Find restoration when the tab navigates
    /// to another file, working change, or folder.
    fn clear_pending_view(&mut self) {
        self.pending_fragment = None;
        self.pending_preview_scroll = None;
        self.pending_find = None;
    }

    /// Applies any pending fragment, restored Markdown preview scroll, and
    /// restored Find bar once the tab's document is loaded and visible.
    fn apply_pending_view(&mut self, id: CardId) -> Task<Message> {
        if !self.runtime.has_editable_document() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        if let Some(fragment) = self.pending_fragment.take() {
            self.pending_preview_scroll = None;
            tasks.push(repository_task(
                self.runtime.preview_fragment(id, &fragment),
            ));
        } else if let Some(scroll) = self.pending_preview_scroll.take() {
            tasks.push(repository_task(self.runtime.preview_at(id, scroll)));
        }
        if let Some(query) = self.pending_find.take() {
            tasks.push(repository_task(self.runtime.restore_find(id, query)));
        }
        Task::batch(tasks)
    }

    #[cfg(test)]
    fn set_lsp_document(&mut self, document: Option<LspDocumentId>) {
        self.attachment.document = document;
        self.runtime.set_lsp_document(document);
    }
}

/// What the language server setting does, and where the servers are chosen.
fn language_servers_detail(settings: &Path) -> String {
    format!(
        "Shows errors, completions and hover help for languages whose server is installed. To choose the servers yourself, set language_servers in {}, then restart ceditor.",
        settings.display()
    )
}

/// The GitHub repository a worktree's remotes name, `origin` first, for the
/// review to list pull requests from.
fn review_source(root: &Path, snapshot: Option<&RepositorySnapshot>) -> Option<ReviewSource> {
    review_source_for_remotes(root, &snapshot?.remotes)
}

fn review_source_for_remotes(
    root: &Path,
    remotes: &[cagents::repository::RemoteRecord],
) -> Option<ReviewSource> {
    ReviewSource::from_remotes(root, remotes)
}

/// Files and folders a launch named, each with where to put the caret.
pub type Launched = Vec<(Option<LineTarget>, Result<Opened, String>)>;

#[derive(Debug, Clone)]
pub enum Message {
    MarkdownFencesReady,
    Checkout(checkout::Action),
    Choose(bool),
    Chosen(u64, Result<Option<PathBuf>, String>),
    Opened(u64, Result<Opened, String>),
    /// An open placed in the tab strip, beside the tab it came from or where
    /// a reopened tab was.
    OpenedAt(u64, tabs::Placement, Result<Opened, String>),
    ReopenClosedTab,
    /// The next tab in the strip, or with `true` the previous one.
    StepTab(bool),
    /// The tab at this place in the strip; past the end, the last.
    GoToTab(usize),
    DocumentOpened(u64, Option<String>, Result<Opened, String>),
    /// A document link has shown what it leads to, leaving this place.
    LinkFollowed(navigation::Location),
    /// The saved tabs, then what the command line named.
    SessionOpened(u64, Vec<RestoredTab>, Launched),
    /// A later launch handed its paths to this editor.
    LaunchRequested(crate::launch::Handoff),
    /// What launches named, resolved in order per launch, with where to put
    /// the caret. `Some(id)` identifies an in-flight external handoff; `None`
    /// is this window's own deferred command-line targets.
    LaunchOpened(u64, Vec<(Option<u64>, Launched)>),
    FileResolved(CardId, u64, Result<ResolvedFile, String>),
    Select(CardId),
    TabStrip(chrome::TabStripEvent),
    Navigate(Direction),
    ReorderTab {
        card: CardId,
        before: Option<CardId>,
    },
    CloseTab(CardId),
    CloseWindow,
    SaveClose,
    /// Closes the tab once its text is saved as another file.
    SaveCloseAs,
    /// As `SaveClose`, over a file its prompt showed to be newer.
    OverwriteClose,
    DiscardClose,
    ConfirmClose,
    CancelClose,
    Reaped,
    WindowFocused(window::Id, bool),
    /// A surface's logical size. On Wayland a popup, such as a text field's
    /// context menu, reports one too; only the main window's sizes the editor.
    /// A window's size, and whether it was resized rather than opened: the
    /// size it opens with comes from before the UI scale applies.
    WindowResized(window::Id, iced::Size, bool),
    /// Whether the window was maximized at the size it reported, which a
    /// resize asks after.
    WindowState(iced::Size, bool),
    /// A while after the view of a file or the window last changed: time to
    /// save the session, so a session that ends without closing the window
    /// still reopens close to where it was left.
    SessionSettled,
    /// The display the window opened on, in the window's units, if known.
    MonitorSize(Option<iced::Size>),
    RefreshVisible,
    /// The shell's light or dark mode changed, so a rendered document page no
    /// longer matches the surface it sits on.
    DocumentToneStale,
    Repository(RepositoryAction),
    ResolvedDiffBasis {
        card: CardId,
        basis: DiffBasis,
    },
    Sidebar(SidebarAction),
    /// One step of a tab's pull request review; see [`Tab::review`].
    PullRequestReview(CardId, pull_request_review::Action),
    ReviewRequests(pull_request_review::request_ui::monitor::Action),
    Notification(notification_ui::Action),
    StartupWindowOpened,
    Snapshot(CardId, Box<Result<RepositorySnapshot, String>>),
    Mutation(CardId, Result<MutationOutcome, String>),
    /// A Continue or Skip, with the draft it was submitted with.
    Stepped(CardId, String, Result<MutationOutcome, String>),
    /// A stage refused because conflicted paths in it still hold conflict
    /// markers, which the user is then asked about.
    StageNeedsConfirmation(CardId, Vec<PathSelection>, Vec<RepoPath>),
    Discarded(CardId, Vec<RepoPath>, Result<Discarded, String>),
    /// Undoing the discard this names finished.
    DiscardUndone(CardId, SavedDiscard, Result<Discarded, String>),
    /// The last commit's message, for a tab's draft that is to amend it.
    AmendedMessageRead(CardId, SidebarAction),
    Committed(CardId, String, Result<CommitOutcome, String>),
    Pushed(CardId, Result<PushOutcome, String>),
    FileNameChanged(String),
    SubmitFileOperation,
    CancelFileOperation,
    FileOperationFinished(Result<FileOperationOutcome, String>),
    Settings,
    SelectSettingsCategory(SettingsCategory),
    SettingsSearchChanged(String),
    ResetSettings,
    ShortcutChanged(EditorShortcut, String),
    /// Switches whether Tab moves focus out of the editor rather than
    /// indenting.
    ToggleTabFocus,
    FindInFile,
    ReplaceInFile,
    QuickOpen,
    GoToLine,
    QuickOpenQueryChanged(String),
    QuickOpenStep(cagents_ui_kit::interaction::ListStep),
    QuickOpenActivate,
    /// A row of the palette was chosen: the file it names, or the line
    /// typed when it names none.
    QuickOpenPick(Option<PathBuf>),
    CloseQuickOpen,
    /// Every file of the folder the palette opened over, walked for it.
    QuickOpenListed {
        generation: u64,
        result: Result<quick_open::Listing, String>,
    },
    AutoSave(bool),
    AutoClose(bool),
    WrapLines(bool),
    WrapProse(bool),
    LineHeightChanged(String),
    SyntaxTheme(cagents::settings::EditorSyntaxTheme),
    LanguageServerAssistance(bool),
    Theme(AppTheme),
    Scale(f32),
    SettingsSaved(Result<(), String>),
    /// How a write of the shortcuts went, by the capture it was of.
    ShortcutsSaved(u64, Result<(), String>),
    FileRevealed(Result<cagents_ui_kit::file_manager::RevealOutcome, String>),
    /// A tab's image encoded for Copy image, by the copy it was for.
    ImageEncoded(u64, Result<cagents_ui_kit::image_clipboard::Png, String>),
    /// The clipboard took that copy's image, or didn't.
    ImageWritten(u64, iced::runtime::clipboard::WriteResult),
    Lsp(u64, Option<LspEvent>),
    OperationRecovery(cagents_ui_kit::operation_recovery::Action),
    Complete,
    Hover,
    Jump(CardId, LspPosition),
    /// A row of the definition or references list was chosen.
    OpenLocation(CardId, cagents_ui_kit::lsp::LspLocation),
    /// The file a chosen location names was found, for the open it was.
    LocationResolved(CardId, u64, Result<language::ResolvedLocation, String>),
    /// Line previews read off the UI thread for an open locations list.
    LocationPreviews(CardId, u64, Vec<language::LoadedLocationPreview>),
    CloseLocations(CardId),
    Key(keyboard::Event, bool),
    ClipboardReadFailed,
    DismissClipboardRead,
    Notices,
    /// A press outside closed the notices, leaving the keyboard where it is.
    CloseNotices,
    /// Escape or Close closed the notices: focus goes back to `opener`.
    DismissNotices(widget::Id),
    Dismiss,
    ToggleSidebar,
    NewTab,
    /// The place chosen for a note, and the version of the file there, which
    /// the chooser asked about replacing.
    SavedAs(
        CardId,
        Result<Option<PathBuf>, String>,
        Option<FileRevision>,
    ),
    NoteSaved(Box<SavedNote>, Result<Opened, String>),
    Frame(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsCategory {
    General,
    Editing,
    Appearance,
    Keyboard,
    LanguageServers,
}

impl SettingsCategory {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Editing,
        Self::Appearance,
        Self::Keyboard,
        Self::LanguageServers,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Editing => "Editor",
            Self::Appearance => "Appearance",
            Self::Keyboard => "Keyboard",
            Self::LanguageServers => "Language servers",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorShortcut {
    NewTab,
    OpenFile,
    OpenFolder,
    SaveFile,
    SaveAs,
    CloseTab,
    FindInFile,
    ReplaceInFile,
    FilterFiles,
    QuickOpen,
    GoToLine,
    ToggleSidebar,
    Back,
    Forward,
    ReopenClosedTab,
    NextTab,
    PreviousTab,
    ReviewToggleViewed,
    ReviewNextFile,
    ReviewPreviousFile,
    ReviewNextUnviewed,
    ReviewNextChange,
    ReviewPreviousChange,
    ToggleTabFocus,
}
impl crate::preferences::EditorShortcuts {
    /// The chord bound to `action`, for a tooltip; `None` while unbound.
    fn chord(&self, action: EditorShortcut) -> Option<String> {
        let value = self.value(action).trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    /// What Tab does in the editor, the chord that switches it, and those
    /// that find and replace.
    fn tab_focus(&self, moves: bool) -> cagents_ui_kit::repository_widget::TabFocus<'_> {
        fn bound(chord: &str) -> Option<&str> {
            Some(chord.trim()).filter(|chord| !chord.is_empty())
        }
        cagents_ui_kit::repository_widget::TabFocus {
            moves,
            toggle: bound(&self.toggle_tab_focus),
            find: bound(&self.find_in_file),
            replace: bound(&self.replace_in_file),
        }
    }

    /// The chords the shared editor and review surfaces show for the
    /// commands this editor binds.
    fn chords(&self) -> cagents_ui_kit::shortcut_hints::EditorChords {
        cagents_ui_kit::shortcut_hints::EditorChords {
            save: self.chord(EditorShortcut::SaveFile),
            toggle_viewed: self.chord(EditorShortcut::ReviewToggleViewed),
            next_unviewed: self.chord(EditorShortcut::ReviewNextUnviewed),
            next_change: self.chord(EditorShortcut::ReviewNextChange),
            previous_change: self.chord(EditorShortcut::ReviewPreviousChange),
            // The editor has no changed-file stepping to bind.
            ..Default::default()
        }
    }

    fn set(&mut self, action: EditorShortcut, value: String) {
        match action {
            EditorShortcut::NewTab => self.new_tab = value,
            EditorShortcut::OpenFile => self.open_file = value,
            EditorShortcut::OpenFolder => self.open_folder = value,
            EditorShortcut::SaveFile => self.save_file = value,
            EditorShortcut::SaveAs => self.save_as = value,
            EditorShortcut::CloseTab => self.close_tab = value,
            EditorShortcut::FindInFile => self.find_in_file = value,
            EditorShortcut::ReplaceInFile => self.replace_in_file = value,
            EditorShortcut::FilterFiles => self.filter_files = value,
            EditorShortcut::QuickOpen => self.quick_open = value,
            EditorShortcut::GoToLine => self.go_to_line = value,
            EditorShortcut::ToggleSidebar => self.toggle_sidebar = value,
            EditorShortcut::Back => self.back = value,
            EditorShortcut::Forward => self.forward = value,
            EditorShortcut::ReopenClosedTab => self.reopen_closed_tab = value,
            EditorShortcut::NextTab => self.next_tab = value,
            EditorShortcut::PreviousTab => self.previous_tab = value,
            EditorShortcut::ReviewToggleViewed => self.review_toggle_viewed = value,
            EditorShortcut::ReviewNextFile => self.review_next_file = value,
            EditorShortcut::ReviewPreviousFile => self.review_previous_file = value,
            EditorShortcut::ReviewNextUnviewed => self.review_next_unviewed = value,
            EditorShortcut::ReviewNextChange => self.review_next_change = value,
            EditorShortcut::ReviewPreviousChange => self.review_previous_change = value,
            EditorShortcut::ToggleTabFocus => self.toggle_tab_focus = value,
        }
    }

    fn value(&self, action: EditorShortcut) -> &str {
        match action {
            EditorShortcut::NewTab => &self.new_tab,
            EditorShortcut::OpenFile => &self.open_file,
            EditorShortcut::OpenFolder => &self.open_folder,
            EditorShortcut::SaveFile => &self.save_file,
            EditorShortcut::SaveAs => &self.save_as,
            EditorShortcut::CloseTab => &self.close_tab,
            EditorShortcut::FindInFile => &self.find_in_file,
            EditorShortcut::ReplaceInFile => &self.replace_in_file,
            EditorShortcut::FilterFiles => &self.filter_files,
            EditorShortcut::QuickOpen => &self.quick_open,
            EditorShortcut::GoToLine => &self.go_to_line,
            EditorShortcut::ToggleSidebar => &self.toggle_sidebar,
            EditorShortcut::Back => &self.back,
            EditorShortcut::Forward => &self.forward,
            EditorShortcut::ReopenClosedTab => &self.reopen_closed_tab,
            EditorShortcut::NextTab => &self.next_tab,
            EditorShortcut::PreviousTab => &self.previous_tab,
            EditorShortcut::ReviewToggleViewed => &self.review_toggle_viewed,
            EditorShortcut::ReviewNextFile => &self.review_next_file,
            EditorShortcut::ReviewPreviousFile => &self.review_previous_file,
            EditorShortcut::ReviewNextUnviewed => &self.review_next_unviewed,
            EditorShortcut::ReviewNextChange => &self.review_next_change,
            EditorShortcut::ReviewPreviousChange => &self.review_previous_change,
            EditorShortcut::ToggleTabFocus => &self.toggle_tab_focus,
        }
    }

    fn validate(&self) -> Result<(), String> {
        let mut seen = Vec::new();
        for (value, unbindable) in [
            (&self.new_tab, false),
            (&self.open_file, false),
            (&self.open_folder, false),
            (&self.save_file, false),
            (&self.save_as, true),
            (&self.close_tab, false),
            (&self.find_in_file, false),
            (&self.replace_in_file, true),
            (&self.filter_files, false),
            (&self.quick_open, false),
            (&self.toggle_sidebar, false),
            (&self.go_to_line, true),
            (&self.back, true),
            (&self.forward, true),
            (&self.reopen_closed_tab, true),
            (&self.next_tab, true),
            (&self.previous_tab, true),
            (&self.review_toggle_viewed, true),
            (&self.review_next_file, true),
            (&self.review_previous_file, true),
            (&self.review_next_unviewed, true),
            (&self.review_next_change, true),
            (&self.review_previous_change, true),
            (&self.toggle_tab_focus, true),
        ] {
            // An optional action may stay unbound: its default is dropped when
            // an older table already used the chord for something else.
            if unbindable && value.trim().is_empty() {
                continue;
            }
            let binding = cagents::settings::parse_shortcut(value)
                .map_err(|error| format!("Invalid shortcut: {error}"))?;
            if binding.key == settings::ShortcutKey::Tab
                && binding.control
                && !binding.alt
                && !binding.logo
            {
                return Err("Ctrl+Tab and Ctrl+Shift+Tab are reserved for switching tabs.".into());
            }
            if seen.contains(&binding) {
                return Err("Shortcuts must not conflict.".into());
            }
            seen.push(binding);
        }
        Ok(())
    }
}
impl Editor {
    fn set_ui_scale(&mut self, scale: f32) {
        let ratio = self.settings.ui_scale / scale;
        self.window_size = iced::Size::new(
            self.window_size.width * ratio,
            self.window_size.height * ratio,
        );
        self.settings.ui_scale = scale;
    }
    fn select_tab(&mut self, id: CardId) -> Task<Message> {
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.activate(id);
        self.tab_mut(id)
            .map_or_else(Task::none, |tab| tab.apply_pending_view(id))
    }
    fn pressed_shortcut(&self, event: &keyboard::Event) -> Option<EditorShortcut> {
        // Preserve the editor's existing action order for unmodified/physical
        // matches before considering a shifted symbol for any action.
        for modified in [false, true] {
            if let Some(action) = [
                EditorShortcut::NewTab,
                EditorShortcut::OpenFile,
                EditorShortcut::OpenFolder,
                EditorShortcut::SaveFile,
                EditorShortcut::SaveAs,
                EditorShortcut::CloseTab,
                EditorShortcut::FindInFile,
                EditorShortcut::ReplaceInFile,
                EditorShortcut::FilterFiles,
                EditorShortcut::QuickOpen,
                EditorShortcut::GoToLine,
                EditorShortcut::ToggleSidebar,
                EditorShortcut::Back,
                EditorShortcut::Forward,
                EditorShortcut::ReopenClosedTab,
                EditorShortcut::NextTab,
                EditorShortcut::PreviousTab,
                EditorShortcut::ReviewToggleViewed,
                EditorShortcut::ReviewNextFile,
                EditorShortcut::ReviewPreviousFile,
                EditorShortcut::ReviewNextUnviewed,
                EditorShortcut::ReviewNextChange,
                EditorShortcut::ReviewPreviousChange,
                EditorShortcut::ToggleTabFocus,
            ]
            .into_iter()
            .find(|action| {
                cagents::settings::parse_shortcut(self.shortcuts.value(*action)).is_ok_and(
                    |binding| {
                        if modified {
                            workspace_widget::shortcut_event_matches(binding, event)
                        } else {
                            workspace_widget::shortcut_event_matches_unmodified(binding, event)
                        }
                    },
                )
            }) {
                return Some(action);
            }
        }
        None
    }

    /// `captured` says a widget, such as a text field, already took the key.
    fn handle_shortcut(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        if self.modal_open() {
            return None;
        }
        let pressed = self.pressed_shortcut(event);
        if pressed == Some(EditorShortcut::NewTab) {
            return Some(self.update(Message::NewTab));
        }
        if pressed == Some(EditorShortcut::OpenFile) {
            return Some(self.update(Message::Choose(false)));
        }
        if pressed == Some(EditorShortcut::OpenFolder) {
            return Some(self.update(Message::Choose(true)));
        }
        if pressed == Some(EditorShortcut::SaveFile) {
            return self.active.map(|card| {
                self.update(Message::Repository(RepositoryAction::Save {
                    card,
                    overwrite: false,
                }))
            });
        }
        if pressed == Some(EditorShortcut::SaveAs) {
            return self
                .active
                .map(|card| self.update(Message::Repository(RepositoryAction::SaveAs { card })));
        }
        if pressed == Some(EditorShortcut::CloseTab) {
            return self.active.map(|card| self.update(Message::CloseTab(card)));
        }
        if pressed == Some(EditorShortcut::FindInFile) {
            return self.active.map(|_| self.update(Message::FindInFile));
        }
        if pressed == Some(EditorShortcut::ReplaceInFile) {
            return self.active.map(|_| self.update(Message::ReplaceInFile));
        }
        if pressed == Some(EditorShortcut::FilterFiles) {
            return self.filter_files();
        }
        if pressed == Some(EditorShortcut::QuickOpen) {
            return Some(self.update(Message::QuickOpen));
        }
        if pressed == Some(EditorShortcut::GoToLine) {
            return Some(self.update(Message::GoToLine));
        }
        if pressed == Some(EditorShortcut::ToggleSidebar) {
            return Some(self.update(Message::ToggleSidebar));
        }
        if pressed == Some(EditorShortcut::Back) {
            return Some(self.update(Message::Navigate(Direction::Back)));
        }
        if pressed == Some(EditorShortcut::Forward) {
            return Some(self.update(Message::Navigate(Direction::Forward)));
        }
        if pressed == Some(EditorShortcut::ReopenClosedTab) {
            return Some(self.update(Message::ReopenClosedTab));
        }
        if pressed == Some(EditorShortcut::NextTab) {
            return Some(self.update(Message::StepTab(false)));
        }
        if pressed == Some(EditorShortcut::PreviousTab) {
            return Some(self.update(Message::StepTab(true)));
        }
        if pressed == Some(EditorShortcut::ToggleTabFocus) {
            return Some(self.update(Message::ToggleTabFocus));
        }
        for (shortcut, action) in [
            (
                EditorShortcut::ReviewToggleViewed,
                pull_request_review::Action::MarkViewedAndAdvance,
            ),
            (
                EditorShortcut::ReviewNextFile,
                pull_request_review::Action::NextFile,
            ),
            (
                EditorShortcut::ReviewPreviousFile,
                pull_request_review::Action::PreviousFile,
            ),
            (
                EditorShortcut::ReviewNextUnviewed,
                pull_request_review::Action::NextUnviewed,
            ),
            (
                EditorShortcut::ReviewNextChange,
                pull_request_review::Action::NextChange,
            ),
            (
                EditorShortcut::ReviewPreviousChange,
                pull_request_review::Action::PreviousChange,
            ),
        ] {
            if pressed == Some(shortcut) {
                // The chords mean something only with a review on screen;
                // otherwise they stay with the editor, where an arrow chord
                // may be a line move.
                let reviewing = self.sidebar_open
                    && self.sidebar_panel == WorktreePanel::PullRequests
                    && self
                        .active
                        .and_then(|card| self.tab(card))
                        .is_some_and(|tab| tab.git && tab.review.is_open());
                let card = self.active.filter(|_| reviewing)?;
                // Held down it would go on through files nobody has read.
                let forward = match shortcut {
                    EditorShortcut::ReviewNextChange => Some(true),
                    EditorShortcut::ReviewPreviousChange => Some(false),
                    _ => None,
                };
                if matches!(event, keyboard::Event::KeyPressed { repeat: true, .. })
                    && forward.is_some_and(|forward| {
                        self.tab(card)
                            .is_some_and(|tab| tab.review.goes_past_changes(&tab.runtime, forward))
                    })
                {
                    return Some(Task::none());
                }
                return Some(self.update(Message::PullRequestReview(card, action)));
            }
        }
        // Fixed chords, after the configurable ones so a binding wins. A text
        // field types Alt and a digit, so it keeps the digit; the code editor
        // leaves the chord uncaptured.
        if pressed.is_none()
            && !captured
            && let Some(index) = tabs::tab_digit(event)
        {
            return Some(self.update(Message::GoToTab(index)));
        }
        // Where other editors have a new file. Settings lists only the
        // shortcut that can be changed.
        if pressed.is_none()
            && cagents::settings::parse_shortcut("Ctrl+N").is_ok_and(|chord| {
                workspace_widget::shortcut_event_matches_unmodified(chord, event)
            })
        {
            return Some(self.update(Message::NewTab));
        }
        None
    }

    /// The Filter files shortcut. With the file list on screen it opens or
    /// closes the filter, as the list's own control does; otherwise it
    /// brings the list into view, on the Files panel of a shown sidebar,
    /// with the filter open and focused.
    fn filter_files(&mut self) -> Option<Task<Message>> {
        let tab = self.current()?;
        let key = tab.navigation.active_worktree().cloned()?;
        let git = tab.git;
        let on_files = !git || self.sidebar_panel == WorktreePanel::Files;
        let filter_open = tab.navigation.files_filter_open();
        if self.sidebar_open && on_files {
            return Some(self.update(Message::Sidebar(SidebarAction::ToggleFilesFilter { key })));
        }
        let mut tasks = Vec::new();
        if !self.sidebar_open {
            tasks.push(self.update(Message::ToggleSidebar));
        }
        // A tab without Git shows only Files, whatever the Git tabs show.
        if git {
            self.sidebar_panel = WorktreePanel::Files;
        }
        tasks.push(if filter_open {
            widget::text_input::focus(sidebar::files_filter_focus_id(&key)).map(cosmic::Action::App)
        } else {
            self.update(Message::Sidebar(SidebarAction::ToggleFilesFilter { key }))
        });
        Some(Task::batch(tasks))
    }
}

pub struct Editor {
    core: Core,
    tabs: Vec<Tab>,
    review_requests: pull_request_review::request_ui::monitor::Monitor,
    notifications: notification_ui::State,
    active: Option<CardId>,
    selection_epoch: u64,
    settings: AppSettings,
    shortcuts: crate::preferences::EditorShortcuts,
    shortcut_draft: crate::preferences::EditorShortcuts,
    settings_category: SettingsCategory,
    settings_search: String,
    line_height_draft: String,
    window_size: iced::Size,
    /// The window's logical size when not maximized, and whether it is: what
    /// the session reopens it with.
    window_normal_size: iced::Size,
    window_maximized: bool,
    /// Whether a [`Message::SessionSettled`] is on its way.
    session_settling: bool,
    /// The tab strip's scroll and width, and the window title.
    chrome: chrome::WindowChrome,
    history: History,
    tab_history: cagents_ui_kit::tab_history::TabHistory<CardId>,
    /// Tabs closed in this window, the latest last, for reopening.
    closed_tabs: tabs::ClosedTabs,
    /// What closing the last tab does to the window.
    last_tab: launched::LastTab,
    settings_reset_confirm: bool,
    settings_path: PathBuf,
    settings_open: bool,
    settings_writable: bool,
    quick_open: Option<Palette>,
    /// Tells a palette's folder walk from an earlier palette's.
    quick_open_generation: u64,
    notice: Option<String>,
    sourced_notices: BTreeMap<NoticeSource, SourcedNotice>,
    clipboard_read_failed: bool,
    /// The newest copy to the clipboard, so an image still being encoded
    /// doesn't replace what was copied after it.
    clipboard_copy: u64,
    notices_open: bool,
    /// Whether the notices list opened by itself to show an answer, so that
    /// closing it goes back to the text rather than to a control nobody pressed.
    notices_answer: bool,
    /// Whether the person has typed since they last asked for something that
    /// can fail, so that its answer doesn't take the keyboard from them.
    typed_since_asking: bool,
    file_dialog: Option<FileOperationDialog>,
    checkout_dialog: Option<checkout::Dialog>,
    checkout_journal: Option<checkout::Journal>,
    checkout_history: Vec<cagents::repository::WorktreeOperationReport>,
    checkout_history_open: bool,
    checkout_error: Option<String>,
    closing: Option<CardId>,
    close_confirmed: bool,
    /// Why saving the tab being closed somewhere else failed, for its prompt
    /// to say until the next try.
    close_save_error: Option<(CardId, String)>,
    saved_copies: Vec<SavedCopy>,
    exiting: bool,
    window_focused: bool,
    lsp: LspManager,
    language_server_assistance: bool,
    next_document: u64,
    next_location_generation: u64,
    location_edit_epoch: u64,
    path_edit_epochs: std::collections::BTreeMap<PathBuf, u64>,
    operation_recovery: cagents_ui_kit::operation_recovery::Shared,
    restoring_session: bool,
    saved_session: crate::preferences::Session,
    /// Whether this editor reopens and saves the saved tabs: it was opened
    /// to, as [`Flags::owns_session`] says, and could when it started.
    owns_session: bool,
    launch_requests: Option<async_channel::Receiver<crate::launch::Handoff>>,
    /// Identifiers for external handoffs whose targets are resolving off the
    /// event loop.
    next_launch_id: u64,
    /// External launches waiting for the saved tabs to finish reopening before
    /// resolving and placing their targets.
    deferred_handoffs: Vec<crate::launch::Handoff>,
    /// External launches currently resolving targets off the event loop,
    /// awaiting placement (`commit`) or close refusal (`decline`).
    in_flight_launches: HashMap<u64, crate::launch::Handoff>,
    /// What this window's own launch named while the saved tabs were reopening
    /// or a close was in progress, opened once ready.
    deferred_launches: Vec<crate::launch::Target>,
    /// Scratch files of the notes this editor started, which only an
    /// editor that doesn't keep the saved tabs needs: closing it removes
    /// them, and no other note, such as one the editor keeping the tabs
    /// has open.
    notes_created: HashSet<PathBuf>,
    sidebar_open: bool,
    /// Tab moves focus out of the editor rather than indenting, for this
    /// session, as the reader chose.
    tab_moves_focus: bool,
    pending_save_as: HashMap<CardId, PendingSaveAs>,
    /// Notes written to their new file, whose tabs have yet to open it, and
    /// whether the close prompt has since asked to close them instead.
    opening_saved_notes: HashMap<CardId, bool>,
    sidebar_transition: Option<SidebarTransition>,
    /// Tracks whether a desktop shell theme change has landed that open
    /// document pages were not rendered for yet.
    document_tone: cagents_ui_kit::theme::DocumentToneSync,
    sidebar_panel: WorktreePanel,
    /// Newest generation written per preference file. Storage work runs on the
    /// blocking pool, so two captures of the same file can finish out of
    /// order; the loser is dropped instead of resurrecting stale values.
    preference_lane: Arc<std::sync::Mutex<PreferenceLanes>>,
    preference_generation: u64,
    /// The newest capture of the shortcuts, the only one whose outcome is
    /// told: it carries every change the earlier ones did.
    shortcuts_generation: u64,
    /// How many times this editor has confirmed Reset all.
    settings_resets: u64,
    /// Hands external URLs to the desktop; tests record them instead.
    system_url_opener: cagents_ui_kit::file_manager::SystemUrlOpener,
}

/// One write-ordering lane per preference file ceditor owns.
#[derive(Clone, Copy)]
enum PreferenceFile {
    Settings,
    Assistance,
    Shortcuts,
    Session,
}

impl PreferenceFile {
    const COUNT: usize = 4;
}

struct PreferenceLanes {
    applied: [u64; PreferenceFile::COUNT],
    /// The settings this editor last wrote successfully, which a merged save
    /// compares against to find this editor's own changes.
    settings_base: AppSettings,
    /// How many Reset all actions a successful settings write has carried to
    /// disk.
    resets_written: u64,
    /// The shortcuts this editor last read or wrote successfully, for the
    /// same comparison.
    shortcuts_base: crate::preferences::EditorShortcuts,
    /// [`Self::resets_written`] for the shortcuts.
    shortcut_resets_written: u64,
}

impl PreferenceLanes {
    /// Claims `file`'s lane for `generation`, or reports that a newer capture
    /// of it already ran.
    fn claim(&mut self, file: PreferenceFile, generation: u64) -> bool {
        let applied = &mut self.applied[file as usize];
        if *applied >= generation {
            return false;
        }
        *applied = generation;
        true
    }

    /// Writes settings.toml unless a newer capture of it, from either kind of
    /// write that carries it, already ran.
    fn write_settings(
        &mut self,
        path: &Path,
        generation: u64,
        SettingsWrite { settings, resets }: SettingsWrite,
    ) -> Result<(), String> {
        if !self.claim(PreferenceFile::Settings, generation) {
            return Ok(());
        }
        if self.resets_written < resets {
            settings::save(path, &settings)
        } else {
            settings::save_merged(path, &self.settings_base, &settings)
        }
        .map_err(|error| error.to_string())?;
        self.resets_written = resets;
        self.settings_base = settings;
        Ok(())
    }

    /// Writes the shortcuts changed since the last write that succeeded, or
    /// all of them while a Reset all has yet to reach the file.
    fn write_shortcuts(
        &mut self,
        path: &Path,
        shortcuts: crate::preferences::EditorShortcuts,
        resets: u64,
    ) -> Result<(), String> {
        let base = (self.shortcut_resets_written >= resets).then_some(&self.shortcuts_base);
        crate::preferences::save_shortcuts(path, base, &shortcuts)?;
        self.shortcut_resets_written = resets;
        self.shortcuts_base = shortcuts;
        Ok(())
    }
}

/// One capture of settings.toml.
struct SettingsWrite {
    settings: AppSettings,
    /// The Reset all actions confirmed before this capture. Until a write
    /// carrying the newest one succeeds, settings writes replace the file
    /// whole: a newer capture supersedes the reset and carries its defaults,
    /// so merging it against the old base would undo the reset.
    resets: u64,
}

/// Captured on the event loop; all storage work runs on the blocking pool.
///
/// Settings writes merge only changes from this editor's last successful save
/// so another editor's preferences survive. Resets replace settings whole.
/// The settings writer takes a blocking `flock` shared with other editors and
/// fsyncs twice. None of that belongs on the thread driving the compositor frame.
enum PreferenceWrite {
    Settings(SettingsWrite),
    /// The assistance flag, with settings.toml, which the shared settings
    /// writer creates and validates the directory for. That part shares the
    /// settings lane, so an older capture cannot overwrite newer settings.
    Assistance {
        settings: SettingsWrite,
        enabled: bool,
    },
    Shortcuts {
        shortcuts: crate::preferences::EditorShortcuts,
        /// As [`SettingsWrite::resets`].
        resets: u64,
    },
    Session(crate::preferences::Session),
}

impl PreferenceWrite {
    const fn file(&self) -> PreferenceFile {
        match self {
            Self::Settings(_) => PreferenceFile::Settings,
            Self::Assistance { .. } => PreferenceFile::Assistance,
            Self::Shortcuts { .. } => PreferenceFile::Shortcuts,
            Self::Session(_) => PreferenceFile::Session,
        }
    }
}

struct PreferenceSave {
    path: PathBuf,
    generation: u64,
    lane: Arc<std::sync::Mutex<PreferenceLanes>>,
    write: PreferenceWrite,
}

impl PreferenceSave {
    fn run(self) -> Result<(), String> {
        let mut lanes = self
            .lane
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The lanes stay locked across the write so two captures of one file
        // land in capture order rather than blocking-pool completion order.
        // A settings write claims its lane itself, as an assistance write's
        // settings part does.
        let file = self.write.file();
        if !matches!(file, PreferenceFile::Settings) && !lanes.claim(file, self.generation) {
            return Ok(());
        }
        match self.write {
            PreferenceWrite::Settings(write) => {
                lanes.write_settings(&self.path, self.generation, write)
            }
            PreferenceWrite::Assistance { settings, enabled } => {
                lanes.write_settings(&self.path, self.generation, settings)?;
                crate::preferences::save_language_server_assistance(&self.path, enabled)
            }
            PreferenceWrite::Shortcuts { shortcuts, resets } => {
                lanes.write_shortcuts(&self.path, shortcuts, resets)
            }
            PreferenceWrite::Session(session) => {
                crate::preferences::save_session(&self.path, &session)
            }
        }
    }
}

const SIDEBAR_TRANSITION_DURATION: Duration = Duration::from_millis(160);

/// The logical size a surface reports: first as Opened, then as Resized,
/// and whether it was resized.
fn window_geometry(event: &window::Event) -> Option<(iced::Size, bool)> {
    match event {
        window::Event::Opened { size, .. } => Some((*size, false)),
        window::Event::Resized(size) => Some((*size, true)),
        _ => None,
    }
}

/// How long the session waits after a caret, scroll, preview or window
/// change before it is saved, so a burst of them is one write.
const SESSION_SETTLE: Duration = Duration::from_millis(1500);

/// Hands one captured preference write to the blocking pool and reports the
/// outcome on a later frame.
fn preference_task(save: PreferenceSave) -> Task<Message> {
    let file = save.write.file();
    let generation = save.generation;
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || save.run())
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        match file {
            PreferenceFile::Shortcuts => Message::ShortcutsSaved(generation, result),
            _ => Message::SettingsSaved(result),
        }
    })
}

#[derive(Debug, Clone, Copy)]
struct SidebarTransition {
    started_at: Instant,
    from: f32,
    to: f32,
}

impl SidebarTransition {
    fn duration(self) -> Duration {
        SIDEBAR_TRANSITION_DURATION.mul_f32((self.to - self.from).abs())
    }

    fn progress(self, now: Instant) -> f32 {
        let duration = self.duration();
        if duration.is_zero() {
            return self.to;
        }
        let elapsed = now.saturating_duration_since(self.started_at);
        let linear = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
        cosmic::anim::slerp(self.from, self.to, linear)
    }

    fn is_complete(self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) >= self.duration()
    }
}

fn repository_task(task: iced::Task<RepositoryAction>) -> Task<Message> {
    task.map(Message::Repository).map(cosmic::Action::App)
}

/// Whether a repository action is allowed to land while a modal is up.
///
/// Async completions and timers are shared in
/// [`RepositoryAction::allowed_while_modal`]; standalone `ceditor` also
/// dispatches `Save` (from its save-before-close prompt) and `Reload` (for
/// tabs refreshed after a discard) while a modal can still be open.
fn repository_action_allowed_while_modal(action: &RepositoryAction) -> bool {
    action.allowed_while_modal()
        || matches!(
            action,
            RepositoryAction::Save { .. } | RepositoryAction::Reload { .. }
        )
}

use cagents_ui_kit::editor_assistance::language_server_failure;

fn chosen_path(
    response: Result<
        cosmic::dialog::file_chooser::open::FileResponse,
        cosmic::dialog::file_chooser::Error,
    >,
) -> Result<Option<PathBuf>, String> {
    match response {
        Ok(response) => response
            .url()
            .to_file_path()
            .map(Some)
            .map_err(|()| "Only local files are supported".into()),
        Err(cosmic::dialog::file_chooser::Error::Cancelled) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn chosen_save_path(
    response: Result<
        cosmic::dialog::file_chooser::save::Response,
        cosmic::dialog::file_chooser::Error,
    >,
) -> Result<Option<PathBuf>, String> {
    match response {
        Ok(response) => response
            .url()
            .map(|url| url.to_file_path())
            .transpose()
            .map_err(|()| "Only local files are supported".into()),
        Err(cosmic::dialog::file_chooser::Error::Cancelled) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn untitled_directory(settings_path: &Path) -> Option<PathBuf> {
    let parent = settings_path.parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    Some(parent.join("untitled"))
}

/// The sidebar's row for the tab's checkout: the branch its snapshot read,
/// so the header names it and offers to copy it. Only a detached `HEAD` is
/// called detached; a folder without a snapshot has no branch, and its
/// header names the folder instead of this row.
fn checkout_row(
    id: WorktreeId,
    root: PathBuf,
    snapshot: Option<&RepositorySnapshot>,
) -> SidebarWorktree {
    let Some(status) = snapshot.map(|snapshot| &snapshot.status) else {
        return SidebarWorktree::from_durable(id, root, None);
    };
    SidebarWorktree::new(
        id,
        root,
        status.branch().map(str::to_owned),
        matches!(status.head, cagents::repository::HeadState::Detached { .. }),
        false,
        None,
        None,
        None,
    )
}

/// What the folder that keeps untitled notes is called in the sidebar; its
/// directory name is where ceditor stores them, not a name anyone gave it.
const UNTITLED_FOLDER_TITLE: &str = "Untitled notes";

fn untitled_title(source: SourceControlModel, untitled: bool) -> SourceControlModel {
    if untitled {
        source.with_folder_title(UNTITLED_FOLDER_TITLE)
    } else {
        source
    }
}

/// The name a note kept by an earlier version as `Untitled-N` now has. A
/// note's file name is what its tab and its row in the sidebar both show.
fn legacy_untitled_name(file_name: &str) -> Option<String> {
    let index = file_name.strip_prefix("Untitled-")?;
    (!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| format!("Untitled {index}"))
}

/// Renames notes an earlier version kept as `Untitled-N` to `Untitled N`,
/// and points the saved session's `paths` at their new names. A name that
/// is already taken leaves its note where it is.
fn migrate_untitled_names(directory: &Path, paths: &mut [PathBuf]) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(renamed) = entry.file_name().to_str().and_then(legacy_untitled_name) else {
            continue;
        };
        let from = entry.path();
        let to = directory.join(renamed);
        // A hard link refuses an existing name, so no note is replaced. One
        // that is already this note was linked by a start that stopped
        // before it removed the old name.
        if let Err(error) = std::fs::hard_link(&from, &to) {
            use std::os::unix::fs::MetadataExt;
            let same = |left: &Path, right: &Path| {
                matches!(
                    (std::fs::symlink_metadata(left), std::fs::symlink_metadata(right)),
                    (Ok(left), Ok(right)) if left.dev() == right.dev() && left.ino() == right.ino()
                )
            };
            if error.kind() == std::io::ErrorKind::AlreadyExists && same(&from, &to) {
                let _ = std::fs::remove_file(&from);
            }
            continue;
        }
        if std::fs::remove_file(&from).is_err() {
            let _ = std::fs::remove_file(&to);
        }
    }
    // Also after an earlier start renamed the notes but exited before it
    // saved the session that names them.
    for path in paths.iter_mut() {
        let renamed = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(legacy_untitled_name)
            .filter(|_| {
                path.parent()
                    .is_some_and(|parent| paths_equal(parent, directory))
            })
            .map(|name| directory.join(name));
        if let Some(renamed) = renamed
            && !path.exists()
            && renamed.exists()
        {
            *path = renamed;
        }
    }
}

fn allocate_untitled_path(directory: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    for index in 1..10_000 {
        let name = if index == 1 {
            "Untitled".to_owned()
        } else {
            format!("Untitled {index}")
        };
        let path = directory.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                file.sync_all().map_err(|error| error.to_string())?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("Too many untitled notes are already open.".into())
}

/// The name Save As suggests for a note called `name`: with the extension of
/// the language it reads as, so the saved file opens as the same kind of
/// document here and elsewhere.
fn suggested_note_name(
    name: String,
    chosen: Option<DocumentLanguage>,
    reads_as_markdown: bool,
) -> String {
    if Path::new(&name).extension().is_some() {
        return name;
    }
    let markdown = chosen.map_or(reads_as_markdown, DocumentLanguage::is_markdown);
    format!("{name}.{}", if markdown { "md" } else { "txt" })
}

/// The version of the file at `path`, if there is one.
fn file_version(path: &Path) -> Option<FileRevision> {
    std::fs::metadata(path)
        .ok()
        .map(|metadata| FileRevision::from_metadata(&metadata))
}

/// What to say of a save to `path` that went through and left another version
/// beside the file, as `kept` tells. A link's file is elsewhere than the link.
fn kept_version_notice(path: &Path, kept: &str) -> String {
    let file = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    format!("Saved {}, but {kept}.", file.display())
}

#[cfg(test)]
std::thread_local! {
    /// Has the disk not confirm this thread's next new file.
    static NEXT_FILE_UNCONFIRMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Writes `text` to a file made at `path`. Answers whether it did, or something
/// is there already.
fn create_new_file(path: &Path, text: &str) -> Result<Option<Written>, String> {
    let parent = path.parent().ok_or("File has no parent directory")?;
    let _protection =
        cagents::worktree_cleanup::protect(parent).map_err(|error| error.to_string())?;
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        file => file.map_err(|error| error.to_string())?,
    };
    if let Err(error) =
        std::io::Write::write_all(&mut file, text.as_bytes()).and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error.to_string());
    }
    let synced = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
    #[cfg(test)]
    let synced = if NEXT_FILE_UNCONFIRMED.take() {
        Err(std::io::Error::other("the disk is gone"))
    } else {
        synced
    };
    if let Err(error) = &synced {
        tracing::warn!(path = %path.display(), %error, "the disk did not confirm a new file");
    }
    Ok(Some(Written {
        kept: None,
        unconfirmed: synced.is_err(),
    }))
}

/// The Pull requests panel body: the open pull requests of the reviewed
/// repository, or the review of the chosen one.
fn review_panel<'a>(
    review: &'a pull_request_review::State,
    modal_open: bool,
    room: cagents_ui_kit::repository_widget::CommentRoom,
    chords: &cagents_ui_kit::shortcut_hints::EditorChords,
) -> Element<'a, pull_request_review::Action> {
    if !review.is_open() {
        return review.browser(modal_open);
    }
    let rows = vec![
        review.header(modal_open, false),
        design::horizontal_rule(),
        review.summary(modal_open),
        review.notice(modal_open),
        review.file_list(modal_open, room, chords),
    ];
    widget::column::with_children(rows)
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn shortcut_setting<'a>(
    title: &'static str,
    detail: &'static str,
    action: EditorShortcut,
    value: &'a str,
) -> Setting<'a, Message> {
    settings_field(
        title,
        detail,
        widget::text_input(title, value)
            .on_input(move |value| Message::ShortcutChanged(action, value))
            .width(Length::Fixed(200.0))
            .into(),
    )
}

fn dialog_surface<'a>(
    content: impl Into<Element<'a, Message>>,
    max_width: f32,
) -> Element<'a, Message> {
    cagents_ui_kit::interaction::opaque(
        widget::container(content)
            .class(cosmic::theme::Container::Dialog(false))
            .padding(16)
            .width(Length::Fill)
            .max_width(max_width)
            .max_height(720),
    )
}

fn connected_dialog_surface<'a>(
    content: impl Into<Element<'a, Message>>,
    max_width: f32,
) -> Element<'a, Message> {
    cagents_ui_kit::interaction::opaque(
        widget::container(content)
            .class(cosmic::theme::Container::Dialog(false))
            .width(Length::Fill)
            .max_width(max_width),
    )
}

fn dialog_overlay(surface: Element<'_, Message>, dismiss: Message) -> Element<'_, Message> {
    let centered = widget::container(surface)
        .center(Length::Fill)
        .padding(16)
        .width(Length::Fill)
        .height(Length::Fill);
    cagents_ui_kit::interaction::notes_input(overlay_over_backdrop(centered.into(), dismiss))
}

/// A dialog held a fixed distance below the top of the window, for a
/// palette whose height follows what is typed into it.
fn palette_overlay(surface: Element<'_, Message>, dismiss: Message) -> Element<'_, Message> {
    let placed = widget::container(surface)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Top)
        .padding(iced::Padding::from([16, 16]).top(72))
        .width(Length::Fill)
        .height(Length::Fill);
    overlay_over_backdrop(placed.into(), dismiss)
}

fn overlay_over_backdrop(placed: Element<'_, Message>, dismiss: Message) -> Element<'_, Message> {
    let background = widget::container(iced::widget::Space::new())
        .class(cosmic::theme::Container::custom(|_| {
            iced::widget::container::Style {
                background: Some(iced::Background::Color(iced::Color::from_rgba(
                    0.0, 0.0, 0.0, 0.48,
                ))),
                ..Default::default()
            }
        }))
        .width(Length::Fill)
        .height(Length::Fill);
    let backdrop =
        cagents_ui_kit::interaction::opaque(widget::mouse_area(background).on_press(dismiss));
    cagents_ui_kit::interaction::layer(backdrop, placed)
}

/// Git for something that changes a checkout, whose hooks and filters find
/// what a terminal's do. May wait for the shell, so not on the thread that draws.
fn changing_git() -> RepositoryService {
    cagents::account::probe::ask_shell();
    RepositoryService::system("git")
}

mod actions;
mod application;

impl Editor {
    fn settings_dialog(&self, size: iced::Size) -> Element<'_, Message> {
        let categories: Vec<_> = if self.settings_search.trim().is_empty() {
            vec![self.settings_category]
        } else {
            SettingsCategory::ALL.to_vec()
        };
        let mut results = Vec::new();
        for category in categories {
            let controls = match category {
                SettingsCategory::General => vec![settings_group(
                    "General",
                    "",
                    vec![
                        settings_field(
                            "Settings file",
                            "Settings in cagents stay as they are.",
                            design::body(self.settings_path.to_string_lossy()).into(),
                        )
                        .stacked(),
                        settings_field(
                            "Reset all settings",
                            "Shortcuts too. Open files and tabs stay.",
                            ui_controls::button::destructive("Reset all settings")
                                .instead("Confirm reset all settings", self.settings_reset_confirm)
                                .on_press_maybe(
                                    self.settings_writable.then_some(Message::ResetSettings),
                                )
                                .disabled_reason(SETTINGS_UNWRITABLE)
                                .into(),
                        ),
                    ],
                )],
                SettingsCategory::Editing => {
                    let mut controls = cagents_ui_kit::settings_widgets::editor_options(
                        self.settings.editor_auto_save,
                        self.settings.editor_wrap(),
                        self.settings.editor_syntax_theme,
                        Message::AutoSave,
                        self.settings.editor_auto_close,
                        Message::AutoClose,
                        Message::WrapLines,
                        Message::WrapProse,
                        Message::SyntaxTheme,
                    );
                    controls.push(settings_field(
                        "Line height",
                        "From 1.0 to 2.0.",
                        widget::text_input("Line height", &self.line_height_draft)
                            .on_input(Message::LineHeightChanged)
                            .width(Length::Fixed(96.0))
                            .into(),
                    ));
                    vec![settings_group("Editor", "", controls)]
                }
                SettingsCategory::Appearance => vec![settings_group(
                    "Appearance",
                    "",
                    vec![
                        settings_field(
                            "Theme",
                            "",
                            widget::dropdown(
                                AppTheme::ALL
                                    .iter()
                                    .map(|theme| theme.label().to_owned())
                                    .collect::<Vec<_>>(),
                                AppTheme::ALL
                                    .iter()
                                    .position(|theme| *theme == self.settings.app_theme),
                                |index| Message::Theme(AppTheme::ALL[index]),
                            )
                            .into(),
                        ),
                        settings_field(
                            "Interface size",
                            "",
                            widget::row::with_children(vec![
                                icon_button(Icon::Minus, "Decrease scale")
                                    .on_press_maybe((self.settings.ui_scale > 0.75).then_some(
                                        Message::Scale((self.settings.ui_scale - 0.1).max(0.75)),
                                    ))
                                    .into(),
                                widget::container(design::body(format!(
                                    "{:.0}%",
                                    self.settings.ui_scale * 100.0
                                )))
                                .center_x(64)
                                .center_y(design::PRIMARY_CONTROL_SIZE)
                                .into(),
                                icon_button(Icon::Plus, "Increase scale")
                                    .on_press_maybe((self.settings.ui_scale < 2.0).then_some(
                                        Message::Scale((self.settings.ui_scale + 0.1).min(2.0)),
                                    ))
                                    .into(),
                            ])
                            .spacing(design::GRID_UNIT)
                            .align_y(iced::Alignment::Center)
                            .into(),
                        ),
                    ],
                )],
                SettingsCategory::Keyboard => vec![settings_group(
                    "Keyboard shortcuts",
                    "Use Ctrl, Alt, or Super plus one key. Changes save immediately when valid.",
                    {
                        let mut rows = vec![
                            shortcut_setting(
                                "New note",
                                "Open an untitled note in a new tab.",
                                EditorShortcut::NewTab,
                                &self.shortcut_draft.new_tab,
                            ),
                            shortcut_setting(
                                "Open file",
                                "Open a file picker.",
                                EditorShortcut::OpenFile,
                                &self.shortcut_draft.open_file,
                            ),
                            shortcut_setting(
                                "Open folder",
                                "Open a folder picker.",
                                EditorShortcut::OpenFolder,
                                &self.shortcut_draft.open_folder,
                            ),
                            shortcut_setting(
                                "Save file",
                                "Save the active file or open Save as for an untitled note.",
                                EditorShortcut::SaveFile,
                                &self.shortcut_draft.save_file,
                            ),
                            shortcut_setting(
                                "Save as",
                                "Save the active file as another file and continue there. Leave empty to unbind.",
                                EditorShortcut::SaveAs,
                                &self.shortcut_draft.save_as,
                            ),
                            shortcut_setting(
                                "Close tab",
                                "Close the active tab.",
                                EditorShortcut::CloseTab,
                                &self.shortcut_draft.close_tab,
                            ),
                            shortcut_setting(
                                "Find in file",
                                "Search inside the active file.",
                                EditorShortcut::FindInFile,
                                &self.shortcut_draft.find_in_file,
                            ),
                            shortcut_setting(
                                "Replace in file",
                                "Find and replace inside the active file. Leave empty to unbind.",
                                EditorShortcut::ReplaceInFile,
                                &self.shortcut_draft.replace_in_file,
                            ),
                            shortcut_setting(
                                "Filter files",
                                "Focus the sidebar file filter.",
                                EditorShortcut::FilterFiles,
                                &self.shortcut_draft.filter_files,
                            ),
                            shortcut_setting(
                                "Quick open",
                                "Search and open a file from the active worktree. Add :line to go to a line, as in app.rs:42.",
                                EditorShortcut::QuickOpen,
                                &self.shortcut_draft.quick_open,
                            ),
                            shortcut_setting(
                                "Go to line",
                                "Move the caret to a line of the active file. Leave empty to unbind.",
                                EditorShortcut::GoToLine,
                                &self.shortcut_draft.go_to_line,
                            ),
                            shortcut_setting(
                                "Toggle sidebar",
                                "Show or hide the files sidebar.",
                                EditorShortcut::ToggleSidebar,
                                &self.shortcut_draft.toggle_sidebar,
                            ),
                            shortcut_setting(
                                "Go back",
                                "Return to the previous location. Leave empty to unbind.",
                                EditorShortcut::Back,
                                &self.shortcut_draft.back,
                            ),
                            shortcut_setting(
                                "Go forward",
                                "Return to the next location after going back. Leave empty to unbind.",
                                EditorShortcut::Forward,
                                &self.shortcut_draft.forward,
                            ),
                            shortcut_setting(
                                "Reopen closed tab",
                                "Reopen the tab closed last, where it was, on the file it showed. Leave empty to unbind.",
                                EditorShortcut::ReopenClosedTab,
                                &self.shortcut_draft.reopen_closed_tab,
                            ),
                            shortcut_setting(
                                "Next tab",
                                "Move to the tab on the right, wrapping to the first. Leave empty to unbind.",
                                EditorShortcut::NextTab,
                                &self.shortcut_draft.next_tab,
                            ),
                            shortcut_setting(
                                "Previous tab",
                                "Move to the tab on the left, wrapping to the last. Leave empty to unbind.",
                                EditorShortcut::PreviousTab,
                                &self.shortcut_draft.previous_tab,
                            ),
                            shortcut_setting(
                                "Mark reviewed file viewed",
                                "Toggles the open pull request file's viewed mark and moves to the next file. Leave empty to unbind.",
                                EditorShortcut::ReviewToggleViewed,
                                &self.shortcut_draft.review_toggle_viewed,
                            ),
                            shortcut_setting(
                                "Next reviewed file",
                                "Opens the next changed file of the open pull request.",
                                EditorShortcut::ReviewNextFile,
                                &self.shortcut_draft.review_next_file,
                            ),
                            shortcut_setting(
                                "Previous reviewed file",
                                "Opens the previous changed file of the open pull request.",
                                EditorShortcut::ReviewPreviousFile,
                                &self.shortcut_draft.review_previous_file,
                            ),
                            shortcut_setting(
                                "Next unviewed file",
                                "Opens the next unviewed file of the open pull request.",
                                EditorShortcut::ReviewNextUnviewed,
                                &self.shortcut_draft.review_next_unviewed,
                            ),
                            shortcut_setting(
                                "Next changed hunk",
                                "Opens the next changed hunk of the open pull request.",
                                EditorShortcut::ReviewNextChange,
                                &self.shortcut_draft.review_next_change,
                            ),
                            shortcut_setting(
                                "Previous changed hunk",
                                "Opens the previous changed hunk of the open pull request.",
                                EditorShortcut::ReviewPreviousChange,
                                &self.shortcut_draft.review_previous_change,
                            ),
                            shortcut_setting(
                                "Toggle Tab moves focus",
                                "Makes Tab and Shift+Tab move focus out of the editor rather than indent, or indent again. Leave empty to unbind.",
                                EditorShortcut::ToggleTabFocus,
                                &self.shortcut_draft.toggle_tab_focus,
                            ),
                        ];
                        // Fixed, as Ctrl+Tab is: the digits are one chord each. Not
                        // on macOS, where Option and a digit types a character.
                        if !cfg!(target_os = "macos") {
                            rows.push(settings_field(
                            "Switch to tab",
                            "Alt with a digit from 1 to 8 goes to that tab in the strip; with 9, to the last.",
                            design::body("Alt+1–9").into(),
                        ));
                        }
                        // Fixed, not configurable: the completion request is wired
                        // to the chord directly rather than through the shortcut
                        // table, so list it read-only instead of leaving it
                        // undiscoverable.
                        rows.push(settings_field(
                            "Request completions",
                            "Ask the language server for completions at the caret.",
                            design::body("Ctrl+Space").into(),
                        ));
                        rows
                    },
                )],
                SettingsCategory::LanguageServers => vec![settings_group(
                    "Language servers",
                    "Semantic diagnostics, completion, and hover. Off by default.",
                    vec![settings_field(
                        "Language-server assistance",
                        language_servers_detail(&self.settings_path),
                        widget::toggler(self.language_server_assistance)
                            .label("Enable language servers".to_owned())
                            .on_toggle(Message::LanguageServerAssistance)
                            .into(),
                    )],
                )],
            };
            let query = if cagents_ui_kit::settings_widgets::matches(
                category.label(),
                &self.settings_search,
            ) {
                ""
            } else {
                &self.settings_search
            };
            results.extend(
                controls
                    .into_iter()
                    .filter_map(|group| group.view(category.label(), query)),
            );
        }
        if results.is_empty() {
            results.push(design::body("No matching settings").into());
        }
        let navigation =
            widget::column::with_children(SettingsCategory::ALL.into_iter().map(|category| {
                widget::button::custom(design::body(category.label()))
                    .class(cagents_ui_kit::sidebar::sidebar_button_style(
                        category == self.settings_category,
                    ))
                    .selected(category == self.settings_category)
                    .on_press(Message::SelectSettingsCategory(category))
                    .height(design::ROW_HEIGHT)
                    .width(Length::Fill)
                    .into()
            }))
            .spacing(design::GRID_UNIT)
            .padding([2.0 * design::GRID_UNIT, design::GRID_UNIT])
            .width(180)
            .height(Length::Fill);
        let navigation = widget::column::with_children(vec![
            widget::text_input("Search", &self.settings_search)
                .id(cagents_ui_kit::settings_widgets::search_id())
                .on_input(Message::SettingsSearchChanged)
                .into(),
            navigation.into(),
        ])
        .padding(8)
        .width(200)
        .height(Length::Fill);
        let body = widget::row::with_children(vec![
            navigation.into(),
            design::vertical_rule(),
            widget::scrollable(
                widget::container(widget::column::with_children(results).spacing(20))
                    .padding([4.0 * design::GRID_UNIT, 5.0 * design::GRID_UNIT])
                    .width(Length::Fill)
                    .max_width(620),
            )
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .id(cagents_ui_kit::settings_widgets::content_id())
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        ])
        .width(Length::Fill)
        .height(Length::Fill);
        let header = widget::container(widget::row::with_children(vec![
            widget::text::title3("Editor settings")
                .width(Length::Fill)
                .into(),
            icon_button(Icon::Close, "Close settings")
                .on_press(Message::Settings)
                .into(),
        ]))
        .padding([2.0 * design::GRID_UNIT, 4.0 * design::GRID_UNIT])
        .align_y(iced::Alignment::Center)
        .height(design::HEADER_HEIGHT);
        dialog_overlay(
            connected_dialog_surface(
                widget::column::with_children(vec![
                    header.into(),
                    design::horizontal_rule(),
                    body.into(),
                ])
                .spacing(0)
                // Keep a margin around the editor's modal at every window size.
                .height(Length::Fixed(size.height * 0.87)),
                900.0,
            ),
            Message::Settings,
        )
    }
}

#[cfg(all(test, target_os = "linux"))]
mod portal_dialog_tests;
#[cfg(test)]
mod tests;
