use cagents::{
    github::GitHubService,
    model::{CardId, EditorNavigation, ProjectId, RepositoryView, WorktreeId},
    process::ProcessExecutor,
    repository::{
        CancellationToken, CommitOutcome, CommitRequest, DiffBasis, MutationFailure,
        MutationOutcome, OperationKind, PathSelection, PushOutcome, PushRequest, RepoPath,
        RepositoryError, RepositoryId, RepositoryService, RepositorySnapshot, StageRequest,
        UnstageRequest,
    },
    settings::{self, AppSettings, AppTheme},
};
use cagents_source_control::{HistoryMutations, Index};
use cagents_ui_kit::settings_widgets::{Setting, field as settings_field, group as settings_group};
use cagents_ui_kit::{
    design,
    editor::language::DocumentLanguage,
    editor_assistance::{self, AttachmentState, DocumentUpdate, OpenDocument, RoutedEvent},
    lsp::{LspDocumentId, LspEvent, LspManager, LspPosition, LspStatus},
    pull_request_review::{self, ReviewSource},
    repository_widget::{
        self, CompletionTarget, HunkStaging, LspIntent, OldPath, RepositoryAction, RepositoryFile,
        RepositoryRuntime,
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
    collections::{BTreeMap, BTreeSet, HashMap},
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
mod chrome;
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
    pub paths: Vec<PathBuf>,
    pub settings_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Opened {
    root: PathBuf,
    file: Option<PathBuf>,
    snapshot: Option<Arc<RepositorySnapshot>>,
    /// The language the reader already chose for `file`, in an earlier
    /// session or before saving an untitled note as it.
    language: Option<DocumentLanguage>,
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
        let path = path
            .canonicalize()
            .map_err(|error| format!("{}: {error}", path.display()))?;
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
        // Failed discovery still permits editing an ordinary directory.
        let repository_root = self
            .git
            .discover_worktree_root(&directory, &token)
            .ok()
            .flatten();
        let snapshot = repository_root
            .as_ref()
            .map(|root| {
                if let Some(snapshot) = self.snapshots.get(root) {
                    return Ok(Arc::clone(snapshot));
                }
                let snapshot = Arc::new(
                    self.git
                        .snapshot(root, &token)
                        .map_err(|error| error.to_string())?,
                );
                self.snapshots.insert(root.clone(), Arc::clone(&snapshot));
                Ok::<_, String>(snapshot)
            })
            .transpose()?;
        let root = repository_root.unwrap_or(directory);
        let file = (!is_directory)
            .then(|| path.strip_prefix(&root).map(Path::to_path_buf))
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(Opened {
            root,
            file,
            snapshot,
            language: None,
        })
    }

    fn restore(
        &mut self,
        paths: Vec<crate::preferences::StartupPath>,
    ) -> Vec<(bool, Result<Opened, String>)> {
        paths
            .into_iter()
            .map(|start| {
                let opened = self.resolve(start.path).map(|opened| Opened {
                    language: start.language,
                    ..opened
                });
                (start.focus, opened)
            })
            .collect()
    }
}

/// An untitled note whose Save As chooser is open.
struct PendingSaveAs {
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
}

/// A note saved to a file of its own, on its way to opening there.
#[derive(Debug, Clone)]
pub struct SavedNote {
    /// The tab that showed the note, which the file takes over in place.
    card: CardId,
    selection_epoch: u64,
    /// The note's scratch file; see [`PendingSaveAs::scratch`].
    scratch: Option<PathBuf>,
    path: PathBuf,
    /// What was written to `path`.
    text: String,
    /// Where the caret and scroll stood, and whether the note was previewed.
    editor: Option<EditorNavigation>,
    preview: bool,
    /// How many times opening waited for a write of the note to finish.
    waits: u8,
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
    /// Where to put the caret once the file opens, as `path:line` names it.
    line: Option<LineTarget>,
    /// The Changes group to open `path` from, as its working diff, rather
    /// than as the file.
    change: Option<cagents::repository::ChangeArea>,
    /// Whether the open waits on the save that leaving the current file
    /// started; it is dropped if that save fails.
    awaits_save: bool,
}

struct Tab {
    id: CardId,
    title: String,
    runtime: RepositoryRuntime,
    sidebar: SidebarModel,
    navigation: SidebarState,
    pending_file: Option<PendingFile>,
    pending_fragment: Option<String>,
    owned_file: Option<PathBuf>,
    next_open: u64,
    files_loaded: bool,
    git: bool,
    /// Whether the tab holds an untitled note, decided when it opens: a
    /// saved note reopens as a tab of its own.
    note: bool,
    attachment: AttachmentState,
    lsp_error: Option<String>,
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
    /// Closing waits on the save started for it, and finishes when it lands.
    close_when_saved: bool,
    /// The pull request review behind the sidebar's Pull requests panel. It
    /// lists the GitHub repository the worktree's remotes name and drives
    /// `runtime` through the files of whichever pull request is open.
    review: pull_request_review::State,
}

impl Tab {
    #[cfg(test)]
    fn set_lsp_document(&mut self, document: Option<LspDocumentId>) {
        self.attachment.document = document;
        self.runtime.set_lsp_document(document);
    }

    /// Share the standing diagnostics with native editor marks and navigation.
    fn refresh_editor_diagnostics(&mut self) {
        self.runtime
            .set_editor_diagnostics(self.attachment.results.diagnostics.clone());
    }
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

struct FileOperationDialog {
    root: PathBuf,
    source: PathBuf,
    name: String,
    duplicate: bool,
    busy: bool,
    error: Option<String>,
}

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
    SessionOpened(u64, Vec<(bool, Result<Opened, String>)>),
    FileResolved(CardId, u64, Result<PathBuf, String>),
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
    DiscardClose,
    ConfirmClose,
    CancelClose,
    Reaped,
    WindowFocused(window::Id, bool),
    /// A surface's logical size. On Wayland a popup, such as a text field's
    /// context menu, reports one too; only the main window's sizes the editor.
    WindowResized(window::Id, iced::Size),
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
    Snapshot(CardId, Result<RepositorySnapshot, String>),
    Mutation(CardId, Result<MutationOutcome, String>),
    /// A Continue or Skip, with the draft it was submitted with.
    Stepped(CardId, String, Result<MutationOutcome, String>),
    /// A stage refused because conflicted paths in it still hold conflict
    /// markers, which the user is then asked about.
    StageNeedsConfirmation(CardId, Vec<PathSelection>, Vec<RepoPath>),
    Discarded(CardId, Vec<RepoPath>, Result<MutationOutcome, String>),
    Committed(CardId, String, Result<CommitOutcome, String>),
    Pushed(CardId, Result<PushOutcome, String>),
    FileNameChanged(String),
    SubmitFileOperation,
    CancelFileOperation,
    FileOperationFinished(Result<PathBuf, String>),
    Settings,
    SelectSettingsCategory(SettingsCategory),
    SettingsSearchChanged(String),
    ResetSettings,
    ShortcutChanged(EditorShortcut, String),
    FindInFile,
    ReplaceInFile,
    QuickOpen,
    GoToLine,
    QuickOpenQueryChanged(String),
    QuickOpenNext,
    QuickOpenPrevious,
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
    WrapLines(bool),
    WrapProse(bool),
    LineHeightChanged(String),
    SyntaxTheme(cagents::settings::EditorSyntaxTheme),
    LanguageServerAssistance(bool),
    Theme(AppTheme),
    Scale(f32),
    SettingsSaved(Result<(), String>),
    FileRevealed(Result<cagents_ui_kit::file_manager::RevealOutcome, String>),
    Lsp(u64, Option<LspEvent>),
    OperationRecovery(cagents_ui_kit::operation_recovery::Action),
    Complete,
    Hover,
    Completion(CardId, usize, CompletionTarget),
    Jump(CardId, LspPosition),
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
    SavedAs(CardId, Result<Option<PathBuf>, String>),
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
}
impl crate::preferences::EditorShortcuts {
    /// The chord bound to `action`, for a tooltip; `None` while unbound.
    fn chord(&self, action: EditorShortcut) -> Option<String> {
        let value = self.value(action).trim();
        (!value.is_empty()).then(|| value.to_owned())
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
        }
    }

    fn set(&mut self, action: EditorShortcut, value: String) {
        match action {
            EditorShortcut::NewTab => self.new_tab = value,
            EditorShortcut::OpenFile => self.open_file = value,
            EditorShortcut::OpenFolder => self.open_folder = value,
            EditorShortcut::SaveFile => self.save_file = value,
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
        }
    }

    fn value(&self, action: EditorShortcut) -> &str {
        match action {
            EditorShortcut::NewTab => &self.new_tab,
            EditorShortcut::OpenFile => &self.open_file,
            EditorShortcut::OpenFolder => &self.open_folder,
            EditorShortcut::SaveFile => &self.save_file,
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
        }
    }

    fn validate(&self) -> Result<(), String> {
        let mut seen = Vec::new();
        for (value, unbindable) in [
            (&self.new_tab, false),
            (&self.open_file, false),
            (&self.open_folder, false),
            (&self.save_file, false),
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
        self.tab_mut(id).map_or_else(Task::none, |tab| {
            if tab.pending_fragment.is_some() && tab.runtime.editor_text().is_some() {
                tab.pending_fragment
                    .take()
                    .map_or_else(Task::none, |fragment| {
                        repository_task(tab.runtime.preview_fragment(id, &fragment))
                    })
            } else {
                Task::none()
            }
        })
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
        for (shortcut, action) in [
            (
                EditorShortcut::ReviewToggleViewed,
                pull_request_review::Action::ToggleViewedAndAdvance,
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
                return reviewing
                    .then_some(self.active)
                    .flatten()
                    .map(|card| self.update(Message::PullRequestReview(card, action)));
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
    /// The tab strip's scroll and width, and the window title.
    chrome: chrome::WindowChrome,
    history: History,
    tab_history: cagents_ui_kit::tab_history::TabHistory<CardId>,
    /// Tabs closed in this window, the latest last, for reopening.
    closed_tabs: tabs::ClosedTabs,
    settings_reset_confirm: bool,
    settings_path: PathBuf,
    settings_open: bool,
    settings_writable: bool,
    quick_open: Option<Palette>,
    /// Tells a palette's folder walk from an earlier palette's.
    quick_open_generation: u64,
    notice: Option<String>,
    clipboard_read_failed: bool,
    notices_open: bool,
    file_dialog: Option<FileOperationDialog>,
    checkout_dialog: Option<checkout::Dialog>,
    checkout_journal: Option<checkout::Journal>,
    checkout_history: Vec<cagents::repository::WorktreeOperationReport>,
    checkout_history_open: bool,
    checkout_error: Option<String>,
    closing: Option<CardId>,
    close_confirmed: bool,
    exiting: bool,
    window_focused: bool,
    lsp: LspManager,
    language_server_assistance: bool,
    next_document: u64,
    operation_recovery: cagents_ui_kit::operation_recovery::Shared,
    restoring_session: bool,
    saved_session: crate::preferences::Session,
    sidebar_open: bool,
    pending_save_as: HashMap<CardId, PendingSaveAs>,
    /// Notes written to their new file, whose tabs have yet to open it, and
    /// whether the close prompt has since asked to close them instead.
    opening_saved_notes: HashMap<CardId, bool>,
    sidebar_transition: Option<SidebarTransition>,
    /// A shell theme change has landed that the open document pages were not
    /// rendered for. It is recorded rather than acted on, because the notice
    /// arrives on a path whose returned task libcosmic discards.
    document_tone_stale: bool,
    sidebar_panel: WorktreePanel,
    /// Newest generation written per preference file. Storage work runs on the
    /// blocking pool, so two captures of the same file can finish out of
    /// order; the loser is dropped instead of resurrecting stale values.
    preference_lane: Arc<std::sync::Mutex<PreferenceLanes>>,
    preference_generation: u64,
    /// How many times this editor has confirmed Reset all.
    settings_resets: u64,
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
    Shortcuts(crate::preferences::EditorShortcuts),
    Session(crate::preferences::Session),
}

impl PreferenceWrite {
    const fn file(&self) -> PreferenceFile {
        match self {
            Self::Settings(_) => PreferenceFile::Settings,
            Self::Assistance { .. } => PreferenceFile::Assistance,
            Self::Shortcuts(_) => PreferenceFile::Shortcuts,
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
            PreferenceWrite::Shortcuts(shortcuts) => {
                crate::preferences::save_shortcuts(&self.path, &shortcuts)
            }
            PreferenceWrite::Session(session) => {
                crate::preferences::save_session(&self.path, &session)
            }
        }
    }
}

const SIDEBAR_TRANSITION_DURATION: Duration = Duration::from_millis(160);

/// The logical size a surface reports: first as Opened, then as Resized.
fn window_geometry(event: &window::Event) -> Option<iced::Size> {
    match event {
        window::Event::Opened { size, .. } | window::Event::Resized(size) => Some(*size),
        _ => None,
    }
}

/// Hands one captured preference write to the blocking pool and reports the
/// outcome on a later frame.
fn preference_task(save: PreferenceSave) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || save.run())
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        Message::SettingsSaved(result)
    })
}

/// Whether an event is the fixed Ctrl+Space completion request.
///
/// The space bar has no `Named` variant in this toolkit, and a modifier-held
/// press usually carries no text, so the logical `Character(" ")` arm this
/// used to rely on alone could never fire. The physical code is the reliable
/// signal; the character form stays for backends that do report the text.
fn is_completion_chord(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> bool {
    modifiers.control()
        && (matches!(
            physical_key,
            keyboard::key::Physical::Code(keyboard::key::Code::Space)
        ) || matches!(key, keyboard::Key::Character(value) if value == " "))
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
/// Input a reader could aim at the pane behind an overlay is refused, but a
/// completion is not input: dropping one strands whatever it completes. A
/// dropped page render leaves the document viewer reading "Rendering page"
/// for a page it will never draw, because accepting the result is the only
/// thing that clears the fence.
fn repository_action_allowed_while_modal(action: &RepositoryAction) -> bool {
    matches!(
        action,
        RepositoryAction::FilesLoaded { .. }
            | RepositoryAction::DirectoryListed { .. }
            | RepositoryAction::DirectorySearchLoaded { .. }
            | RepositoryAction::FileLoaded { .. }
            | RepositoryAction::FileLoadedAt { .. }
            | RepositoryAction::DocumentChanged { .. }
            | RepositoryAction::DocumentReloaded { .. }
            | RepositoryAction::DiffLoaded { .. }
            | RepositoryAction::DiffBasisResolved { .. }
            | RepositoryAction::DiffBasisRefreshed { .. }
            | RepositoryAction::WorkingDiffDue { .. }
            | RepositoryAction::WorkingDiffLoaded { .. }
            | RepositoryAction::FindLoaded { .. }
            | RepositoryAction::FindReplacementLoaded { .. }
            | RepositoryAction::SaveFinished { .. }
            | RepositoryAction::RetainedSaveFinished { .. }
            | RepositoryAction::PdfPageRendered { .. }
            | RepositoryAction::DiagramsRendered { .. }
            | RepositoryAction::MarkdownDue { .. }
            | RepositoryAction::AutoSaveDue { .. }
            | RepositoryAction::ReadingDue { .. }
            | RepositoryAction::Save { .. }
            | RepositoryAction::Reload { .. }
    )
}

fn language_server_failure(status: LspStatus) -> Option<String> {
    match status {
        LspStatus::Missing { program, .. } => Some(format!("`{program}` was not found on PATH")),
        LspStatus::Unavailable { reason } => Some(reason),
        LspStatus::Failed {
            reason,
            stderr_tail,
            ..
        } => {
            if stderr_tail.is_empty() {
                Some(reason)
            } else {
                Some(format!(
                    "{reason}\n\nServer stderr:\n{}",
                    stderr_tail.join("\n")
                ))
            }
        }
        LspStatus::Disabled | LspStatus::Starting | LspStatus::Ready => None,
    }
}

fn file_operation_destination(source: &Path, name: &str) -> Result<PathBuf, String> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(leaf)) if leaf == name)
        || components.next().is_some()
    {
        return Err("Enter a file name, not a path.".into());
    }
    let destination = source.parent().unwrap_or(Path::new("")).join(name);
    if destination == source {
        return Err("Choose a different file name.".into());
    }
    Ok(destination)
}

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
            .ok_or_else(|| "No save location was chosen".to_string())?
            .to_file_path()
            .map(Some)
            .map_err(|()| "Only local files are supported".into()),
        Err(cosmic::dialog::file_chooser::Error::Cancelled) => Ok(None),
        Err(error) if save_chooser_cancelled(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn save_chooser_cancelled(error: &cosmic::dialog::file_chooser::Error) -> bool {
    let text = error.to_string();
    text.contains("cancel") || text.contains("Cancel")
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

fn create_new_file(path: &Path, text: &str) -> Result<(), String> {
    let parent = path.parent().ok_or("File has no parent directory")?;
    let _protection =
        cagents::worktree_cleanup::protect(parent).map_err(|error| error.to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                "A file already exists at that path.".into()
            } else {
                error.to_string()
            }
        })?;
    if let Err(error) =
        std::io::Write::write_all(&mut file, text.as_bytes()).and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error.to_string());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
    }
    Ok(())
}

/// The Pull requests panel body: the open pull requests of the reviewed
/// repository, or the review of the chosen one.
fn review_panel<'a>(
    review: &'a pull_request_review::State,
    modal_open: bool,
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
        review.file_list(modal_open, chords),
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
    overlay_over_backdrop(centered.into(), dismiss)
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

fn tab_title_style() -> cosmic::theme::Button {
    fn appearance(focused: bool, theme: &cosmic::Theme) -> widget::button::Style {
        widget::button::Style {
            border_radius: theme.cosmic().corner_radii.radius_s.into(),
            background: focused.then(|| iced::Background::Color(ui_controls::hover_fill(theme))),
            border_width: 0.0,
            ..widget::button::Style::new()
        }
    }
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(|_| widget::button::Style::new()),
        hovered: Box::new(|_, theme| appearance(true, theme)),
        pressed: Box::new(|focused, theme| widget::button::Style {
            background: Some(iced::Background::Color(ui_controls::pressed_fill(theme))),
            ..appearance(focused, theme)
        }),
    }
}

impl Editor {
    fn pending_discard(&self) -> Option<&sidebar::DiscardConfirmation> {
        self.current()?.navigation.pending_discard()
    }

    fn pending_git_confirmation(&self) -> Option<&sidebar::GitConfirmation> {
        self.current()?.navigation.pending_git_confirmation()
    }

    fn modal_open(&self) -> bool {
        self.settings_open
            || self.quick_open.is_some()
            || self.closing.is_some()
            || self.file_dialog.is_some()
            || self.checkout_dialog.is_some()
            || self.checkout_history_open
            || self.notices_open
            || self.pending_discard().is_some()
            || self.pending_git_confirmation().is_some()
    }

    /// What an empty window offers: a new note first, then opening what
    /// already exists, each beside the shortcut that does the same.
    fn empty_actions(&self) -> Element<'_, Message> {
        let enabled = !self.modal_open();
        let actions = [
            ("New note", EditorShortcut::NewTab, Message::NewTab, true),
            (
                "Open file…",
                EditorShortcut::OpenFile,
                Message::Choose(false),
                false,
            ),
            (
                "Open folder…",
                EditorShortcut::OpenFolder,
                Message::Choose(true),
                false,
            ),
        ];
        widget::column::with_children(
            actions
                .into_iter()
                .map(|(label, shortcut, message, primary)| {
                    let button = if primary {
                        widget::button::suggested(label)
                    } else {
                        widget::button::standard(label)
                    };
                    let mut row = vec![
                        button
                            .width(Length::Fixed(160.0))
                            .on_press_maybe(enabled.then_some(message))
                            .into(),
                    ];
                    if let Some(chord) = self.shortcuts.chord(shortcut) {
                        row.push(design::caption(chord).into());
                    }
                    widget::row::with_children(row)
                        .spacing(12)
                        .align_y(iced::Alignment::Center)
                        .into()
                })
                .collect::<Vec<_>>(),
        )
        .spacing(8)
        .into()
    }

    /// Whether the footer offers the worktree history: with a Git tab
    /// active, where a worktree can be made, or once there is a history to
    /// show. A note or a plain folder has nothing to say about worktrees.
    fn worktrees_relevant(&self) -> bool {
        self.checkout_history_open
            || !self.checkout_history.is_empty()
            || self.current().is_some_and(|tab| tab.git)
    }

    fn settings_footer(&self) -> Element<'_, Message> {
        // Settings leads, so it stays in place whether Worktrees shows.
        let mut controls = vec![
            icon_button(Icon::Settings, "Settings")
                .selected(self.settings_open)
                .on_press_maybe((!self.modal_open()).then_some(Message::Settings))
                .into(),
        ];
        if self.worktrees_relevant() {
            controls.push(
                icon_button(Icon::Branch, "Worktrees")
                    .selected(self.checkout_history_open)
                    .on_press_maybe(
                        (!self.modal_open())
                            .then_some(Message::Checkout(checkout::Action::History)),
                    )
                    .into(),
            );
        }
        widget::row::with_children(controls)
            .padding(cosmic::theme::spacing().space_xxxs)
            .width(Length::Fill)
            .into()
    }

    fn rename_blocked(&self, absolute: &Path) -> bool {
        self.tabs.iter().any(|tab| {
            if !absolute.starts_with(&tab.runtime.descriptor.worktree) {
                return false;
            }
            tab.mutation.is_some()
                || tab.pending_file.is_some()
                || (tab.owned_file.as_deref() == Some(absolute) && tab.runtime.blocks_navigation())
        })
    }

    fn begin_file_operation(
        &mut self,
        id: CardId,
        source: PathBuf,
        duplicate: bool,
    ) -> Task<Message> {
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let root = tab.runtime.descriptor.worktree.clone();
        if !duplicate && self.rename_blocked(&root.join(&source)) {
            self.notice = Some(
                "Save this file and wait for pending file or Git operations before renaming it."
                    .into(),
            );
            return Task::none();
        }
        let name = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.file_dialog = Some(FileOperationDialog {
            root,
            source,
            name,
            duplicate,
            busy: false,
            error: None,
        });
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        iced::widget::operation::focus(widget::Id::new("ceditor.file.name"))
            .map(cosmic::Action::App)
    }

    fn submit_file_operation(&mut self) -> Task<Message> {
        let Some(dialog) = self.file_dialog.as_ref().filter(|dialog| !dialog.busy) else {
            return Task::none();
        };
        let destination = match file_operation_destination(&dialog.source, &dialog.name) {
            Ok(destination) => destination,
            Err(error) => {
                self.file_dialog.as_mut().unwrap().error = Some(error);
                return Task::none();
            }
        };
        if !dialog.duplicate && self.rename_blocked(&dialog.root.join(&dialog.source)) {
            self.file_dialog.as_mut().unwrap().error = Some(
                "Save this file and wait for pending file or Git operations before renaming it."
                    .into(),
            );
            return Task::none();
        }
        let dialog = self.file_dialog.as_mut().unwrap();
        dialog.busy = true;
        dialog.error = None;
        let root = dialog.root.clone();
        let source = dialog.source.clone();
        let duplicate = dialog.duplicate;
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let operation = if duplicate {
                    cagents_ui_kit::editor::copy_file
                } else {
                    cagents_ui_kit::editor::rename_file
                };
                operation(&root, &source, &destination)
                    .map(|()| destination)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::FileOperationFinished(result)
        })
    }

    fn finish_file_operation(&mut self, result: Result<PathBuf, String>) -> Task<Message> {
        if !self.file_dialog.as_ref().is_some_and(|dialog| dialog.busy) {
            return Task::none();
        }
        let Some(mut dialog) = self.file_dialog.take() else {
            return Task::none();
        };
        let destination = match result {
            Ok(destination) => destination,
            Err(error) => {
                dialog.busy = false;
                dialog.error = Some(error);
                self.file_dialog = Some(dialog);
                self.exiting = false;
                return Task::none();
            }
        };
        let source = dialog.root.join(&dialog.source);
        let destination = dialog.root.join(destination);
        let mut tasks = Vec::new();
        let mut refresh = Vec::new();
        for tab in &mut self.tabs {
            let root = &tab.runtime.descriptor.worktree;
            let Ok(relative_source) = source.strip_prefix(root) else {
                continue;
            };
            let relative_destination = destination
                .strip_prefix(root)
                .expect("a same-directory rename stays in every containing root");
            let pending_source = tab.pending_file.as_ref().is_some_and(|pending| {
                pending.canonical.as_deref() == Some(source.as_path())
                    || root.join(&pending.path) == source
            });
            let reopen =
                !dialog.duplicate && (tab.owned_file.as_ref() == Some(&source) || pending_source);
            if !dialog.duplicate {
                tab.runtime.invalidate_file_history(relative_source);
            }
            tab.runtime.invalidate_file_history(relative_destination);
            refresh.push((tab.id, reopen));
            if reopen {
                tasks.push(repository_task(
                    tab.runtime
                        .update(RepositoryAction::BackToFiles { card: tab.id }),
                ));
                tab.owned_file = None;
                let path = relative_destination.to_path_buf();
                tab.title = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                tab.pending_file = Some(PendingFile {
                    origin: OpenOrigin::Initial(None),
                    path,
                    canonical: Some(destination.clone()),
                    request: tab.next_open,
                    line: None,
                    change: None,
                    awaits_save: false,
                });
                tab.next_open = tab.next_open.wrapping_add(1);
                tab.files_loaded = false;
            }
        }
        for (id, reopened) in refresh {
            tasks.push(self.drain(id));
            tasks.push(if reopened {
                self.refresh_snapshot(id, true)
            } else {
                self.refresh(id)
            });
        }
        if self.exiting {
            tasks.push(self.continue_exit());
        } else {
            tasks.push(self.resume_pending_files());
        }
        Task::batch(tasks)
    }

    fn tab(&self, id: CardId) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }
    fn tab_mut(&mut self, id: CardId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }
    fn current(&self) -> Option<&Tab> {
        self.active.and_then(|id| self.tab(id))
    }

    fn resolve_open(path: PathBuf) -> Result<Opened, String> {
        OpenBatch::new(RepositoryService::system("git")).resolve(path)
    }

    fn open(path: PathBuf, selection_epoch: u64) -> Task<Message> {
        Self::open_as(path, None, selection_epoch)
    }

    /// Opens `path` already set to the `language` the reader chose for it.
    fn open_as(
        path: PathBuf,
        language: Option<DocumentLanguage>,
        selection_epoch: u64,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || Self::resolve_open(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .map(|opened| Opened { language, ..opened });
            Message::Opened(selection_epoch, result)
        })
    }

    fn resolve_startup(
        paths: Vec<crate::preferences::StartupPath>,
    ) -> Vec<(bool, Result<Opened, String>)> {
        OpenBatch::new(RepositoryService::system("git")).restore(paths)
    }

    fn restore_session(paths: Vec<crate::preferences::StartupPath>) -> Task<Message> {
        cosmic::task::future(async move {
            // Resolve in durable order, not background-task completion order.
            // An unavailable entry never prevents the remaining files opening.
            let opened = tokio::task::spawn_blocking(move || Self::resolve_startup(paths))
                .await
                .unwrap_or_else(|error| vec![(false, Err(error.to_string()))]);
            Message::SessionOpened(0, opened)
        })
    }

    fn session(&self) -> crate::preferences::Session {
        // Overlay live expansion over the saved map so reopening a folder
        // restores its open tree, including folders whose tabs are closed.
        // Tabs sharing one root union their folders: a fresh tab must not
        // wipe what another tab on the same tree opened.
        let mut live: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for tab in &self.tabs {
            if let Some(key) = tab.navigation.active_worktree() {
                live.entry(key.canonical_path.display().to_string())
                    .or_default()
                    .extend(tab.navigation.expanded_display_paths());
            }
        }
        let mut expanded_directories = self.saved_session.expanded_directories.clone();
        for (root, paths) in live {
            if paths.is_empty() {
                expanded_directories.remove(&root);
            } else {
                expanded_directories.insert(root, paths.into_iter().collect());
            }
        }
        let mut languages: Vec<_> = self.tabs.iter().map(Self::tab_language).collect();
        // A session that chose nothing records nothing, and compares equal to
        // one saved before languages could be chosen.
        while languages.last() == Some(&None) {
            languages.pop();
        }
        crate::preferences::Session {
            paths: self
                .tabs
                .iter()
                .map(|tab| {
                    tab.pending_file
                        .as_ref()
                        .map(|pending| tab.runtime.descriptor.worktree.join(&pending.path))
                        .or_else(|| tab.owned_file.clone())
                        .unwrap_or_else(|| tab.runtime.descriptor.worktree.clone())
                })
                .collect(),
            active: self.tabs.iter().position(|tab| Some(tab.id) == self.active),
            sidebar_open: self.sidebar_open,
            expanded_directories,
            languages,
        }
    }

    /// The language the reader chose for the file `tab` holds, which is the
    /// file the session reopens it on. Files the tab showed before carry
    /// nothing forward: only what is on screen can be seen to be chosen.
    fn tab_language(tab: &Tab) -> Option<DocumentLanguage> {
        match &tab.pending_file {
            Some(pending) => tab.runtime.language_choice(&pending.path),
            None => tab
                .owned_file
                .as_ref()
                .and_then(|_| tab.runtime.shown_language_choice()),
        }
    }

    fn sidebar_width(&self) -> f32 {
        sidebar::clamp_expanded_width(self.settings.sidebar_width)
    }

    /// Whether the view draws the sidebar. An opening sidebar is mounted
    /// from its first frame, so a control in it, such as the files filter,
    /// can take focus at once.
    fn sidebar_mounted(&self) -> bool {
        self.sidebar_open || self.sidebar_progress() > 0.0
    }

    fn sidebar_progress(&self) -> f32 {
        self.sidebar_transition
            .map_or(if self.sidebar_open { 1.0 } else { 0.0 }, |transition| {
                transition.progress(Instant::now())
            })
    }

    fn capture_preference(&mut self, write: PreferenceWrite) -> PreferenceSave {
        self.preference_generation += 1;
        PreferenceSave {
            path: self.settings_path.clone(),
            generation: self.preference_generation,
            lane: Arc::clone(&self.preference_lane),
            write,
        }
    }

    /// Captures the navigation state worth writing, or nothing when it has not
    /// changed since the last capture.
    ///
    /// The private configuration directory is created once, when `init` loads
    /// the settings file. Re-validating it here used to go through the shared
    /// settings writer, which read and *migrated* settings.toml on the way —
    /// so expanding a folder silently rewrote the user's preferences file.
    fn capture_session_save(&mut self) -> Option<PreferenceSave> {
        if self.exiting || self.restoring_session || !self.settings_writable {
            return None;
        }
        let session = self.session();
        if session == self.saved_session {
            return None;
        }
        // Recorded at capture time so a burst of navigation changes queues one
        // write per distinct state; the lane drops whichever loses the race.
        self.saved_session = session.clone();
        Some(self.capture_preference(PreferenceWrite::Session(session)))
    }

    fn save_session(&mut self) -> Task<Message> {
        self.capture_session_save()
            .map_or_else(Task::none, preference_task)
    }

    /// Shutdown has no later frame to deliver an acknowledgment on, so the
    /// final navigation write is the one place this blocks.
    fn save_session_now(&mut self) {
        if self.exiting || self.restoring_session || !self.settings_writable {
            return;
        }
        // A matching captured snapshot may still be waiting in the blocking
        // pool, or its write may have failed. A fresh generation fences both.
        let session = self.session();
        self.saved_session = session.clone();
        let save = self.capture_preference(PreferenceWrite::Session(session));
        if let Err(error) = save.run() {
            self.notice = Some(error);
        }
    }

    fn add(&mut self, opened: Opened, focus: bool) -> Task<Message> {
        self.add_at(opened, focus, None)
    }

    /// Adds a tab for `opened`, its file opening at `editor` when given.
    fn add_at(
        &mut self,
        opened: Opened,
        focus: bool,
        editor: Option<EditorNavigation>,
    ) -> Task<Message> {
        if let Some(file) = &opened.file
            && let Some(owner) = self.file_owner(&opened.root.join(file))
        {
            if focus && !self.modal_open() {
                self.activate(owner);
            }
            return self.resume_pending_files();
        }
        let id = CardId::new();
        let project = ProjectId::new();
        let worktree = WorktreeId::new();
        let key = ActiveWorktreeKey {
            project_id: project,
            worktree_id: worktree,
            canonical_path: opened.root.clone(),
        };
        let untitled = self.is_untitled_root(&opened.root);
        let title = opened
            .file
            .as_deref()
            .unwrap_or(&opened.root)
            .file_name()
            .unwrap_or(opened.root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let descriptor_root = opened.root.clone();
        let descriptor = RepositoryView {
            selected_file: None,
            project,
            repository: opened.root.clone(),
            worktree: opened.root.clone(),
        };
        let git = opened.snapshot.is_some();
        let mut runtime = if git {
            RepositoryRuntime::new(descriptor)
        } else {
            RepositoryRuntime::new_directory(descriptor)
        };
        runtime.set_standalone(true);
        runtime.set_note(untitled);
        runtime.set_auto_save(self.settings.editor_auto_save);
        runtime.set_wrap(self.settings.editor_wrap());
        runtime.set_line_height(self.settings.terminal_line_height);
        runtime.set_syntax_theme(self.settings.syntax_theme());
        runtime.set_find_preferences(
            self.settings.editor_find_options,
            self.settings.editor_replace_preserve_case,
        );
        // Only the file this tab opens: an untitled tab shares its root with
        // every other note, and a note's choice must not reach its siblings.
        if let (Some(file), Some(language)) = (&opened.file, opened.language) {
            runtime.restore_language_choice(file, language);
        }
        let mut sidebar = SidebarModel::ready(
            SidebarMode::Expanded,
            vec![SidebarProject::new(
                project,
                RepositoryId::new(),
                title.clone(),
                opened.root.clone(),
                vec![checkout_row(
                    worktree,
                    opened.root.clone(),
                    opened.snapshot.as_deref(),
                )],
                Vec::new(),
            )],
        );
        sidebar.file_management = true;
        sidebar.source_control = Some(match &opened.snapshot {
            Some(snapshot) => SourceControlModel::ready(key, snapshot),
            None => self.folder_title(SourceControlModel::loading_folder(key)),
        });
        let mutation = self
            .tabs
            .iter()
            .filter(|tab| tab.runtime.descriptor.worktree == opened.root)
            .find_map(|tab| tab.mutation);
        if let Some(source) = sidebar.source_control.as_mut() {
            source.set_mutation(mutation);
        }
        let mut navigation = SidebarState::default();
        let pending_file = opened.file.map(|path| PendingFile {
            origin: OpenOrigin::Initial(editor),
            canonical: Some(opened.root.join(&path)),
            path,
            request: 0,
            line: None,
            change: None,
            awaits_save: false,
        });
        navigation.sync_active_worktree(
            &sidebar,
            &SidebarFocus::Repository {
                worktree: opened.root,
            },
        );
        if let Some(key) = navigation.active_worktree().cloned()
            && let Some(paths) = self
                .saved_session
                .expanded_directories
                .get(&key.canonical_path.display().to_string())
        {
            navigation.restore_expanded_display_paths(paths);
        }
        if mutation.is_some() {
            runtime.index_mutation_started();
        }
        let task = repository_task(runtime.initial_load(id));
        let mut review = pull_request_review::State::new(
            Arc::new(GitHubService::system("gh")),
            RepositoryService::system("git"),
        )
        .with_cache(Some(Arc::new(pull_request_review::cache::JsonStore::new(
            self.settings_path.with_file_name("review.json"),
        ))));
        review.set_syntax_theme(self.settings.syntax_theme());
        let review_task = review
            .set_source(review_source(&descriptor_root, opened.snapshot.as_deref()))
            .map(move |action| Message::PullRequestReview(id, action))
            .map(cosmic::Action::App);
        self.tabs.push(Tab {
            id,
            title,
            runtime,
            sidebar,
            navigation,
            pending_file,
            pending_fragment: None,
            owned_file: None,
            next_open: 1,
            files_loaded: false,
            git,
            note: untitled,
            attachment: AttachmentState::default(),
            lsp_error: None,
            problems_shown: false,
            lsp_path: None,
            mutation,
            snapshot_loading: false,
            snapshot_refresh_pending: false,
            close_when_saved: false,
            review,
        });
        self.renew_tab_hold();
        if self.active.is_none() || (focus && !self.modal_open()) {
            self.activate(id);
        }
        let effects = self.apply_review_effects(id);
        Task::batch([task, review_task, effects])
    }

    // Pending canonical paths reserve ownership too: CLI/picker opens can
    // arrive before their file lists or file contents finish loading.
    fn file_owner(&self, canonical: &Path) -> Option<CardId> {
        self.tabs
            .iter()
            .find(|tab| tab.owned_file.as_deref() == Some(canonical))
            .or_else(|| {
                self.tabs.iter().find(|tab| {
                    tab.pending_file
                        .as_ref()
                        .and_then(|pending| pending.canonical.as_deref())
                        == Some(canonical)
                })
            })
            .map(|tab| tab.id)
    }

    fn untitled_root(&self) -> Option<PathBuf> {
        untitled_directory(&self.settings_path)
    }

    /// `source` named for what its folder is to the person editing: the
    /// directory that keeps untitled notes is not a place they chose.
    fn folder_title(&self, source: SourceControlModel) -> SourceControlModel {
        let untitled = self.is_untitled_root(&source.key.canonical_path);
        untitled_title(source, untitled)
    }

    fn is_untitled_root(&self, root: &Path) -> bool {
        self.untitled_root()
            .is_some_and(|directory| paths_equal(root, &directory))
    }

    fn tab_is_untitled(&self, tab: &Tab) -> bool {
        tab.note
    }

    fn untitled_scratch_path(&self, id: CardId) -> Option<PathBuf> {
        let tab = self.tab(id).filter(|tab| self.tab_is_untitled(tab))?;
        tab.owned_file.clone().or_else(|| {
            tab.pending_file.as_ref().map(|pending| {
                pending
                    .canonical
                    .clone()
                    .unwrap_or_else(|| tab.runtime.descriptor.worktree.join(&pending.path))
            })
        })
    }

    fn untitled_text(&self, id: CardId) -> String {
        if let Some(text) = self.tab(id).and_then(|tab| tab.runtime.editor_text()) {
            return text;
        }
        self.untitled_scratch_path(id)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
    }

    fn untitled_has_content(&self, id: CardId) -> bool {
        !self.untitled_text(id).trim().is_empty()
    }

    fn new_tab(&mut self) -> Task<Message> {
        if self.modal_open() {
            return Task::none();
        }
        let Some(directory) = self.untitled_root() else {
            self.notice = Some("ceditor configuration directory is unavailable".into());
            return Task::none();
        };
        let path = match allocate_untitled_path(&directory) {
            Ok(path) => path,
            Err(error) => {
                self.notice = Some(error);
                return Task::none();
            }
        };
        let file = path
            .file_name()
            .map(PathBuf::from)
            .expect("allocated untitled path has a file name");
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.add(
            Opened {
                root: directory,
                file: Some(file),
                snapshot: None,
                language: None,
            },
            true,
        )
    }

    fn save_as(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab(id).filter(|tab| self.tab_is_untitled(tab)) else {
            return Task::none();
        };
        let file_name = tab
            .pending_file
            .as_ref()
            .map(|pending| pending.path.as_path())
            .or(tab.owned_file.as_deref())
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into());
        let file_name = suggested_note_name(
            file_name,
            Self::tab_language(tab),
            tab.runtime.reads_as_markdown(),
        );
        if self.pending_save_as.contains_key(&id) || self.opening_saved_notes.contains_key(&id) {
            return Task::none();
        }
        let pending = PendingSaveAs {
            scratch: self.untitled_scratch_path(id),
            text: self.untitled_text(id),
            language: self.tab(id).and_then(Self::tab_language),
            close: false,
        };
        self.pending_save_as.insert(id, pending);
        cosmic::task::future(async move {
            let dialog = cosmic::dialog::file_chooser::save::Dialog::new()
                .title("Save note".to_owned())
                .file_name(file_name);
            Message::SavedAs(id, chosen_save_path(dialog.save_file().await))
        })
    }

    fn finish_save_as(
        &mut self,
        id: CardId,
        result: Result<Option<PathBuf>, String>,
    ) -> Task<Message> {
        let Some(pending) = self.pending_save_as.remove(&id) else {
            return Task::none();
        };
        let path = match result {
            Ok(Some(path)) => path,
            Ok(None) => return Task::none(),
            Err(error) => {
                self.notice = Some(error);
                return Task::none();
            }
        };
        if self.untitled_root().is_some_and(|directory| {
            path.parent()
                .is_some_and(|parent| paths_equal(parent, &directory))
        }) {
            self.notice = Some("Choose a location outside Untitled notes.".into());
            return Task::none();
        }
        // Edits made while the chooser was open belong to the saved note: its
        // tab is about to close, so anything left out of the file would be lost.
        let open = self.tab(id).is_some_and(|tab| self.tab_is_untitled(tab))
            && match (self.untitled_scratch_path(id), &pending.scratch) {
                (Some(current), Some(chosen)) => paths_equal(&current, chosen),
                (current, chosen) => current == *chosen,
            };
        let (text, language) = if open {
            (
                self.untitled_text(id),
                self.tab(id).and_then(Self::tab_language),
            )
        } else {
            (pending.text, pending.language)
        };
        if let Err(error) = create_new_file(&path, &text) {
            self.notice = Some(error);
            return Task::none();
        }
        if self.exiting {
            if open {
                self.remove_tab(id);
            }
            return self.continue_exit();
        }
        let (editor, preview) = self.tab(id).filter(|_| open).map_or((None, false), |tab| {
            let runtime = &tab.runtime;
            (
                runtime
                    .navigation()
                    .and_then(|navigation| navigation.editor),
                runtime.editor_text().is_some()
                    && !runtime.shows_diff()
                    && !runtime.editable_surface_visible(),
            )
        });
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        if open {
            // Saved from the close prompt, the tab closes once the note's
            // writes settle rather than reopening as the file.
            self.opening_saved_notes
                .insert(id, pending.close && self.closing == Some(id));
        }
        let note = SavedNote {
            card: id,
            selection_epoch: self.selection_epoch,
            scratch: pending.scratch,
            path: path.clone(),
            text,
            editor,
            preview,
            waits: 0,
        };
        cosmic::task::future(async move {
            // The saved note reads as the reader chose, unless its new name
            // now decides its language.
            let result = tokio::task::spawn_blocking(move || Self::resolve_open(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .map(|opened| Opened { language, ..opened });
            Message::NoteSaved(Box::new(note), result)
        })
    }

    /// Opens a note's new file in the tab that showed the note, where the
    /// note was: its place in the tab strip, its caret and scroll, and
    /// whether it was previewed. A tab that has since moved on to another
    /// note, or closed, leaves the file to open in a tab of its own.
    fn open_saved_note(
        &mut self,
        note: SavedNote,
        result: Result<Opened, String>,
    ) -> Task<Message> {
        if self.exiting {
            self.opening_saved_notes.remove(&note.card);
            return Task::none();
        }
        // A write of the note still under way could put its scratch file
        // back after the tab closes it; open the file once it has settled.
        if note.waits < 100
            && self
                .tab(note.card)
                .is_some_and(|tab| tab.runtime.is_saving())
        {
            let note = SavedNote {
                waits: note.waits + 1,
                ..note
            };
            return cosmic::task::future(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Message::NoteSaved(Box::new(note), result)
            });
        }
        let close = self.opening_saved_notes.remove(&note.card).unwrap_or(false);
        let focus = note.selection_epoch == self.selection_epoch;
        let shown = self
            .tab(note.card)
            .is_some_and(|tab| self.tab_is_untitled(tab))
            && match (self.untitled_scratch_path(note.card), &note.scratch) {
                (Some(current), Some(saved)) => paths_equal(&current, saved),
                (current, saved) => current == *saved,
            };
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.id == note.card)
            .filter(|_| shown)
        else {
            if close {
                return Task::none();
            }
            let opened = match result {
                Ok(opened) => opened,
                Err(error) => {
                    self.notice = Some(error);
                    return Task::none();
                }
            };
            // The tab moved on to another note while the file opened. The
            // saved note's scratch file goes unless it changed since.
            if let Some(scratch) = &note.scratch
                && self
                    .file_owner(&scratch.canonicalize().unwrap_or_else(|_| scratch.clone()))
                    .is_none()
                && std::fs::read_to_string(scratch).is_ok_and(|text| text == note.text)
            {
                let _ = std::fs::remove_file(scratch);
            }
            return self.add(opened, focus);
        };
        // Anything typed while the file was being opened belongs in it too:
        // the note is about to close.
        let text = self.untitled_text(note.card);
        if text != note.text
            && let Err(error) = std::fs::write(&note.path, &text)
        {
            self.notice = Some(format!("{}: {error}", note.path.display()));
            return Task::none();
        }
        let active = self.active == Some(note.card);
        if close && self.closing == Some(note.card) {
            self.remove_tab(note.card);
            let resume = self.resume_pending_files();
            return if active {
                Task::batch([resume, self.focus_active_editor()])
            } else {
                resume
            };
        }
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                self.notice = Some(error);
                return Task::none();
            }
        };
        self.remove_tab(note.card);
        let fallback = self.active;
        if active {
            // The file takes the note's place rather than being a visit
            // from whichever tab closing it would have selected.
            self.active = None;
        }
        let count = self.tabs.len();
        let task = self.add_at(opened, active, note.editor);
        if self.active.is_none() {
            self.active = fallback;
        }
        if self.tabs.len() > count {
            let mut tab = self.tabs.pop().expect("a tab was just added");
            if note.preview {
                // An empty fragment previews the file from its top once it
                // loads, as Markdown or not at all.
                tab.pending_fragment = Some(String::new());
            }
            self.tabs.insert(index.min(self.tabs.len()), tab);
        }
        task
    }

    fn remove_tab(&mut self, id: CardId) {
        let scratch = (!self.exiting)
            .then(|| self.untitled_scratch_path(id))
            .flatten();
        self.close_document(id);
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            self.tabs.remove(index);
            self.tab_removed(id, index);
        }
        self.history.forget(id);
        if self.active == Some(id) {
            self.active = self
                .tab_history
                .recent()
                .iter()
                .copied()
                .find(|&candidate| self.tab(candidate).is_some())
                .or_else(|| self.tabs.last().map(|tab| tab.id));
        }
        if let Some(tab) = self.tabs.iter().find(|tab| Some(tab.id) == self.active) {
            self.history.prune_current(tab);
        }
        if self.closing == Some(id) {
            self.closing = None;
            self.close_confirmed = false;
        }
        if let Some(path) = scratch {
            let _ = std::fs::remove_file(path);
        }
    }

    fn request_file(&mut self, id: CardId, path: PathBuf) -> Task<Message> {
        self.request_file_at(id, path, None)
    }

    /// [`Self::request_file`], putting the caret at `line` once it opens.
    fn request_file_at(
        &mut self,
        id: CardId,
        path: PathBuf,
        line: Option<LineTarget>,
    ) -> Task<Message> {
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        tab.pending_file = None;
        tab.pending_fragment = None;
        if RepoPath::parse(&path).is_err() {
            return Task::none();
        }
        // Leaving waits for a save already owed; edits that need the reader
        // stay where they are, and the file opens beside them.
        let Some(save) = self.leave_file(id) else {
            return self.open_beside(id, path, None, line);
        };
        let awaits_save = self
            .tab(id)
            .is_some_and(|tab| tab.runtime.blocks_navigation());
        let tab = self.tab_mut(id).unwrap();
        let request = tab.next_open;
        tab.next_open = tab.next_open.wrapping_add(1);
        let absolute = tab.runtime.descriptor.worktree.join(&path);
        tab.pending_file = Some(PendingFile {
            origin: OpenOrigin::Visit,
            path,
            request,
            canonical: None,
            line,
            change: None,
            awaits_save,
        });
        let resolve = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                absolute
                    .canonicalize()
                    .map_err(|error| format!("{}: {error}", absolute.display()))
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::FileResolved(id, request, result)
        });
        Task::batch([save, resolve])
    }

    /// Opens the change Git already named, including a path that is no longer
    /// on disk. Canonicalizing that path fails, and the file never reaches
    /// the diff.
    fn open_working_change(
        &mut self,
        id: CardId,
        path: &RepoPath,
        area: cagents::repository::ChangeArea,
        origin: OpenOrigin,
    ) -> Task<Message> {
        use cagents::repository::ChangeArea;
        // An open that was already in flight belongs to the previous
        // selection. The same fence `request_file` raises. A tab opening
        // in the background selects nothing.
        if !matches!(origin, OpenOrigin::Initial(_)) {
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
        }
        let travel = match origin {
            OpenOrigin::History(direction, _) => Some(direction),
            OpenOrigin::Initial(_) | OpenOrigin::Visit => None,
        };
        if self
            .tab(id)
            .is_some_and(|tab| tab.runtime.blocks_navigation())
        {
            // As `request_file` does: wait for a save already owed, or open
            // the change beside edits that need the reader.
            let Some(save) = self.leave_file(id) else {
                if travel.is_some() {
                    self.notice = Some(
                        "Save or discard the current file before opening another file.".into(),
                    );
                    return Task::none();
                }
                return self.open_beside(id, path.as_path().to_owned(), Some(area), None);
            };
            let epoch = self.selection_epoch;
            let tab = self.tab_mut(id).unwrap();
            tab.pending_file = Some(PendingFile {
                origin: match origin {
                    OpenOrigin::History(direction, _) => OpenOrigin::History(direction, epoch),
                    origin => origin,
                },
                path: path.as_path().to_owned(),
                request: tab.next_open,
                canonical: Some(tab.runtime.descriptor.worktree.join(path.as_path())),
                line: None,
                change: Some(area),
                awaits_save: true,
            });
            tab.next_open = tab.next_open.wrapping_add(1);
            tab.pending_fragment = None;
            return save;
        }
        let previous = self.current().map(Tab::location);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let file = {
            let Some(source) = tab.sidebar.source_control.as_ref() else {
                return Task::none();
            };
            let find = |area| {
                source
                    .group(area)
                    .and_then(|group| group.rows().iter().find(|row| &row.entry.path == path))
            };
            if find(area).is_none() {
                return Task::none();
            }
            let staged = find(ChangeArea::Staged);
            let unstaged = find(ChangeArea::Unstaged)
                .or_else(|| find(ChangeArea::Untracked))
                .or_else(|| find(ChangeArea::Conflict));
            RepositoryFile {
                path: path.as_path().to_owned(),
                staged: staged.is_some(),
                unstaged: unstaged.is_some(),
                staged_old_path: staged.and_then(|row| OldPath::from_changed_path(&row.entry)),
                unstaged_old_path: unstaged.and_then(|row| OldPath::from_changed_path(&row.entry)),
                ..Default::default()
            }
        };
        let basis = if area == ChangeArea::Staged {
            DiffBasis::HeadToIndex
        } else {
            DiffBasis::IndexToWorktree
        };
        let file_name = path
            .as_path()
            .file_name()
            .unwrap_or(path.as_path().as_os_str())
            .to_string_lossy()
            .into_owned();
        let changed = tab.runtime.selected_path() != Some(path.as_path());
        tab.title = file_name;
        // The row may not exist on disk. Record it anyway, so the session and
        // the language-server document follow this change rather than the
        // file that was open before the click.
        tab.owned_file = Some(tab.runtime.descriptor.worktree.join(path.as_path()));
        tab.pending_file = None;
        tab.pending_fragment = None;
        let task = repository_task(tab.runtime.update(RepositoryAction::OpenWorkingDiff {
            card: id,
            file,
            basis,
        }));
        tab.sync_file_selection();
        if !matches!(origin, OpenOrigin::Initial(_))
            && (travel.is_some() || (changed && self.active == Some(id)))
            && let Some(previous) = previous
        {
            self.history.depart(previous, travel);
            self.active = Some(id);
        }
        task
    }

    fn resume_pending_files(&mut self) -> Task<Message> {
        if self.modal_open() || self.exiting {
            return Task::none();
        }
        let pending: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let pending = tab.pending_file.as_ref()?;
                (tab.files_loaded && !tab.runtime.blocks_navigation())
                    .then(|| {
                        pending
                            .canonical
                            .clone()
                            .map(|canonical| (tab.id, canonical))
                    })
                    .flatten()
            })
            .collect();
        let mut tasks = Vec::new();
        for (id, canonical) in pending {
            let Some(tab) = self.tab(id) else { continue };
            let Some(pending) = &tab.pending_file else {
                continue;
            };
            if let Some(area) = pending.change {
                let pending = self.tab_mut(id).unwrap().pending_file.take().unwrap();
                if let OpenOrigin::History(_, epoch) = pending.origin
                    && epoch != self.selection_epoch
                {
                    continue;
                }
                if let Ok(path) = RepoPath::parse(&pending.path) {
                    tasks.push(self.open_working_change(id, &path, area, pending.origin));
                    tasks.push(self.drain(id));
                }
                continue;
            }
            let owner = self.file_owner(&canonical).filter(|owner| *owner != id);
            let travel = matches!(pending.origin, OpenOrigin::History(..));
            let line = pending.line;
            let editor = match pending.origin {
                OpenOrigin::History(direction, epoch) => {
                    if epoch != self.selection_epoch {
                        self.tab_mut(id).unwrap().pending_file = None;
                        continue;
                    }
                    let Some(from) = self.current().map(Tab::location) else {
                        continue;
                    };
                    self.history.depart(from, Some(direction))
                }
                OpenOrigin::Visit
                    if self.active == Some(id)
                        && owner.is_none()
                        && tab.owned_file.as_ref() != Some(&canonical) =>
                {
                    self.history.depart(tab.location(), None)
                }
                OpenOrigin::Initial(editor) => editor,
                _ => None,
            };
            if let Some(owner) = owner {
                if let Some(tab) = self.tab_mut(id) {
                    tab.pending_file = None;
                }
                // A background initial open must not steal a later selection.
                if travel {
                    self.active = Some(owner);
                    tasks.push(self.focus_active_editor());
                } else if self.active == Some(id) {
                    self.activate(owner);
                }
                if let Some(line) = line {
                    tasks.push(self.go_to_line_when_open(owner, &canonical, line));
                }
                continue;
            }
            let Some(tab) = self.tab_mut(id) else {
                continue;
            };
            let Some(pending) = tab.pending_file.take() else {
                continue;
            };
            if tab.owned_file.as_ref() == Some(&canonical) {
                if let Some(line) = line {
                    tasks.push(self.go_to_line_when_open(id, &canonical, line));
                }
                continue;
            }
            let file_name = pending
                .path
                .file_name()
                .unwrap_or(pending.path.as_os_str())
                .to_string_lossy()
                .into_owned();
            tab.title = file_name;
            tab.owned_file = Some(canonical);
            tasks.push(repository_task(tab.runtime.update(
                RepositoryAction::OpenFile {
                    card: id,
                    path: pending.path,
                },
            )));
            tab.sync_file_selection();
            if let Some(editor) = editor {
                tab.runtime.restore_opening_editor(editor);
            }
            if let Some(line) = line {
                tab.runtime.go_to_line_on_open(line.line, line.column);
            }
            if travel {
                self.active = Some(id);
            }
            tasks.push(self.drain(id));
        }
        Task::batch(tasks)
    }

    fn lsp_next(&self) -> Task<Message> {
        let events = self.lsp.events();
        let generation = self.lsp.generation();
        cosmic::task::future(async move { Message::Lsp(generation, events.recv().await.ok()) })
    }

    fn apply_lsp_event(&mut self, event: LspEvent) {
        let document = event.document();
        let Some(id) = self
            .tabs
            .iter()
            .find(|tab| tab.attachment.document == Some(document))
            .map(|tab| tab.id)
        else {
            return;
        };
        self.reconcile_completion_intent(id);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        let update = tab
            .attachment
            .apply_event(&self.lsp, event, || tab.runtime.cursor_position());
        match update {
            Some(DocumentUpdate::Diagnostics) => {
                tab.problems_shown |= !tab.attachment.results.diagnostics.is_empty();
                tab.refresh_editor_diagnostics();
            }
            Some(DocumentUpdate::Completions(items)) => {
                tab.runtime.set_editor_completion_list(items);
                tab.attachment.results.completions = tab.runtime.editor_completion_targets(tab.id);
            }
            Some(DocumentUpdate::Other(event)) => match event {
                // Rendered beside the caret it describes, as Markdown, until
                // Escape, a caret move or its close button dismisses it.
                LspEvent::Hover {
                    request, markdown, ..
                } => {
                    // Only while the caret it describes is still on screen
                    // and still there: a late answer must not open over a
                    // moved caret, or on the next return from Preview.
                    if let Some(at) = tab.attachment.hover_position(request) {
                        tab.attachment.take_hover_request();
                        if tab.runtime.editable_surface_visible()
                            && tab.runtime.cursor_position() == Some(at)
                        {
                            tab.runtime.set_editor_hover(markdown.as_deref(), Some(at));
                        }
                    }
                }
                LspEvent::Status { status, .. } => {
                    if let Some(error) = language_server_failure(status) {
                        tab.lsp_error = Some(error);
                    }
                }
                LspEvent::RequestFailed { error, .. }
                    if !matches!(error, cagents_ui_kit::lsp::LspError::Cancelled) =>
                {
                    tab.lsp_error = Some(error.to_string())
                }
                LspEvent::DocumentDesynced { error, .. } => {
                    tab.attachment.results.completions.clear();
                    tab.runtime.set_editor_hover(None, None);
                    tab.attachment.clear_diagnostics();
                    tab.refresh_editor_diagnostics();
                    tab.lsp_error = Some(error.to_string());
                }
                _ => {}
            },
            None => {}
        }
    }

    fn reconcile_completion_intent(&mut self, id: CardId) {
        let pending = self.tab_mut(id).and_then(|tab| {
            let intent = tab.runtime.editor_completion_intent();
            tab.attachment.reconcile_completion_intent(intent)
        });
        if let Some(request) = pending {
            self.lsp.cancel(request);
        }
    }

    fn drain(&mut self, id: CardId) -> Task<Message> {
        self.reconcile_completion_intent(id);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let (intents, edits) = editor_assistance::take_updates(&mut tab.runtime);
        let autosave = repository_task(tab.runtime.auto_save_task(id));
        let working_diff = repository_task(tab.runtime.working_diff_task(id));
        for intent in intents {
            match intent {
                LspIntent::Open {
                    absolute_path,
                    worktree,
                    version,
                    text,
                } => {
                    // The intent names the file the bytes belong to. A link's
                    // buffer is the target, which is not the row that was clicked.
                    self.close_document(id);
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
                        && tab.lsp_path.as_ref() != Some(&absolute_path)
                    {
                        tab.problems_shown = false;
                        tab.lsp_path = Some(absolute_path.clone());
                    }
                    if !self.language_server_assistance {
                        continue;
                    }
                    if let Some(language) = self.lsp.language_for(&absolute_path) {
                        let doc = LspDocumentId(self.next_document);
                        self.next_document += 1;
                        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                            let status = tab.attachment.open_document(
                                &mut self.lsp,
                                OpenDocument {
                                    id: doc,
                                    path: &absolute_path,
                                    worktree: &worktree,
                                    language,
                                    version,
                                    text: &text,
                                },
                            );
                            tab.runtime.set_lsp_document(Some(doc));
                            if let Some(error) = language_server_failure(status) {
                                tab.lsp_error = Some(error);
                            }
                        }
                    }
                }
                LspIntent::Change { version, text } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                        let pending =
                            tab.attachment
                                .synchronize_change(&mut self.lsp, version, &edits, text);
                        tab.refresh_editor_diagnostics();
                        // Undo, Replace and an accepted completion change the
                        // text without a caret action: the information described
                        // the text before them.
                        tab.runtime.set_editor_hover(None, None);
                        if let Some(request) = pending {
                            self.lsp.cancel(request);
                        }
                    }
                }
                LspIntent::Save { text } => {
                    if let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) {
                        tab.attachment.save_document(&mut self.lsp, &text);
                    }
                }
                LspIntent::Close => self.close_document(id),
            }
        }
        // The panel holds its room for a file the server holds, or one a
        // Reload is reading back; with neither, nothing will refill it.
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
            && tab.attachment.document.is_none()
            && !tab.runtime.retains_reload_buffer()
        {
            tab.problems_shown = false;
        }
        Task::batch([autosave, working_diff])
    }

    fn close_document(&mut self, id: CardId) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            // A Reload that keeps the buffer gives the server the same file
            // again once it is read; any other close, turning the language
            // server off included, ends the file the panel was for.
            if tab.attachment.document.is_some() && !tab.runtime.retains_reload_buffer() {
                tab.problems_shown = false;
                tab.lsp_path = None;
            }
            tab.attachment.close_document(&mut self.lsp);
            tab.runtime.set_lsp_document(None);
            tab.attachment.invalidate_answers();
            tab.refresh_editor_diagnostics();
            tab.runtime.set_editor_hover(None, None);
        }
    }

    /// Whether `id`'s diagnostics still describe the text the server holds.
    ///
    /// Both versions have to be known: an absent published version means no
    /// diagnostics have arrived for this document, and an absent document
    /// version means the manager is no longer tracking it, so nothing on
    /// screen can be vouched for.
    fn diagnostics_are_current(&self, id: CardId) -> bool {
        let Some(tab) = self.tab(id) else {
            return false;
        };
        let document_version = tab
            .attachment
            .document
            .and_then(|doc| self.lsp.document_version(doc));
        tab.attachment.diagnostics_are_current(document_version)
    }

    /// The control a close prompt for `id` focuses, or nothing when the tab
    /// can close without asking the user to save, discard, or wait for a
    /// background operation.
    fn close_prompt_focus(&self, id: CardId) -> Option<&'static str> {
        let tab = self.tab(id)?;
        // Window shutdown keeps untitled notes on disk for the next session,
        // so only closing one on its own asks what to do with its text.
        let untitled_note =
            !self.exiting && self.tab_is_untitled(tab) && self.untitled_has_content(id);
        let blocked = tab.runtime.blocks_navigation() || tab.mutation.is_some();
        if !blocked && !(untitled_note && !self.close_confirmed) {
            return None;
        }
        Some(if untitled_note || tab.runtime.can_save() {
            "ceditor.close.save"
        } else if tab.runtime.can_abandon_unsaved_changes() && tab.mutation.is_none() {
            "ceditor.close.discard"
        } else {
            "ceditor.close.cancel"
        })
    }

    fn request_close(&mut self, id: CardId) -> Task<Message> {
        if let Some(save) = self.close_after_save(id) {
            return save;
        }
        self.close_or_prompt(id)
    }

    /// Closes `id`, or asks what to do with edits or work that keep it open.
    fn close_or_prompt(&mut self, id: CardId) -> Task<Message> {
        if let Some(focus) = self.close_prompt_focus(id) {
            self.activate(id);
            self.closing = Some(id);
            self.close_confirmed = false;
            return iced::widget::operation::focus(widget::Id::new(focus)).map(cosmic::Action::App);
        }
        if self.exiting {
            // This tab is settled; shutdown closes it with the others once
            // every tab is, so cancelling a later prompt keeps it open.
            self.closing = None;
            self.close_confirmed = false;
            return self.continue_exit();
        }
        let active = self.active == Some(id);
        self.close_and_remember(id);
        let resume = self.resume_pending_files();
        if active {
            Task::batch([resume, self.focus_active_editor()])
        } else {
            resume
        }
    }

    fn continue_exit(&mut self) -> Task<Message> {
        if self.operation_recovery_pending() {
            self.exiting = false;
            self.notice = Some(
                "Finish or resolve retained file operations before closing this window.".into(),
            );
            return Task::none();
        }

        // Settle every tab before closing any: a cancelled prompt must leave
        // the window exactly as it was.
        if let Some(id) = self
            .tabs
            .iter()
            .map(|tab| tab.id)
            .find(|id| self.close_prompt_focus(*id).is_some())
        {
            return self.request_close(id);
        }
        for id in self.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>() {
            self.remove_tab(id);
        }
        let reaped = self.lsp.begin_shutdown();
        cosmic::task::future(async move {
            reaped.await;
            Message::Reaped
        })
    }

    /// Rewraps every open tab for the wrap settings, and saves them.
    fn apply_wrap(&mut self) -> Task<Message> {
        let wrap = self.settings.editor_wrap();
        for tab in &mut self.tabs {
            tab.runtime.set_wrap(wrap);
        }
        self.save_settings(false)
    }

    fn save_settings(&mut self, reset: bool) -> Task<Message> {
        if !self.settings_writable {
            self.notice = Some(SETTINGS_UNWRITABLE.into());
            return Task::none();
        }
        // Preference changes are low frequency. One ordered atomic write avoids
        // competing snapshots overwriting newer values.
        preference_task(self.capture_settings(reset))
    }

    /// Captures the settings to write; `reset` marks a Reset all, which
    /// replaces the file whole.
    fn capture_settings(&mut self, reset: bool) -> PreferenceSave {
        if reset {
            self.settings_resets += 1;
        }
        let write = self.settings_write();
        self.capture_preference(PreferenceWrite::Settings(write))
    }

    fn settings_write(&self) -> SettingsWrite {
        SettingsWrite {
            settings: self.settings.clone(),
            resets: self.settings_resets,
        }
    }

    fn set_language_server_assistance(&mut self, enabled: bool) -> Task<Message> {
        if self.language_server_assistance == enabled {
            return Task::none();
        }
        self.language_server_assistance = enabled;
        let ids: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
        let mut tasks = Vec::new();
        if enabled {
            for id in ids {
                self.tab_mut(id).unwrap().runtime.resync_lsp();
                tasks.push(self.drain(id));
            }
        } else {
            for id in ids {
                self.close_document(id);
            }
            // No server will report on any open file, a Reload's included.
            for tab in &mut self.tabs {
                tab.problems_shown = false;
                tab.lsp_path = None;
            }
            // Re-enabling assistance waits for these outgoing processes before
            // launching replacements under a new admission cap.
            let predecessor = self.lsp.begin_shutdown();
            self.lsp = LspManager::new(self.settings.language_servers.clone())
                .with_lifecycle(
                    self.settings.lsp_idle_timeout_seconds,
                    self.settings.lsp_max_sessions,
                )
                .after_shutdown(predecessor);
            tasks.push(self.lsp_next());
        }
        if self.settings_writable {
            let settings = self.settings_write();
            tasks.push(preference_task(self.capture_preference(
                PreferenceWrite::Assistance { settings, enabled },
            )));
        } else {
            self.notice = Some(
                "Repair the settings file before saving the language-server assistance preference."
                    .into(),
            );
        }
        Task::batch(tasks)
    }

    fn close_notices(&mut self) -> Task<Message> {
        if !self.notices_open {
            return Task::none();
        }
        self.notices_open = false;
        self.resume_pending_files()
    }

    /// Closes the notices as Escape and their Close control do: back on the
    /// control that opened them.
    fn dismiss_notices(&mut self, opener: widget::Id) -> Task<Message> {
        if !self.notices_open {
            return Task::none();
        }
        Task::batch([
            self.close_notices(),
            cagents_ui_kit::ui_controls::return_focus(opener).map(cosmic::Action::App),
        ])
    }

    /// Whether there is a notice to show and dismiss.
    fn has_notices(&self) -> bool {
        self.notice.is_some() || self.tabs.iter().any(|tab| tab.lsp_error.is_some())
    }

    /// The last notice cleared on its own while the popover was open, which
    /// takes "Dismiss notices" away with it. The keyboard on it would be left
    /// nowhere, so the popover's close button, where opening it puts the
    /// keyboard, takes it; focus already elsewhere, such as in the editor,
    /// stays there.
    fn keep_focus_in_emptied_notices(&self, had_notices: bool) -> Task<Message> {
        if !(had_notices && self.notices_open && !self.has_notices()) {
            return Task::none();
        }
        cagents_ui_kit::workspace_widget::focus_if_unheld(widget::Id::new(NOTICES_CLOSE_ID))
            .map(cosmic::Action::App)
    }

    fn notices_control(&self) -> Option<Element<'_, Message>> {
        let has_notices = self.has_notices();
        if !has_notices && !self.notices_open {
            return None;
        }
        let anchor = icon_button(
            if has_notices {
                Icon::Warning
            } else {
                Icon::Info
            },
            if has_notices {
                "Notices — errors need attention"
            } else {
                "Notices"
            },
        )
        .id(widget::Id::new(NOTICES_CONTROL_ID))
        .selected(self.notices_open)
        .on_press_maybe((self.notices_open || !self.modal_open()).then_some(Message::Notices));
        let content = self.notices_open.then(|| {
            let mut details = Vec::new();
            if let Some(notice) = &self.notice {
                details.push(widget::text::title4("Editor notice").into());
                details.push(
                    widget::text::body(notice)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                );
            }
            for tab in &self.tabs {
                if let Some(error) = &tab.lsp_error {
                    details.push(
                        widget::text::title4(format!("Language-server error: {}", tab.title))
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .into(),
                    );
                    details.push(
                        widget::text::body(error)
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .into(),
                    );
                }
            }
            if !has_notices {
                details.push(widget::text::body("No notices.").into());
            }
            widget::column::with_children(vec![
                widget::row::with_children(vec![
                    widget::text::title3("Notices").width(Length::Fill).into(),
                    icon_button(Icon::Close, "Close notices")
                        .chord(Some("Escape"))
                        .on_press(Message::DismissNotices(widget::Id::new(NOTICES_CONTROL_ID)))
                        .id(widget::Id::new(NOTICES_CLOSE_ID))
                        .into(),
                ])
                .align_y(iced::Alignment::Center)
                .into(),
                widget::scrollable(
                    widget::column::with_children(details)
                        .spacing(10)
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                )
                .id(widget::Id::new("ceditor.notices.details"))
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(280)
                .into(),
            ])
            // A notice that clears itself while the popover is open leaves
            // nothing to dismiss, so the command goes rather than greying out.
            .push_maybe(has_notices.then(|| {
                ui_controls::button::secondary("Dismiss notices").on_press(Message::Dismiss)
            }))
            .spacing(12)
            .padding(10)
            .width(420)
            .into()
        });
        Some(popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            cagents_ui_kit::ui_controls::Close::new(
                Message::CloseNotices,
                widget::Id::new(NOTICES_CONTROL_ID),
                Message::DismissNotices,
            ),
        ))
    }

    /// Colours every tab's code in the palette the settings resolve to, and
    /// asks again for the comparison on screen so it is not left empty until
    /// the next refresh.
    fn recolour_code(&mut self) -> Task<Message> {
        let theme = self.settings.syntax_theme();
        Task::batch(
            self.tabs
                .iter_mut()
                .map(|tab| {
                    tab.runtime.set_syntax_theme(theme);
                    tab.review.set_syntax_theme(theme);
                    repository_task(tab.runtime.refresh_diff_presentation(tab.id))
                })
                .collect::<Vec<_>>(),
        )
    }

    fn appearance(&mut self) -> Task<Message> {
        let theme =
            cagents_ui_kit::theme::resolve_theme(self.settings.app_theme, self.core.system_theme());
        let documents = self.retone_documents(&theme);
        Task::batch([
            cosmic::command::set_theme(theme),
            documents,
            Task::done(cosmic::Action::Cosmic(cosmic::app::Action::ScaleFactor(
                self.settings.ui_scale,
            ))),
        ])
    }

    /// Re-renders every open document page for `theme`.
    ///
    /// A page's colours are rasterized into it, so the shell changing from
    /// light to dark leaves exactly the glaring white sheet the adapted tone
    /// exists to prevent until the page is rendered again. The theme is
    /// passed rather than read from the global, because the global is set by
    /// the command this is issued alongside and a page rendered for the
    /// outgoing theme would be no better than not rendering one at all.
    fn retone_documents(&mut self, theme: &cosmic::Theme) -> Task<Message> {
        Task::batch(
            self.tabs
                .iter_mut()
                .map(|tab| repository_task(tab.runtime.retone_document(tab.id, theme)))
                .collect::<Vec<_>>(),
        )
    }

    /// Renders the open document pages again for the theme now in force.
    ///
    /// The theme is read from the global here, which is the one case where
    /// that is the right source: the shell's change has already been applied
    /// to it by the time anything asks this.
    fn flush_document_tone(&mut self) -> Task<Message> {
        if !std::mem::take(&mut self.document_tone_stale) {
            return Task::none();
        }
        let theme = cosmic::theme::active();
        self.retone_documents(&theme)
    }

    /// Notices that the shell went from light to dark, or back.
    ///
    /// This watches the same configuration libcosmic watches, because the
    /// hook libcosmic offers for it hands back a task that libcosmic itself
    /// then discards on the path a light or dark flip actually takes.
    fn document_tone_subscription(&self) -> Subscription<Message> {
        self.core
            .watch_config::<cosmic::cosmic_theme::ThemeMode>(cosmic::cosmic_theme::THEME_MODE_ID)
            .map(|_| Message::DocumentToneStale)
    }

    fn can_refresh_visible(&self) -> bool {
        self.window_focused && !self.modal_open() && !self.exiting && self.current().is_some()
    }

    /// Whether the pull requests panel, with its list or review, is shown.
    fn reviewing(&self) -> bool {
        self.sidebar_open && self.sidebar_panel == WorktreePanel::PullRequests
    }

    fn refresh_visible(&mut self) -> Task<Message> {
        if !self.can_refresh_visible() {
            return Task::none();
        }
        let id = self.active.unwrap();
        let tab = self.tab_mut(id).unwrap();
        let files = repository_task(tab.runtime.refresh_visible(id));
        let review = if self.reviewing() {
            self.handle_review(
                id,
                pull_request_review::Action::RefreshIfDue(std::time::Instant::now()),
            )
        } else {
            Task::none()
        };
        Task::batch([files, review, self.refresh_snapshot(id, false)])
    }

    fn watches_review_requests(&self) -> bool {
        self.tabs
            .iter()
            .any(|tab| tab.review.review_request_repository().is_some())
    }

    /// The review tick slows while the window is in the background, and
    /// `time::every` waits a full interval before its first tick, so a
    /// returning user gets one read pass now instead of after the next tick.
    fn review_requests_focus_regained(&mut self) -> Task<Message> {
        if !self.watches_review_requests() {
            return Task::none();
        }
        self.update_review_requests(pull_request_review::request_ui::monitor::Action::Tick)
    }

    fn update_review_requests(
        &mut self,
        action: pull_request_review::request_ui::monitor::Action,
    ) -> Task<Message> {
        let repositories = self
            .tabs
            .iter()
            .filter_map(|tab| tab.review.review_request_repository().cloned())
            .collect::<Vec<_>>();
        let task = self
            .review_requests
            .update_observing(
                action,
                repositories,
                cagents::notifications::Application::Ceditor,
            )
            .map(Message::ReviewRequests)
            .map(cosmic::Action::App);
        let report = self.report_review_requests();
        for tab in &mut self.tabs {
            tab.review
                .sync_review_requests(self.review_requests.snapshots());
        }
        Task::batch([task, report])
    }

    fn refresh(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let files = repository_task(tab.runtime.refresh_after_mutation(id));
        Task::batch([files, self.refresh_snapshot(id, true)])
    }

    fn refresh_snapshot(&mut self, id: CardId, force: bool) -> Task<Message> {
        let Some(tab) = self.tab_mut(id).filter(|tab| tab.git) else {
            return Task::none();
        };
        if tab.snapshot_loading {
            tab.snapshot_refresh_pending |= force;
            return Task::none();
        }
        tab.snapshot_loading = true;
        let root = tab.runtime.descriptor.worktree.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                RepositoryService::system("git")
                    .snapshot(&root, &CancellationToken::default())
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::Snapshot(id, result)
        })
    }

    /// Hands a link to the desktop's opener. The exit status comes back as a
    /// notice because the shell has no browser of its own.
    fn open_external_link(uri: String) -> Task<Message> {
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let status = std::process::Command::new("xdg-open").arg(uri).status()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!(
                        "Link opener exited with {status}"
                    )))
                }
            })
            .await;
            Message::SettingsSaved(
                result
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string())),
            )
        })
    }

    /// Routes one review action to a tab and carries out what the review
    /// asks of the shell: which committed file the tab's runtime shows, and
    /// which link to open.
    fn handle_review(&mut self, id: CardId, action: pull_request_review::Action) -> Task<Message> {
        if self.modal_open() && !action.allowed_while_modal() {
            return Task::none();
        }
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let action = match action {
            pull_request_review::Action::Select(number) => match tab.review.listed_target(number) {
                Some(target) => pull_request_review::Action::Open(target),
                None => return Task::none(),
            },
            action => action,
        };
        let updated = tab
            .review
            .update(action)
            .map(move |action| Message::PullRequestReview(id, action))
            .map(cosmic::Action::App);
        Task::batch([updated, self.apply_review_effects(id)])
    }

    /// Carries out what a tab's review asked of the shell since the last
    /// drain. Every path that drives the review ends here, including the
    /// re-sourcing a snapshot triggers, so nothing waits in the outbox for
    /// the next keystroke.
    fn apply_review_effects(&mut self, id: CardId) -> Task<Message> {
        self.invalidate_stale_checkout();
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        let mut checkout_target = None;
        let mut checkout_open = None;
        for effect in tab.review.take_effects() {
            match effect {
                pull_request_review::Effect::OpenFile {
                    path,
                    old_path,
                    basis,
                } => tasks.push(repository_task(tab.runtime.update(
                    RepositoryAction::OpenCommittedFile {
                        card: id,
                        path,
                        old_path,
                        basis,
                    },
                ))),
                pull_request_review::Effect::NextChange => tasks.push(repository_task(
                    tab.runtime
                        .update(RepositoryAction::NextChange { card: id }),
                )),
                pull_request_review::Effect::PreviousChange => tasks.push(repository_task(
                    tab.runtime
                        .update(RepositoryAction::PreviousChange { card: id }),
                )),
                pull_request_review::Effect::CloseFile => tasks.push(repository_task(
                    tab.runtime
                        .update(RepositoryAction::BackToFiles { card: id }),
                )),
                pull_request_review::Effect::RevealFileDiscussion => tasks.push(repository_task(
                    tab.runtime
                        .update(RepositoryAction::RevealDiffTop { card: id }),
                )),
                pull_request_review::Effect::OpenUrl(url) => {
                    tasks.push(Self::open_external_link(url.to_string()));
                }
                // The shell keeps no session state for the review, so the
                // selection has nothing to update here.
                pull_request_review::Effect::SelectionChanged(_) => {}
                pull_request_review::Effect::Checkout(target) => checkout_target = Some(target),
                pull_request_review::Effect::OpenCheckout(path) => checkout_open = Some(path),
            }
        }
        if let Some(target) = checkout_target {
            self.begin_review_checkout(id, target);
        }
        if let Some(path) = checkout_open {
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            tasks.push(Self::open(path, self.selection_epoch));
        }
        Task::batch(tasks)
    }

    /// Gives the keyboard to the active tab's document: its buffer in Edit,
    /// or its rendered preview, which pages from the keyboard.
    fn focus_active_editor(&self) -> Task<Message> {
        let Some(id) = self.active else {
            return Task::none();
        };
        self.tab(id).map_or_else(Task::none, |tab| {
            tab.runtime.focus_content(id).map(cosmic::Action::App)
        })
    }

    fn find_is_open(&self) -> bool {
        self.current().is_some_and(|tab| tab.runtime.find_is_open())
    }

    /// The shared query widget owns Return using actual native focus; the
    /// shell only routes Find commands that remain outside native inputs.
    fn handle_find_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        let tab = self.current()?;
        if !tab.runtime.find_is_open() {
            return None;
        }
        let card = tab.id;
        let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return None;
        }
        let action = match key {
            keyboard::key::Named::Escape if !captured => RepositoryAction::CloseFind { card },
            keyboard::key::Named::F3 => {
                if modifiers.shift() {
                    RepositoryAction::FindPrevious { card }
                } else {
                    RepositoryAction::FindNext { card }
                }
            }
            _ => return None,
        };
        Some(self.update(Message::Repository(action)))
    }

    /// The keys the quick-open palette owns.
    ///
    /// Quick open counts as a modal, which blocks the shortcut table, so this
    /// runs before that guard. Held arrows repeat, as in any result list.
    fn handle_quick_open_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed { key, .. } = event else {
            return None;
        };
        // The palette's own chords switch between files and lines, or close
        // it, while it holds the keyboard.
        match self.pressed_shortcut(event) {
            Some(EditorShortcut::QuickOpen) => return Some(self.update(Message::QuickOpen)),
            Some(EditorShortcut::GoToLine) => return Some(self.update(Message::GoToLine)),
            _ => {}
        }
        match key {
            keyboard::Key::Named(keyboard::key::Named::ArrowDown) => {
                Some(self.update(Message::QuickOpenNext))
            }
            keyboard::Key::Named(keyboard::key::Named::ArrowUp) => {
                Some(self.update(Message::QuickOpenPrevious))
            }
            keyboard::Key::Named(keyboard::key::Named::Enter) => {
                Some(self.update(Message::QuickOpenActivate))
            }
            _ => None,
        }
    }

    fn stage(&mut self, id: CardId, stage: bool) -> Task<Message> {
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let Some(selection) = tab.runtime.selected_staging_selection(stage) else {
            return Task::none();
        };
        self.stage_selection(id, stage, vec![selection])
    }

    fn stage_hunk(
        &mut self,
        id: CardId,
        hunk: &cagents_ui_kit::diff_view::HunkRef,
        stage: bool,
    ) -> Task<Message> {
        let Some(staging) = self
            .tab(id)
            .and_then(|tab| tab.runtime.hunk_staging(hunk, stage))
        else {
            return Task::none();
        };
        let request = match staging {
            HunkStaging::File(selection) => {
                return self.stage_selection(id, stage, vec![selection]);
            }
            HunkStaging::Patch(request) => request,
        };
        let kind = if stage {
            MutationKind::Stage
        } else {
            MutationKind::Unstage
        };
        if self.begin_mutation(id, kind).is_none() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                Index::new(&RepositoryService::system("git"))
                    .apply_index_patch(&request, &CancellationToken::default())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
            Message::Mutation(id, result)
        })
    }

    /// A worktree may have several file tabs. Guard and refresh all of them,
    /// including unsaved buffers that are not currently visible.
    fn begin_mutation(&mut self, id: CardId, kind: MutationKind) -> Option<PathBuf> {
        let tab = self.tab(id)?;
        if !tab.git {
            return None;
        }
        let root = tab.runtime.descriptor.worktree.clone();
        if self.tabs.iter().any(|tab| {
            tab.runtime.descriptor.worktree == root
                && (tab.mutation.is_some() || tab.runtime.blocks_navigation())
        }) {
            self.notice = Some("Save open files and wait for pending Git operations before changing this worktree.".into());
            return None;
        }
        for tab in &mut self.tabs {
            if tab.runtime.descriptor.worktree == root {
                tab.mutation = Some(kind);
                tab.runtime.index_mutation_started();
                if let Some(source) = tab.sidebar.source_control.as_mut() {
                    source.set_mutation(Some(kind));
                }
            }
        }
        Some(root)
    }

    fn finish_mutation(&mut self, id: CardId, notice: Option<String>) -> Task<Message> {
        self.notice = notice;
        let Some(root) = self
            .tab(id)
            .map(|tab| tab.runtime.descriptor.worktree.clone())
        else {
            return Task::none();
        };
        let mut affected = Vec::new();
        for tab in &mut self.tabs {
            if tab.runtime.descriptor.worktree == root {
                tab.mutation = None;
                tab.runtime.index_mutation_finished();
                if let Some(source) = tab.sidebar.source_control.as_mut() {
                    source.set_mutation(None);
                }
                affected.push(tab.id);
            }
        }
        let mut tasks = affected
            .into_iter()
            .map(|id| self.refresh(id))
            .collect::<Vec<_>>();
        if self.close_confirmed
            && let Some(closing) = self.closing
            && self
                .tab(closing)
                .is_some_and(|tab| tab.mutation.is_none() && !tab.runtime.blocks_navigation())
        {
            tasks.push(self.request_close(closing));
        }
        Task::batch(tasks)
    }
    fn stage_selection(
        &mut self,
        id: CardId,
        stage: bool,
        selection: Vec<PathSelection>,
    ) -> Task<Message> {
        if selection.is_empty() {
            return Task::none();
        }
        let kind = if stage {
            MutationKind::Stage
        } else {
            MutationKind::Unstage
        };
        let Some(root) = self.begin_mutation(id, kind) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let refused = selection.clone();
            let result = tokio::task::spawn_blocking(move || {
                let service = RepositoryService::system("git");
                let token = CancellationToken::default();
                if stage {
                    Index::new(&service).stage(
                        &StageRequest {
                            worktree: root,
                            selection,
                        },
                        &token,
                    )
                } else {
                    Index::new(&service).unstage(
                        &UnstageRequest {
                            worktree: root,
                            selection,
                        },
                        &token,
                    )
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
            match result {
                Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::ConflictMarkers { paths },
                }) => Message::StageNeedsConfirmation(id, refused, paths),
                result => Message::Mutation(id, result),
            }
        })
    }

    /// Runs one Changes-panel command that reports a [`MutationOutcome`].
    fn git_command(
        &mut self,
        id: CardId,
        kind: MutationKind,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<MutationOutcome, RepositoryError>
        + Send
        + 'static,
    ) -> Task<Message> {
        self.git_command_reporting(id, kind, run, move |result| Message::Mutation(id, result))
    }

    /// A Git step that may commit the tab's draft, `submitted`: the draft
    /// is settled once the step is applied, as a commit's is.
    fn git_step(
        &mut self,
        id: CardId,
        kind: MutationKind,
        submitted: String,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<MutationOutcome, RepositoryError>
        + Send
        + 'static,
    ) -> Task<Message> {
        self.git_command_reporting(id, kind, run, move |result| {
            Message::Stepped(id, submitted, result)
        })
    }

    fn git_command_reporting(
        &mut self,
        id: CardId,
        kind: MutationKind,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<MutationOutcome, RepositoryError>
        + Send
        + 'static,
        report: impl FnOnce(Result<MutationOutcome, String>) -> Message + Send + 'static,
    ) -> Task<Message> {
        let Some(root) = self.begin_mutation(id, kind) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || run(&RepositoryService::system("git"), &root))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()));
            report(result)
        })
    }
}

impl Application for Editor {
    type Executor = cosmic::executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = crate::APPLICATION_ID;

    fn init(mut core: Core, flags: Flags) -> (Self, Task<Message>) {
        core.window.border_padding = Some(0);
        // Before any system theme is applied, so the desktop's theme takes the
        // same attention tone and component states as the stock ones.
        cosmic::theme::adjust_system_themes(cagents_ui_kit::theme::shell_palette);
        // This load creates and validates the private configuration directory
        // that every later preference write assumes exists. It is the only
        // place that happens: doing it again from a navigation-state save went
        // through the shared settings writer, which migrated settings.toml as
        // a side effect of reading it.
        let (settings, mut notice, settings_writable) = match settings::load(&flags.settings_path) {
            Ok(settings) => (settings, None, true),
            Err(error) => (AppSettings::default(), Some(error.to_string()), false),
        };
        let mut saved_session = crate::preferences::load_session(&flags.settings_path)
            .unwrap_or_else(|error| {
                notice = Some(error);
                crate::preferences::Session::default()
            });
        if settings_writable && let Some(directory) = untitled_directory(&flags.settings_path) {
            migrate_untitled_names(&directory, &mut saved_session.paths);
        }
        let language_server_assistance =
            crate::preferences::load_language_server_assistance(&flags.settings_path)
                .unwrap_or_else(|error| {
                    notice = Some(error);
                    false
                });
        let shortcuts =
            crate::preferences::load_shortcuts(&flags.settings_path).unwrap_or_else(|error| {
                notice = Some(match notice.take() {
                    Some(previous) => format!("{previous}\n{error}"),
                    None => error,
                });
                crate::preferences::EditorShortcuts::default()
            });
        let shortcut_draft = shortcuts.clone();
        let mut startup_paths = saved_session.startup_paths(flags.paths);
        if startup_paths.is_empty() {
            match std::env::current_dir() {
                Ok(path) => startup_paths.push(crate::preferences::StartupPath {
                    path,
                    focus: true,
                    language: None,
                }),
                Err(error) => {
                    let error = format!("Could not open the current directory: {error}");
                    notice = Some(match notice {
                        Some(previous) => format!("{previous}\n{error}"),
                        None => error,
                    });
                }
            }
        }
        let protection_paths = startup_paths
            .iter()
            .map(|start| start.path.clone())
            .collect::<Vec<_>>();
        if let Err(error) =
            cagents::worktree_cleanup::complete_standalone_editor_protection(&protection_paths)
        {
            notice = Some(format!("Cannot safely open editor folders yet: {error}"));
            startup_paths.clear();
        }
        let lsp = LspManager::new(settings.language_servers.clone())
            .with_lifecycle(settings.lsp_idle_timeout_seconds, settings.lsp_max_sessions);
        let line_height_draft = settings.terminal_line_height.to_string();
        let sidebar_open = saved_session.sidebar_open;
        let mut app = Self {
            core,
            tabs: Vec::new(),
            review_requests: Default::default(),
            notifications: Default::default(),
            active: None,
            selection_epoch: 0,
            settings: settings.clone(),
            shortcuts,
            shortcut_draft,
            settings_category: SettingsCategory::Editing,
            settings_search: String::new(),
            line_height_draft,
            window_size: iced::Size::new(1200.0, 900.0),
            chrome: Default::default(),
            history: History::default(),
            tab_history: cagents_ui_kit::tab_history::TabHistory::default(),
            closed_tabs: tabs::ClosedTabs::default(),
            settings_reset_confirm: false,
            settings_path: flags.settings_path,
            settings_open: false,
            settings_writable,
            quick_open: None,
            quick_open_generation: 0,
            notice,
            clipboard_read_failed: false,
            notices_open: false,
            file_dialog: None,
            checkout_dialog: None,
            checkout_journal: None,
            checkout_history: Vec::new(),
            checkout_history_open: false,
            checkout_error: None,
            closing: None,
            close_confirmed: false,
            exiting: false,
            window_focused: false,
            lsp,
            language_server_assistance,
            next_document: 1,
            operation_recovery: Default::default(),
            restoring_session: !startup_paths.is_empty(),
            saved_session,
            sidebar_open,
            pending_save_as: HashMap::new(),
            opening_saved_notes: HashMap::new(),
            sidebar_transition: None,
            document_tone_stale: false,
            sidebar_panel: WorktreePanel::Files,
            preference_lane: Arc::new(std::sync::Mutex::new(PreferenceLanes {
                applied: [0; PreferenceFile::COUNT],
                settings_base: settings,
                resets_written: 0,
            })),
            preference_generation: 0,
            settings_resets: 0,
        };
        match cagents_ui_kit::notifications_ui::Observer::bind_editor(
            flags.notification_window.clone(),
        ) {
            Ok(mut observer) => {
                if flags.notification_window.is_some()
                    && let Err(error) = observer.start()
                {
                    app.notice = Some(error);
                }
                app.notifications.observer = observer;
            }
            Err(error) => app.notice = Some(format!("Review activation unavailable: {error}")),
        }
        let mut tasks = vec![
            app.notifications
                .observer
                .next()
                .map(|action| Message::Notification(notification_ui::Action::Observed(action)))
                .map(cosmic::Action::App),
            app.appearance(),
            app.lsp_next(),
            app.load_checkout_journal(),
        ];
        tasks.push(app.sync_window_title());
        if !startup_paths.is_empty() {
            tasks.push(Self::restore_session(startup_paths));
        }
        (app, Task::batch(tasks))
    }
    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }
    fn on_close_requested(&self, _: window::Id) -> Option<Message> {
        Some(Message::CloseWindow)
    }
    fn on_app_exit(&mut self) -> Option<Message> {
        Some(Message::CloseWindow)
    }

    /// The shell's own theme changed under us.
    ///
    /// Only the staleness is recorded, never the render: libcosmic discards
    /// whatever this returns when the notice arrives as a theme change rather
    /// than a mode change, so dispatching from here would leave a page
    /// waiting on a render that was never started.
    fn system_theme_update(
        &mut self,
        _keys: &[&'static str],
        _theme: &cosmic::cosmic_theme::Theme,
    ) -> Task<Message> {
        self.document_tone_stale = self.settings.app_theme == AppTheme::System;
        Task::none()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        if let Message::Repository(action) = &message {
            self.retain_repository_operation(action);
        }
        if let Some(notice) = cagents::diagnostics::take_notice() {
            self.notice = Some(match self.notice.take() {
                Some(previous) => format!("{previous}\n{notice}"),
                None => notice.to_owned(),
            });
        }
        self.tab_history.observe(self.active);
        let had_notices = self.has_notices();
        let previous_tabs = (self.active, self.tabs.len());
        let was_refresh_visible = self.can_refresh_visible();
        let was_reviewing = self.reviewing();
        let navigation_changed = matches!(
            &message,
            Message::Navigate(_)
                | Message::Opened(..)
                | Message::OpenedAt(..)
                | Message::DocumentOpened(..)
                | Message::SessionOpened(..)
                | Message::FileResolved(..)
                | Message::FileOperationFinished(..)
                | Message::CancelClose
                | Message::Sidebar(_)
                | Message::Repository(RepositoryAction::BackToFiles { .. })
                | Message::Repository(RepositoryAction::FilesLoaded { .. })
                | Message::NewTab
                | Message::SavedAs(..)
                | Message::NoteSaved(..)
                | Message::Repository(RepositoryAction::ChooseLanguage { .. })
        );
        let task = (|| {
            if self
                .current()
                .is_some_and(|tab| tab.mutation == Some(MutationKind::Discard))
                && matches!(&message, Message::Completion(..))
            {
                return Task::none();
            }
            if self.settings_open
                && let Message::Key(keyboard::Event::KeyPressed { key, modifiers, .. }, _) =
                    &message
                && modifiers.control()
                && !modifiers.shift()
                && !modifiers.alt()
                && !modifiers.logo()
                && matches!(key, keyboard::Key::Character(value) if value.eq_ignore_ascii_case("f"))
            {
                return iced::widget::operation::focus(
                    cagents_ui_kit::settings_widgets::search_id(),
                )
                .map(cosmic::Action::App);
            }
            if let Message::Key(
                keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                },
                captured,
            ) = &message
            {
                if self.pending_discard().is_some() {
                    return self.update(Message::Sidebar(SidebarAction::CancelDiscard));
                }
                if self.pending_git_confirmation().is_some() {
                    return self.update(Message::Sidebar(SidebarAction::CancelGitConfirmation));
                }
                if self.notices_open {
                    return self.dismiss_notices(widget::Id::new(NOTICES_CONTROL_ID));
                }
                if self.file_dialog.is_some() {
                    return self.update(Message::CancelFileOperation);
                }
                if self.checkout_dialog.is_some() || self.checkout_history_open {
                    return self.checkout_action(checkout::Action::Cancel);
                }
                // As its Cancel does; asked on closing, it can stand over Settings.
                if self.closing.is_some() {
                    return self.update(Message::CancelClose);
                }
                if self.quick_open.is_some() {
                    return self.update(Message::CloseQuickOpen);
                }
                // An open menu or a focused field in Settings takes its
                // Escape first; the next one closes Settings.
                if self.settings_open && !*captured {
                    // A pending reset is backed out of before Settings closes.
                    if self.settings_reset_confirm {
                        self.settings_reset_confirm = false;
                        return Task::none();
                    }
                    return self.update(Message::Settings);
                }
                if !*captured && self.find_is_open() {
                    let card = self.active.unwrap();
                    return self.update(Message::Repository(RepositoryAction::CloseFind { card }));
                }
            }
            // Quick open counts as a modal, and the guard below drops every
            // key while a modal is up. A palette whose whole point is staying
            // on the keyboard has to read its own keys first.
            if self.quick_open.is_some()
                && let Message::Key(event, _) = &message
                && let Some(task) = self.handle_quick_open_key(event)
            {
                return task;
            }
            if self.modal_open()
                && !matches!(
                    &message,
                    Message::Sidebar(
                        SidebarAction::ConfirmDiscard { .. }
                            | SidebarAction::CancelDiscard
                            | SidebarAction::ConfirmStageConflictMarkers { .. }
                            | SidebarAction::ConfirmAbortOperation { .. }
                            | SidebarAction::CancelGitConfirmation
                    )
                )
                && matches!(
                    &message,
                    Message::Choose(_)
                        | Message::Select(_)
                        | Message::Navigate(_)
                        | Message::ReorderTab { .. }
                        | Message::CloseTab(_)
                        | Message::Complete
                        | Message::Hover
                        | Message::Completion(..)
                        | Message::Jump(..)
                        | Message::Sidebar(_)
                        | Message::ToggleSidebar
                        | Message::NewTab
                        | Message::Key(_, _)
                )
            {
                return Task::none();
            }
            match message {
                Message::MarkdownFencesReady => Task::none(),
                Message::Notification(action) => self.notification_action(action),
                Message::StartupWindowOpened => {
                    cagents::diagnostics::record(cagents::diagnostics::Event::Ready);
                    let ready = if self.notifications.observer.is_bound() {
                        Ok(())
                    } else {
                        Err("the editor activation listener could not be opened".to_owned())
                    };
                    let _ = cagents::instance::report_ui_startup(&ready);
                    Task::none()
                }
                Message::Checkout(action) => self.checkout_action(action),
                Message::TabStrip(event) => self.tab_strip_event(event),
                Message::WindowResized(window, size) => {
                    if self.core.main_window_id() == Some(window) {
                        self.window_size = size;
                    }
                    Task::none()
                }
                Message::WindowFocused(window, focused) => {
                    let mut review_requests = Task::none();
                    if self.core.main_window_id() == Some(window) {
                        let regained = focused && !self.window_focused;
                        self.window_focused = focused;
                        cagents_ui_kit::ui_controls::animate_activity(focused);
                        if !focused {
                            self.tab_history.finish(self.active);
                        }
                        if regained {
                            review_requests = self.review_requests_focus_regained();
                        }
                    }
                    Task::batch([self.notification_focus(), review_requests])
                }
                Message::RefreshVisible => {
                    // A colour-only theme change reaches the hook but not the
                    // mode watch, so the periodic refresh catches that one.
                    Task::batch([self.refresh_visible(), self.flush_document_tone()])
                }
                Message::DocumentToneStale => {
                    self.document_tone_stale = self.settings.app_theme == AppTheme::System;
                    self.flush_document_tone()
                }
                Message::FileNameChanged(name) => {
                    if let Some(dialog) = self.file_dialog.as_mut().filter(|dialog| !dialog.busy) {
                        dialog.name = name;
                        dialog.error = None;
                    }
                    Task::none()
                }
                Message::SubmitFileOperation => self.submit_file_operation(),
                Message::CancelFileOperation => {
                    if self.file_dialog.as_ref().is_some_and(|dialog| !dialog.busy) {
                        self.file_dialog = None;
                        return self.resume_pending_files();
                    }
                    Task::none()
                }
                Message::FileOperationFinished(result) => self.finish_file_operation(result),
                Message::Choose(folder) => {
                    if self.closing.is_some() {
                        return Task::none();
                    }
                    self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    let selection_epoch = self.selection_epoch;
                    cosmic::task::future(async move {
                        let dialog = cosmic::dialog::file_chooser::open::Dialog::new()
                            .title(if folder { "Open folder" } else { "Open file" });
                        let response = if folder {
                            dialog.open_folder().await
                        } else {
                            dialog.open_file().await
                        };
                        Message::Chosen(selection_epoch, chosen_path(response))
                    })
                }
                Message::Chosen(epoch, Ok(Some(path))) => Self::open(path, epoch),
                Message::DocumentOpened(epoch, fragment, result) => {
                    let opened = match result {
                        Ok(opened) if !self.exiting => opened,
                        Ok(_) => return Task::none(),
                        Err(error) => {
                            self.notice = Some(error);
                            return Task::none();
                        }
                    };
                    let path = opened.file.as_ref().map(|file| opened.root.join(file));
                    let task = self.add(opened, epoch == self.selection_epoch);
                    if epoch != self.selection_epoch {
                        return task;
                    }
                    let owner = path.as_ref().and_then(|path| self.file_owner(path));
                    let visible = owner == self.active && !self.modal_open();
                    let navigation =
                        owner
                            .and_then(|id| self.tab_mut(id))
                            .map_or_else(Task::none, |tab| {
                                tab.pending_fragment = fragment;
                                if visible && tab.runtime.editor_text().is_some() {
                                    tab.pending_fragment.take().map_or_else(
                                        Task::none,
                                        |fragment| {
                                            repository_task(
                                                tab.runtime.preview_fragment(tab.id, &fragment),
                                            )
                                        },
                                    )
                                } else {
                                    Task::none()
                                }
                            });
                    Task::batch([task, navigation])
                }
                Message::Chosen(_, Ok(None)) => Task::none(),
                Message::Chosen(_, Err(error)) | Message::Opened(_, Err(error)) => {
                    self.notice = Some(error);
                    Task::none()
                }
                Message::SessionOpened(epoch, opened) => {
                    if self.exiting {
                        return Task::none();
                    }
                    let mut tasks = Vec::new();
                    let mut failures = Vec::new();
                    for (focus, result) in opened {
                        match result {
                            Ok(opened) => {
                                tasks.push(self.add(opened, focus && epoch == self.selection_epoch))
                            }
                            Err(error) => failures.push(error),
                        }
                    }
                    if !failures.is_empty() {
                        let count = failures.len();
                        self.push_notice(format!(
                            "{count} {} couldn't be opened:\n{}",
                            if count == 1 {
                                "file or folder"
                            } else {
                                "files or folders"
                            },
                            failures.join("\n")
                        ));
                    }
                    self.restoring_session = false;
                    Task::batch(tasks)
                }
                Message::OpenedAt(epoch, placement, Ok(opened)) => {
                    self.add_placed(epoch, placement, opened)
                }
                Message::OpenedAt(_, _, Err(error)) => {
                    self.push_notice(error);
                    Task::none()
                }
                Message::ReopenClosedTab => self.reopen_closed_tab(),
                Message::StepTab(backwards) => {
                    if self.modal_open() {
                        return Task::none();
                    }
                    self.step_tab(backwards)
                }
                Message::GoToTab(index) => {
                    if self.modal_open() {
                        return Task::none();
                    }
                    self.go_to_tab(index)
                }
                Message::Opened(epoch, Ok(opened)) => {
                    if self.exiting {
                        Task::none()
                    } else {
                        self.add(opened, epoch == self.selection_epoch)
                    }
                }
                Message::FileResolved(id, request, result) => {
                    let epoch = self.selection_epoch;
                    let modal = self.modal_open();
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    let Some(pending) = tab
                        .pending_file
                        .as_mut()
                        .filter(|pending| pending.request == request)
                    else {
                        return Task::none();
                    };
                    let origin = pending.origin;
                    if let OpenOrigin::History(_, started) = origin
                        && (started != epoch
                            || modal
                            || (tab.runtime.blocks_navigation() && !pending.awaits_save))
                    {
                        tab.pending_file = None;
                        return Task::none();
                    }
                    match result {
                        Ok(canonical) => pending.canonical = Some(canonical),
                        Err(error) => {
                            tab.pending_file = None;
                            if let OpenOrigin::History(direction, _) = origin {
                                self.history.discard(direction);
                            }
                            self.notice = Some(error);
                        }
                    }
                    self.resume_pending_files()
                }
                Message::Navigate(direction) => self.navigate(direction),
                Message::Select(id) => {
                    Task::batch([self.select_tab(id), self.focus_active_editor()])
                }
                Message::ReorderTab { card, before } => {
                    let order: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
                    let Some(destination) =
                        cagents_ui_kit::reorder::destination(&order, card, before)
                    else {
                        return Task::none();
                    };
                    let source = order.iter().position(|id| *id == card).unwrap();
                    if source == destination {
                        return Task::none();
                    }
                    let tab = self.tabs.remove(source);
                    self.tabs.insert(destination, tab);
                    self.save_session()
                }
                Message::CloseTab(id) => self.request_close(id),
                Message::CloseWindow => {
                    if self.operation_recovery_pending() {
                        self.notice = Some("Finish or resolve retained file operations before closing this window.".into());
                        return Task::none();
                    }
                    if self
                        .checkout_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.busy())
                    {
                        self.notice =
                            Some("Cancel or finish the worktree operation before closing.".into());
                        return Task::none();
                    }
                    // Shutdown removes runtime tabs to honor dirty-buffer guards;
                    // keep the user's pre-shutdown tab order and selection.
                    self.save_session_now();
                    if self.file_dialog.as_ref().is_some_and(|dialog| dialog.busy) {
                        self.exiting = true;
                        return Task::none();
                    }
                    self.file_dialog = None;
                    for tab in &mut self.tabs {
                        tab.navigation.apply(&SidebarAction::CancelDiscard);
                    }
                    self.settings_open = false;
                    self.notices_open = false;
                    self.exiting = true;
                    self.continue_exit()
                }
                Message::SaveClose => {
                    let Some(card) = self.closing.filter(|id| {
                        self.tab(*id)
                            .is_some_and(|tab| tab.runtime.can_save() || self.tab_is_untitled(tab))
                    }) else {
                        return Task::none();
                    };
                    if let Some(close) = self.opening_saved_notes.get_mut(&card) {
                        // Already saved, and about to open there: close it
                        // instead.
                        *close = true;
                        return Task::none();
                    }
                    if self.tab(card).is_some_and(|tab| self.tab_is_untitled(tab)) {
                        // Only a saved file closes the note: an autosave
                        // while the chooser is up, or cancelling it, leaves
                        // the prompt as it was.
                        let task = self.save_as(card);
                        if let Some(pending) = self.pending_save_as.get_mut(&card) {
                            pending.close = true;
                        }
                        return task;
                    }
                    self.close_confirmed = true;
                    self.update(Message::Repository(RepositoryAction::Save {
                        card,
                        overwrite: false,
                    }))
                }
                Message::DiscardClose => {
                    if let Some(id) = self.closing {
                        let untitled = self.tab(id).is_some_and(|tab| self.tab_is_untitled(tab));
                        if let Some(close) =
                            self.opening_saved_notes.get_mut(&id).filter(|_| untitled)
                        {
                            // Its file is already written: close the note
                            // rather than reopen it as that file.
                            *close = true;
                            return Task::none();
                        }
                        if untitled {
                            if let Some(tab) = self.tab_mut(id)
                                && tab.mutation.is_none()
                            {
                                let _ = tab.runtime.abandon_unsaved_changes();
                            }
                            self.close_confirmed = true;
                            return self.request_close(id);
                        }
                        if self.tab_mut(id).is_some_and(|tab| {
                            tab.mutation.is_none() && tab.runtime.abandon_unsaved_changes()
                        }) {
                            return self.request_close(id);
                        }
                    }
                    Task::none()
                }
                Message::ConfirmClose => {
                    if let Some(id) = self.closing.filter(|id| {
                        self.tab(*id).is_some_and(|tab| {
                            tab.mutation.is_none() && !tab.runtime.blocks_navigation()
                        })
                    }) {
                        return self.request_close(id);
                    }
                    Task::none()
                }
                Message::CancelClose => {
                    self.closing = None;
                    self.close_confirmed = false;
                    self.exiting = false;
                    self.resume_pending_files()
                }
                Message::Reaped => iced::exit().map(cosmic::Action::App),
                Message::ResolvedDiffBasis { card, basis } => {
                    let task = self.tab_mut(card).map_or_else(Task::none, |tab| {
                        repository_task(
                            tab.runtime
                                .update(RepositoryAction::ApplyDiffBasis { card, basis }),
                        )
                    });
                    Task::batch([task, self.drain(card)])
                }
                Message::Repository(RepositoryAction::Review { card, action }) => {
                    self.handle_review(card, action)
                }
                Message::OperationRecovery(action) => {
                    let task = self
                        .operation_recovery
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .update(action);

                    let mut tasks = vec![
                        task.map(Message::OperationRecovery)
                            .map(cosmic::Action::App),
                    ];
                    for tab in &mut self.tabs {
                        tasks.push(repository_task(
                            tab.runtime.reconcile_operation_recovery(tab.id),
                        ));
                    }
                    Task::batch(tasks)
                }
                Message::Repository(action) => {
                    if matches!(
                        &action,
                        RepositoryAction::Save { .. } | RepositoryAction::AutoSaveDue { .. }
                    ) && !self.prepare_editor_save(action.card())
                    {
                        if let RepositoryAction::AutoSaveDue {
                            identity,
                            revision,
                            ticket,
                        } = &action
                            && let Some(tab) = self.tab_mut(identity.card)
                        {
                            tab.runtime
                                .retire_auto_save_due(identity, *revision, *ticket);
                        }
                        return self.settle_awaited_save(action.card(), true);
                    }

                    if let RepositoryAction::DiffAnnotations {
                        identity,
                        review_revision,
                        ..
                    } = &action
                        && self
                            .tab(identity.card)
                            .is_none_or(|tab| tab.review.annotation_revision() != *review_revision)
                    {
                        return Task::none();
                    }
                    let id = action.card();
                    if (self.modal_open()
                        || self
                            .tab(id)
                            .is_some_and(|tab| tab.mutation == Some(MutationKind::Discard)))
                        && !repository_action_allowed_while_modal(&action)
                    {
                        return Task::none();
                    }
                    if let RepositoryAction::Save { card, .. } = &action
                        && self.tab(*card).is_some_and(|tab| self.tab_is_untitled(tab))
                    {
                        let card = *card;
                        // Chosen from the file actions, which the chooser
                        // replaces.
                        let close = self.tab_mut(card).map_or_else(Task::none, |tab| {
                            repository_task(
                                tab.runtime
                                    .update(RepositoryAction::CloseToolbarOverflow { card }),
                            )
                        });
                        return Task::batch([close, self.save_as(card)]);
                    }
                    if let RepositoryAction::DirectorySearchLoaded {
                        generation,
                        query,
                        result,
                        ..
                    } = action
                    {
                        let Some(tab) = self.tab_mut(id) else {
                            return Task::none();
                        };
                        if generation != tab.runtime.file_search_generation() {
                            return Task::none();
                        }
                        if let Some(source) = tab.sidebar.source_control.as_mut() {
                            source.set_file_search(match result {
                                Ok(found) => SourceControlModel::file_search_results(query, &found),
                                Err(message) => FileSearch::Failed { query, message },
                            });
                        }
                        return Task::none();
                    }
                    if let RepositoryAction::OpenFile { path, .. } = action {
                        return self.request_file(id, path);
                    }
                    if let RepositoryAction::StageSelected { stage, .. } = action {
                        return self.stage(id, stage);
                    }
                    if let RepositoryAction::StageHunk { hunk, stage, .. } = &action {
                        return self.stage_hunk(id, hunk, *stage);
                    }
                    if let RepositoryAction::RefreshFiles { .. } = action {
                        return self.refresh(id);
                    }
                    if let RepositoryAction::MarkdownLink { uri, .. } = &action {
                        let Some(source) = self.tab(id).and_then(|tab| {
                            tab.runtime
                                .selected_path()
                                .map(|path| tab.runtime.descriptor.worktree.join(path))
                        }) else {
                            return Task::none();
                        };
                        let uri = match cagents::document_link::resolve(&source, uri) {
                            Ok(cagents::document_link::DocumentLink::External(url)) => {
                                url.to_string()
                            }
                            Ok(cagents::document_link::DocumentLink::Local { path, fragment }) => {
                                self.selection_epoch = self.selection_epoch.wrapping_add(1);
                                let epoch = self.selection_epoch;
                                // Markdown-to-Markdown navigation stays in the preview, including
                                // fragmentless links. New tabs preserve the source's unsaved edits.
                                let fragment = Some(fragment.unwrap_or_default());
                                return cosmic::task::future(async move {
                                    let result = tokio::task::spawn_blocking(move || {
                                        let mut opened = Self::resolve_open(path.clone())?;
                                        if path.is_dir() {
                                            let directory = path
                                                .canonicalize()
                                                .map_err(|error| error.to_string())?;
                                            if directory != opened.root {
                                                opened.root = directory;
                                                opened.snapshot = None;
                                            }
                                        }
                                        Ok(opened)
                                    })
                                    .await
                                    .map_err(|error| error.to_string())
                                    .and_then(|result| result);
                                    Message::DocumentOpened(epoch, fragment, result)
                                });
                            }
                            Err(error) => {
                                self.notice = Some(error);
                                return Task::none();
                            }
                        };
                        return Self::open_external_link(uri);
                    }
                    let find_preferences_changed = matches!(
                        &action,
                        RepositoryAction::FindOptionsChanged { .. }
                            | RepositoryAction::PreserveCaseChanged { .. }
                    );
                    let basis_resolved =
                        matches!(action, RepositoryAction::DiffBasisResolved { .. });
                    let loaded = matches!(action, RepositoryAction::FilesLoaded { .. });
                    let background_loaded =
                        matches!(action, RepositoryAction::DocumentReloaded { .. });
                    let focus_loaded = matches!(
                        action,
                        RepositoryAction::FileLoaded { .. }
                            | RepositoryAction::FileLoadedAt { .. }
                            | RepositoryAction::DocumentReloaded { .. }
                    ) && self.active == Some(id)
                        && !self.modal_open();
                    let saved = matches!(
                        action,
                        RepositoryAction::SaveFinished { .. }
                            | RepositoryAction::RetainedSaveFinished { .. }
                    );
                    let back_to_files = matches!(action, RepositoryAction::BackToFiles { .. });
                    let previous = self
                        .current()
                        .filter(|tab| {
                            back_to_files && tab.id == id && tab.runtime.selected_path().is_some()
                        })
                        .map(Tab::location);
                    let untitled = self.tab(id).is_some_and(|tab| self.tab_is_untitled(tab));
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    let restoring_reload = tab.runtime.retains_reload_buffer();
                    // A watched retry can finish a provisional explicit Reload.
                    // Ordinary automatic reloads never request foreground focus.
                    let focus_loaded = focus_loaded && (!background_loaded || restoring_reload);
                    let listing_changed = matches!(
                        &action,
                        RepositoryAction::FilesLoaded { result: Ok(_), .. }
                            | RepositoryAction::DirectoryListed { result: Ok(_), .. }
                    );
                    let task = tab
                        .runtime
                        .update(action)
                        .map(move |action| match action {
                            RepositoryAction::ApplyDiffBasis { card, basis } if basis_resolved => {
                                Message::ResolvedDiffBasis { card, basis }
                            }
                            action => Message::Repository(action),
                        })
                        .map(cosmic::Action::App);
                    let mut tasks = vec![task];
                    if focus_loaded
                        && tab.runtime.editor_text().is_some()
                        && let Some(fragment) = tab.pending_fragment.take()
                    {
                        tasks.push(repository_task(tab.runtime.preview_fragment(id, &fragment)));
                    }
                    if listing_changed
                        && !tab.git
                        && let Some(key) = tab.navigation.active_worktree().cloned()
                    {
                        let search = tab
                            .sidebar
                            .source_control
                            .as_ref()
                            .map(|source| source.file_search.clone())
                            .unwrap_or_default();
                        let mut model = untitled_title(
                            SourceControlModel::directory_listing(
                                key,
                                std::sync::Arc::new(FolderListing {
                                    files: tab.runtime.listed_files().to_vec(),
                                    ..FolderListing::default()
                                }),
                            ),
                            untitled,
                        );
                        model.set_file_search(search);
                        tab.sidebar.source_control = Some(model);
                    }
                    if back_to_files && tab.runtime.selected_path().is_none() {
                        tab.show_folder();
                    }
                    if loaded {
                        tab.files_loaded = true;
                        if !tab.git {
                            let expanded: Vec<_> = tab
                                .navigation
                                .expanded_directory_paths()
                                .map(|path| path.as_path().to_path_buf())
                                .collect();
                            for path in expanded {
                                tasks.push(repository_task(tab.runtime.list_directory(id, path)));
                            }
                        }
                    }
                    if focus_loaded {
                        if restoring_reload {
                            if let Some(target) = tab.runtime.loaded_focus_target(id) {
                                tasks.push(workspace_widget::focus_after_loading(
                                    cagents_ui_kit::repository_widget::editor_focus_id(id),
                                    target,
                                ));
                            }
                        } else {
                            tasks.push(tab.runtime.focus_content(id).map(cosmic::Action::App));
                        }
                    }
                    if let Some(previous) = previous
                        && tab.runtime.selected_path().is_none()
                    {
                        self.history.depart(previous, None);
                    }
                    if find_preferences_changed {
                        let (options, preserve) = self.tab(id).unwrap().runtime.find_preferences();
                        self.settings.editor_find_options = options;
                        self.settings.editor_replace_preserve_case = preserve;
                        for tab in &mut self.tabs {
                            tasks.push(repository_task(
                                tab.runtime
                                    .update_find_preferences(tab.id, options, preserve),
                            ));
                        }
                        tasks.push(self.save_settings(false));
                    }
                    tasks.push(self.drain(id));
                    if loaded || saved {
                        tasks.push(self.resume_pending_files());
                    }
                    if saved
                        && self
                            .tab(id)
                            .is_some_and(|tab| tab.close_when_saved && !tab.runtime.is_saving())
                    {
                        // The close the save was started for. A failed save
                        // asks what to do, with its error.
                        tasks.push(self.settle_awaited_save(id, false));
                    } else if saved {
                        tasks.push(self.settle_awaited_save(id, false));
                        if self.close_confirmed
                            && self.closing == Some(id)
                            && self.tab(id).is_some_and(|tab| {
                                tab.mutation.is_none() && !tab.runtime.blocks_navigation()
                            })
                        {
                            tasks.push(self.request_close(id));
                        } else if self.closing.is_none() {
                            if let Some(tab) = self.tab_mut(id) {
                                tasks.push(repository_task(tab.runtime.refresh_visible(id)));
                            }
                            tasks.push(self.refresh_snapshot(id, true));
                        }
                    }
                    Task::batch(tasks)
                }
                Message::Sidebar(action) => {
                    if matches!(action, SidebarAction::OpenSettings) {
                        return self.update(Message::Settings);
                    }
                    if self.modal_open()
                        && !matches!(
                            action,
                            SidebarAction::ConfirmDiscard { .. }
                                | SidebarAction::CancelDiscard
                                | SidebarAction::ConfirmStageConflictMarkers { .. }
                                | SidebarAction::ConfirmAbortOperation { .. }
                                | SidebarAction::CancelGitConfirmation
                        )
                    {
                        return Task::none();
                    }
                    if let Some(id) = self.active {
                        match &action {
                            SidebarAction::OpenChange { key, path, area }
                                if self.tab(id).is_some_and(|tab| {
                                    tab.navigation.active_worktree() == Some(key)
                                }) =>
                            {
                                return self.open_working_change(
                                    id,
                                    path,
                                    *area,
                                    OpenOrigin::Visit,
                                );
                            }
                            SidebarAction::Stage { key, selection }
                                if self.tab(id).is_some_and(|tab| {
                                    tab.navigation.active_worktree() == Some(key)
                                }) =>
                            {
                                return self.stage_selection(id, true, selection.clone());
                            }
                            SidebarAction::Unstage { key, selection }
                                if self.tab(id).is_some_and(|tab| {
                                    tab.navigation.active_worktree() == Some(key)
                                }) =>
                            {
                                return self.stage_selection(id, false, selection.clone());
                            }
                            _ => {}
                        }
                    }
                    if let SidebarAction::Resize { width } = &action {
                        // The panel's splitter clamps to its rendered bounds;
                        // clamp again to the persisted settings range.
                        self.settings.sidebar_width =
                            width.clamp(sidebar::EXPANDED_WIDTH_MIN, sidebar::EXPANDED_WIDTH_MAX);
                        return Task::none();
                    }
                    if matches!(&action, SidebarAction::ResizeFinished) {
                        return self.save_settings(false);
                    }
                    if let SidebarAction::SetWorktreePanel { panel } = action {
                        self.sidebar_panel = panel;
                        return Task::none();
                    }
                    let Some(id) = self.active else {
                        return Task::none();
                    };
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    let key = match &action {
                        SidebarAction::OpenFile { key, .. }
                        | SidebarAction::FileCommand { key, .. }
                        | SidebarAction::RefreshWorktree { key }
                        | SidebarAction::FilesQueryChanged { key, .. }
                        | SidebarAction::ToggleFilesFilter { key }
                        | SidebarAction::ToggleDirectory { key, .. }
                        | SidebarAction::ToggleSection { key, .. }
                        | SidebarAction::RequestDiscard { key, .. }
                        | SidebarAction::ConfirmDiscard { key, .. }
                        | SidebarAction::RequestStageConflictMarkers { key, .. }
                        | SidebarAction::ConfirmStageConflictMarkers { key, .. }
                        | SidebarAction::RequestAbortOperation { key, .. }
                        | SidebarAction::ConfirmAbortOperation { key, .. }
                        | SidebarAction::ContinueOperation { key, .. }
                        | SidebarAction::SkipOperation { key, .. }
                        | SidebarAction::CommitMessageChanged { key, .. }
                        | SidebarAction::Commit { key, .. }
                        | SidebarAction::Push { key, .. }
                        | SidebarAction::OpenPublish { key, .. }
                        | SidebarAction::PublishRemoteChanged { key, .. }
                        | SidebarAction::PublishBranchChanged { key, .. } => Some(key),
                        _ => None,
                    };
                    if key.is_some_and(|key| tab.navigation.active_worktree() != Some(key)) {
                        return Task::none();
                    }
                    if let SidebarAction::ConfirmDiscard { key, request } = &action {
                        // Only the exact request displayed by the mounted dialog
                        // may destroy files; stale or forged confirmations do nothing.
                        if !request.confirmed
                            || !tab.navigation.pending_discard().is_some_and(|pending| {
                                pending.key == *key
                                    && pending.request.worktree == request.worktree
                                    && pending.request.tracked == request.tracked
                                    && pending.request.untracked == request.untracked
                            })
                        {
                            return Task::none();
                        }
                    }
                    // Only the confirmation the mounted dialog describes runs.
                    if matches!(
                        action,
                        SidebarAction::ConfirmStageConflictMarkers { .. }
                            | SidebarAction::ConfirmAbortOperation { .. }
                    ) && tab
                        .navigation
                        .pending_git_confirmation()
                        .map(sidebar::GitConfirmation::confirm_action)
                        .as_ref()
                        != Some(&action)
                    {
                        return Task::none();
                    }
                    if let SidebarAction::RequestDiscard { request, .. } = &action
                        && (request.worktree != tab.runtime.descriptor.worktree
                            || tab.mutation.is_some())
                    {
                        return Task::none();
                    }
                    // A refused open or a file owned by another tab leaves this
                    // buffer in place. Highlight the row only when the open succeeds.
                    if !matches!(
                        action,
                        SidebarAction::OpenFile { .. } | SidebarAction::OpenChange { .. }
                    ) {
                        tab.navigation.apply(&action);
                    }
                    let persist_expansion = matches!(action, SidebarAction::ToggleDirectory { .. });
                    let task = match action {
                        SidebarAction::RequestDiscard { .. } => {
                            widget::text_input::focus(sidebar::discard_cancel_id())
                                .map(cosmic::Action::App)
                        }
                        SidebarAction::CancelDiscard | SidebarAction::CancelGitConfirmation => {
                            self.resume_pending_files()
                        }
                        SidebarAction::RequestStageConflictMarkers { .. }
                        | SidebarAction::RequestAbortOperation { .. } => {
                            widget::text_input::focus(sidebar::git_confirmation_cancel_id())
                                .map(cosmic::Action::App)
                        }
                        SidebarAction::ConfirmStageConflictMarkers { key, selection } => {
                            let worktree = key.canonical_path;
                            self.git_command(id, MutationKind::Stage, move |service, _| {
                                Index::new(service).stage_with_conflict_markers(
                                    &StageRequest {
                                        worktree,
                                        selection,
                                    },
                                    &CancellationToken::default(),
                                )
                            })
                        }
                        SidebarAction::ConfirmAbortOperation { kind, .. } => {
                            self.git_command(id, MutationKind::Abort, move |service, root| {
                                HistoryMutations::new(service).abort_operation(
                                    root,
                                    kind,
                                    &CancellationToken::default(),
                                )
                            })
                        }
                        SidebarAction::ContinueOperation { kind, .. } => {
                            // A rebase step commits with the commit box's message.
                            let draft = self
                                .tab(id)
                                .map(|tab| tab.navigation.commit_message().to_owned())
                                .unwrap_or_default();
                            let message = (kind == OperationKind::Rebase).then(|| draft.clone());
                            self.git_step(
                                id,
                                MutationKind::Continue,
                                draft,
                                move |service, root| {
                                    HistoryMutations::new(service).continue_operation(
                                        root,
                                        kind,
                                        message.as_deref(),
                                        &CancellationToken::default(),
                                    )
                                },
                            )
                        }
                        SidebarAction::SkipOperation { kind, .. } => {
                            // The draft was for the dropped step.
                            let draft = self
                                .tab(id)
                                .map(|tab| tab.navigation.commit_message().to_owned())
                                .unwrap_or_default();
                            self.git_step(id, MutationKind::Skip, draft, move |service, root| {
                                HistoryMutations::new(service).skip_operation(
                                    root,
                                    kind,
                                    &CancellationToken::default(),
                                )
                            })
                        }
                        SidebarAction::ConfirmDiscard { request, .. } => {
                            if self.begin_mutation(id, MutationKind::Discard).is_none() {
                                return Task::none();
                            }
                            cosmic::task::future(async move {
                                let mut paths =
                                    cagents::repository::selection_pathspecs(&request.tracked);
                                paths.extend(request.untracked.iter().cloned());
                                let result = tokio::task::spawn_blocking(move || {
                                    Index::new(&RepositoryService::system("git"))
                                        .discard(&request, &CancellationToken::default())
                                })
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                                Message::Discarded(id, paths, result)
                            })
                        }
                        SidebarAction::Commit { message, .. } => {
                            let Some(worktree) = self.begin_mutation(id, MutationKind::Commit)
                            else {
                                return Task::none();
                            };
                            cosmic::task::future(async move {
                                let submitted = message.clone();
                                let result = tokio::task::spawn_blocking(move || {
                                    let service = RepositoryService::system("git");
                                    HistoryMutations::new(&service).commit(
                                        &CommitRequest { worktree, message },
                                        &CancellationToken::default(),
                                    )
                                })
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                                Message::Committed(id, submitted, result)
                            })
                        }
                        SidebarAction::Push { branch, target, .. } => {
                            let Some(worktree) = self.begin_mutation(id, MutationKind::Push) else {
                                return Task::none();
                            };
                            cosmic::task::future(async move {
                                let result = tokio::task::spawn_blocking(move || {
                                    RepositoryService::system("git").push(
                                        &PushRequest {
                                            worktree,
                                            branch,
                                            target,
                                        },
                                        &CancellationToken::default(),
                                    )
                                })
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                                Message::Pushed(id, result)
                            })
                        }
                        SidebarAction::FileCommand { path, command, .. } => {
                            match command {
                                FileCommand::RevealInFileManager => {
                                    if cagents::device::is_remote() {
                                        self.notice = Some("Reveal in file manager is unavailable on remote devices.".into());
                                        return Task::none();
                                    }
                                    let path = tab.runtime.descriptor.worktree.join(path.as_path());
                                    cosmic::task::future(async move {
                                        Message::FileRevealed(
                                            cagents_ui_kit::file_manager::reveal(&path).await,
                                        )
                                    })
                                }
                                FileCommand::CopyPath => iced::clipboard::write(
                                    tab.runtime
                                        .descriptor
                                        .worktree
                                        .join(path.as_path())
                                        .to_string_lossy()
                                        .into_owned(),
                                )
                                .map(cosmic::Action::App),
                                FileCommand::CopyRelativePath => iced::clipboard::write(
                                    path.as_path().to_string_lossy().into_owned(),
                                )
                                .map(cosmic::Action::App),
                                FileCommand::Rename | FileCommand::CopyFile => self
                                    .begin_file_operation(
                                        id,
                                        path.as_path().to_path_buf(),
                                        command == FileCommand::CopyFile,
                                    ),
                            }
                        }
                        SidebarAction::OpenFile { path, .. } => {
                            self.request_file(id, path.as_path().to_path_buf())
                        }
                        SidebarAction::RefreshWorktree { .. } | SidebarAction::Refresh => {
                            self.refresh(id)
                        }
                        SidebarAction::ToggleDirectory { path, .. }
                            if tab.navigation.directory_is_expanded(&path) =>
                        {
                            repository_task(
                                tab.runtime.list_directory(id, path.as_path().to_path_buf()),
                            )
                        }
                        SidebarAction::FilesQueryChanged { query, .. } => {
                            if tab.git {
                                return Task::none();
                            }
                            if let Some(source) = tab.sidebar.source_control.as_mut() {
                                source.set_file_search(if query.trim().is_empty() {
                                    FileSearch::Inactive
                                } else {
                                    FileSearch::Pending {
                                        query: query.clone(),
                                    }
                                });
                            }
                            if query.trim().is_empty() {
                                tab.runtime.cancel_file_search();
                                Task::none()
                            } else {
                                repository_task(tab.runtime.search_directory(id, query))
                            }
                        }
                        SidebarAction::ToggleFilesFilter { key } => {
                            let open = tab.navigation.files_filter_open();
                            let query = tab.navigation.files_query().to_owned();
                            if tab.git {
                                return if open {
                                    widget::text_input::focus(sidebar::files_filter_focus_id(&key))
                                        .map(cosmic::Action::App)
                                } else {
                                    Task::none()
                                };
                            }
                            if open {
                                if !query.trim().is_empty()
                                    && let Some(source) = tab.sidebar.source_control.as_mut()
                                {
                                    source.set_file_search(FileSearch::Pending {
                                        query: query.clone(),
                                    });
                                }
                                let search = if query.trim().is_empty() {
                                    Task::none()
                                } else {
                                    repository_task(tab.runtime.search_directory(id, query))
                                };
                                Task::batch([
                                    widget::text_input::focus(sidebar::files_filter_focus_id(&key))
                                        .map(cosmic::Action::App),
                                    search,
                                ])
                            } else {
                                if let Some(source) = tab.sidebar.source_control.as_mut() {
                                    source.set_file_search(FileSearch::Inactive);
                                }
                                tab.runtime.cancel_file_search();
                                Task::none()
                            }
                        }
                        _ => Task::none(),
                    };
                    // Folder expansion persists across sessions; the save is a
                    // no-op unless the open tree actually changed.
                    if persist_expansion {
                        return Task::batch([task, self.save_session()]);
                    }
                    task
                }
                Message::PullRequestReview(id, action) => self.handle_review(id, action),
                Message::ReviewRequests(action) => self.update_review_requests(action),
                Message::Snapshot(id, result) => {
                    if let Some(tab) = self.tab_mut(id) {
                        if !tab.snapshot_loading {
                            return Task::none();
                        }
                        tab.snapshot_loading = false;
                        if std::mem::take(&mut tab.snapshot_refresh_pending) {
                            // A mutation completed during this read. Discard its
                            // stale result and run exactly one fresh snapshot.
                            return self.refresh_snapshot(id, false);
                        }
                        match result {
                            Ok(snapshot) => {
                                if let Some(key) = tab.navigation.active_worktree().cloned() {
                                    // The header names the branch from this
                                    // row, which a checkout or commit moves.
                                    let row = checkout_row(
                                        key.worktree_id,
                                        key.canonical_path.clone(),
                                        Some(&snapshot),
                                    );
                                    // Writing the projects marks them changed,
                                    // so only a moved branch does.
                                    let moved = |worktree: &SidebarWorktree| {
                                        worktree.id == row.id
                                            && (worktree.branch != row.branch
                                                || worktree.detached != row.detached)
                                    };
                                    if tab
                                        .sidebar
                                        .projects
                                        .iter()
                                        .any(|project| project.worktrees.iter().any(moved))
                                    {
                                        for worktree in tab
                                            .sidebar
                                            .projects
                                            .iter_mut()
                                            .flat_map(|project| project.worktrees.iter_mut())
                                        {
                                            if moved(worktree) {
                                                *worktree = row.clone();
                                            }
                                        }
                                    }
                                    let mut source = SourceControlModel::ready(key, &snapshot);
                                    source.set_mutation(tab.mutation);
                                    tab.navigation.adopt_operation_message(&source);
                                    tab.sidebar.source_control = Some(source);
                                }
                                // A remote added or retargeted since the last
                                // read changes which repository is reviewed.
                                let root = tab.runtime.descriptor.worktree.clone();
                                let sourced = tab
                                    .review
                                    .set_source(review_source(&root, Some(&snapshot)))
                                    .map(move |action| Message::PullRequestReview(id, action))
                                    .map(cosmic::Action::App);
                                return Task::batch([sourced, self.apply_review_effects(id)]);
                            }
                            Err(error) => self.notice = Some(error),
                        }
                    }
                    Task::none()
                }
                Message::Discarded(id, paths, result) => {
                    // Status refresh deliberately preserves buffers. Discard is
                    // different: the selected files were restored or removed on
                    // disk, so reload their clean buffers in every sibling tab.
                    // Do this even for an uncertain outcome; disk is authoritative.
                    let root = self
                        .tab(id)
                        .map(|tab| tab.runtime.descriptor.worktree.clone());
                    let affected = self
                        .tabs
                        .iter()
                        .filter(|tab| {
                            Some(&tab.runtime.descriptor.worktree) == root.as_ref()
                                && !tab.runtime.blocks_navigation()
                                && tab.runtime.selected_path().is_some_and(|selected| {
                                    paths.iter().any(|path| path.as_path() == selected)
                                })
                        })
                        .map(|tab| tab.id)
                        .collect::<Vec<_>>();
                    let mut tasks = vec![self.update(Message::Mutation(id, result))];
                    for id in affected {
                        tasks.push(
                            self.update(Message::Repository(RepositoryAction::Reload { card: id })),
                        );
                    }
                    Task::batch(tasks)
                }
                Message::StageNeedsConfirmation(id, selection, paths) => {
                    // Asked only where it can be answered; otherwise the
                    // refusal is reported instead of vanishing unseen.
                    if self.modal_open() || self.active != Some(id) {
                        let refusal = MutationFailure::ConflictMarkers { paths }.to_string();
                        return self.finish_mutation(id, Some(refusal));
                    }
                    let finished = self.finish_mutation(id, None);
                    let Some(key) = self
                        .tab(id)
                        .and_then(|tab| tab.navigation.active_worktree().cloned())
                    else {
                        return finished;
                    };
                    let ask = self.update(Message::Sidebar(
                        SidebarAction::RequestStageConflictMarkers {
                            key,
                            selection,
                            paths,
                        },
                    ));
                    Task::batch([finished, ask])
                }
                Message::Stepped(id, submitted, result) => {
                    if matches!(
                        result,
                        Ok(MutationOutcome::Applied { .. }
                            | MutationOutcome::PartiallyApplied { .. })
                    ) && let Some(tab) = self.tab_mut(id)
                        && tab.navigation.commit_message() == submitted
                    {
                        tab.navigation.clear_commit_message();
                    }
                    self.update(Message::Mutation(id, result))
                }
                Message::Mutation(id, result) => {
                    let notice = match result {
                        Ok(MutationOutcome::Applied { .. }) => None,
                        Ok(MutationOutcome::NotApplied { failure }) => Some(failure.to_string()),
                        Ok(MutationOutcome::OutcomeUnknown { failure }) => {
                            Some(format!("Git outcome is uncertain: {failure}"))
                        }
                        Ok(MutationOutcome::PartiallyApplied { failures, .. }) => Some(format!(
                            "Some paths were not changed: {}",
                            failures
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join("; ")
                        )),
                        Err(error) => Some(error),
                    };
                    self.finish_mutation(id, notice)
                }
                Message::Committed(id, submitted, result) => {
                    let notice = match result {
                        Ok(CommitOutcome::Created { warnings, .. }) => {
                            if let Some(tab) = self.tab_mut(id)
                                && tab.navigation.commit_message() == submitted
                            {
                                tab.navigation.clear_commit_message();
                            }
                            (!warnings.is_empty()).then(|| {
                                format!(
                                    "Commit created, but {}",
                                    warnings
                                        .iter()
                                        .map(ToString::to_string)
                                        .collect::<Vec<_>>()
                                        .join("; ")
                                )
                            })
                        }
                        Ok(CommitOutcome::NotCreated { failure }) => {
                            Some(format!("Commit failed: {failure}"))
                        }
                        Ok(CommitOutcome::OutcomeUnknown { failure }) => Some(format!(
                            "Commit may or may not have been created: {failure}. Refresh to see what Git holds."
                        )),
                        Err(error) => Some(format!("Commit could not run: {error}")),
                    };
                    self.finish_mutation(id, notice)
                }
                Message::Pushed(id, result) => {
                    let notice = match result {
                        Ok(PushOutcome::Pushed { .. }) => None,
                        Ok(PushOutcome::NotPushed { failure }) => {
                            Some(format!("Push failed: {failure}"))
                        }
                        Ok(PushOutcome::OutcomeUnknown { failure }) => Some(format!(
                            "Push may or may not have reached the remote: {failure}. Refresh to see what Git holds."
                        )),
                        Err(error) => Some(format!("Push could not run: {error}")),
                    };
                    self.finish_mutation(id, notice)
                }
                Message::Settings => {
                    if self.closing.is_none()
                        && self.file_dialog.is_none()
                        && self.pending_discard().is_none()
                    {
                        self.notices_open = false;
                        self.settings_open = !self.settings_open;
                        if self.settings_open {
                            return self.save_settings(false);
                        }
                    }
                    self.resume_pending_files()
                }
                Message::SelectSettingsCategory(category) => {
                    self.settings_search.clear();
                    self.settings_reset_confirm = false;
                    self.settings_category = category;
                    cagents_ui_kit::settings_widgets::reveal_content_start()
                }
                Message::SettingsSearchChanged(query) => {
                    self.settings_search = query;
                    cagents_ui_kit::settings_widgets::reveal_content_start()
                }
                Message::ResetSettings => {
                    if !self.settings_writable {
                        return Task::none();
                    }
                    if !self.settings_reset_confirm {
                        self.settings_reset_confirm = true;
                        return Task::none();
                    }
                    self.settings_reset_confirm = false;
                    self.set_ui_scale(AppSettings::default().ui_scale);
                    self.settings = AppSettings::default();
                    self.shortcuts = crate::preferences::EditorShortcuts::default();
                    self.shortcut_draft = self.shortcuts.clone();
                    for tab in &mut self.tabs {
                        tab.runtime.set_auto_save(self.settings.editor_auto_save);
                        tab.runtime.set_wrap(self.settings.editor_wrap());
                        tab.runtime
                            .set_line_height(self.settings.terminal_line_height);
                        tab.runtime.set_syntax_theme(self.settings.syntax_theme());
                        tab.review.set_syntax_theme(self.settings.syntax_theme());
                    }
                    let options = self.settings.editor_find_options;
                    let preserve = self.settings.editor_replace_preserve_case;
                    let runtime_tasks = self
                        .tabs
                        .iter_mut()
                        .map(|tab| {
                            Task::batch([
                                repository_task(
                                    tab.runtime
                                        .update_find_preferences(tab.id, options, preserve),
                                ),
                                repository_task(tab.runtime.refresh_diff_presentation(tab.id)),
                            ])
                        })
                        .collect::<Vec<_>>();
                    let shortcuts =
                        self.capture_preference(PreferenceWrite::Shortcuts(self.shortcuts.clone()));
                    Task::batch([
                        self.set_language_server_assistance(false),
                        self.appearance(),
                        self.save_settings(true),
                        preference_task(shortcuts),
                        Task::batch(runtime_tasks),
                    ])
                }
                Message::ShortcutChanged(action, value) => {
                    self.shortcut_draft.set(action, value);
                    match self.shortcut_draft.validate() {
                        Ok(()) => {
                            self.shortcuts = self.shortcut_draft.clone();
                            if self.settings_writable {
                                let shortcuts = self.shortcuts.clone();
                                return preference_task(
                                    self.capture_preference(PreferenceWrite::Shortcuts(shortcuts)),
                                );
                            }
                        }
                        Err(error) => self.notice = Some(error),
                    }
                    Task::none()
                }
                Message::FindInFile => self.active.map_or_else(Task::none, |card| {
                    self.update(Message::Repository(RepositoryAction::OpenFind { card }))
                }),
                Message::ReplaceInFile => self.active.map_or_else(Task::none, |card| {
                    self.update(Message::Repository(RepositoryAction::OpenReplace { card }))
                }),
                message @ (Message::QuickOpen
                | Message::GoToLine
                | Message::QuickOpenQueryChanged(_)
                | Message::QuickOpenNext
                | Message::QuickOpenPrevious
                | Message::QuickOpenActivate
                | Message::QuickOpenPick(_)
                | Message::QuickOpenListed { .. }
                | Message::CloseQuickOpen) => self.quick_open_update(message),
                Message::ToggleSidebar => {
                    let from = self.sidebar_progress();
                    self.sidebar_open = !self.sidebar_open;
                    self.sidebar_transition = Some(SidebarTransition {
                        started_at: Instant::now(),
                        from,
                        to: if self.sidebar_open { 1.0 } else { 0.0 },
                    });
                    self.save_session()
                }
                Message::Frame(now) => {
                    if self
                        .sidebar_transition
                        .is_some_and(|transition| transition.is_complete(now))
                    {
                        self.sidebar_transition = None;
                    }
                    Task::none()
                }
                Message::NewTab => self.new_tab(),
                Message::SavedAs(id, result) => self.finish_save_as(id, result),
                Message::NoteSaved(note, result) => self.open_saved_note(*note, result),
                Message::AutoSave(enabled) => {
                    self.settings.editor_auto_save = enabled;
                    let mut tasks: Vec<_> = self
                        .tabs
                        .iter_mut()
                        .map(|tab| {
                            tab.runtime.set_auto_save(enabled);
                            repository_task(tab.runtime.auto_save_task(tab.id))
                        })
                        .collect();
                    tasks.push(self.save_settings(false));
                    Task::batch(tasks)
                }
                Message::WrapLines(enabled) => {
                    self.settings.editor_wrap_lines = enabled;
                    self.apply_wrap()
                }
                Message::WrapProse(enabled) => {
                    self.settings.editor_wrap_prose = enabled;
                    self.apply_wrap()
                }
                Message::LineHeightChanged(value) => {
                    self.line_height_draft = value.clone();
                    let Ok(line_height) = value.parse::<f32>() else {
                        return Task::none();
                    };
                    if !(1.0..=2.0).contains(&line_height) {
                        return Task::none();
                    }
                    self.settings.terminal_line_height = line_height;
                    self.line_height_draft = line_height.to_string();
                    // Diff rows are editor lines: move each mounted
                    // comparison to the row its reader was on.
                    let relaid = self
                        .tabs
                        .iter_mut()
                        .map(|tab| {
                            tab.runtime.set_line_height(line_height);
                            repository_task(tab.runtime.refresh_diff_presentation(tab.id))
                        })
                        .collect::<Vec<_>>();
                    Task::batch([self.save_settings(false), Task::batch(relaid)])
                }
                Message::SyntaxTheme(theme) => {
                    self.settings.editor_syntax_theme = theme;
                    Task::batch([self.save_settings(false), self.recolour_code()])
                }
                Message::LanguageServerAssistance(enabled) => {
                    self.set_language_server_assistance(enabled)
                }
                Message::Theme(theme) => {
                    let syntax = self.settings.syntax_theme();
                    self.settings.app_theme = theme;
                    // Under Match app, a named app theme's palette colours
                    // code too.
                    let recoloured = if self.settings.syntax_theme() == syntax {
                        Task::none()
                    } else {
                        self.recolour_code()
                    };
                    Task::batch([self.save_settings(false), self.appearance(), recoloured])
                }
                Message::Scale(scale) => {
                    self.set_ui_scale(scale);
                    Task::batch([self.save_settings(false), self.appearance()])
                }
                Message::FileRevealed(result) => {
                    self.notice = match result {
                        Ok(cagents_ui_kit::file_manager::RevealOutcome::Selected) => {
                            Some("Revealed in file manager".into())
                        }
                        Ok(cagents_ui_kit::file_manager::RevealOutcome::OpenedContainingFolder) => {
                            Some("Opened containing folder in file manager".into())
                        }
                        Err(error) => Some(error),
                    };
                    Task::none()
                }
                Message::SettingsSaved(result) => {
                    if let Err(error) = result {
                        self.notice = Some(error);
                    }
                    Task::none()
                }
                Message::ClipboardReadFailed => {
                    self.clipboard_read_failed = true;
                    Task::none()
                }
                Message::DismissClipboardRead => {
                    self.clipboard_read_failed = false;
                    Task::none()
                }
                Message::Notices => {
                    if self.notices_open {
                        return self.dismiss_notices(widget::Id::new(NOTICES_CONTROL_ID));
                    }
                    if !self.modal_open() {
                        self.notices_open = true;
                        return iced::widget::operation::focus(widget::Id::new(NOTICES_CLOSE_ID))
                            .map(cosmic::Action::App);
                    }
                    Task::none()
                }
                Message::CloseNotices => self.close_notices(),
                Message::DismissNotices(opener) => self.dismiss_notices(opener),
                Message::Dismiss => {
                    self.notice = None;
                    for tab in &mut self.tabs {
                        tab.lsp_error = None;
                    }
                    // With nothing left to show, the notices control goes
                    // too, so the keyboard goes back to the editor.
                    let focus = self.current().map_or_else(Task::none, |tab| {
                        tab.runtime.focus_content(tab.id).map(cosmic::Action::App)
                    });
                    Task::batch([self.close_notices(), focus])
                }
                Message::Lsp(generation, event) => {
                    if generation != self.lsp.generation() {
                        return Task::none();
                    }
                    let Some(event) = event else {
                        return Task::none();
                    };
                    match editor_assistance::route_event(&mut self.lsp, event) {
                        Some(RoutedEvent::Discovery { document, status }) => {
                            if let Some(error) = language_server_failure(status)
                                && let Some(tab) = self
                                    .tabs
                                    .iter_mut()
                                    .find(|tab| tab.attachment.document == Some(document))
                            {
                                tab.lsp_error = Some(error);
                            }
                        }
                        Some(RoutedEvent::Document(event)) => self.apply_lsp_event(event),
                        None => {}
                    }
                    self.lsp_next()
                }
                Message::Complete | Message::Hover => {
                    if self.modal_open() {
                        return Task::none();
                    }
                    // Both ask about the caret, which only Edit shows: in
                    // Preview or Diff the answer would describe a place the
                    // reader cannot see, and a completion would edit it.
                    let target = self.current().and_then(|tab| {
                        Some((
                            tab.id,
                            tab.attachment.document?,
                            tab.runtime
                                .editable_surface_visible()
                                .then(|| tab.runtime.cursor_position())??,
                        ))
                    });
                    let Some((id, doc, at)) = target else {
                        return Task::none();
                    };
                    self.reconcile_completion_intent(id);
                    if matches!(message, Message::Complete) {
                        let request = self.lsp.request_completion(doc, at);
                        if let Some(tab) = self.tab_mut(id) {
                            tab.attachment.completion_requested(request, at);
                        }
                        return Task::none();
                    }
                    let request = self.lsp.request_hover(doc, at);
                    let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else {
                        return Task::none();
                    };
                    if let Some(previous) = tab.attachment.take_hover_request() {
                        self.lsp.cancel(previous);
                    }
                    tab.attachment.hover_requested(request, at);
                    // The information replaces the completion list, and opens
                    // beside the caret, where Escape dismisses it: give the
                    // buffer back the keyboard the toolbar button took.
                    tab.attachment.results.completions.clear();
                    tab.runtime.dismiss_editor_results();
                    tab.runtime.focus_editor(id).map(cosmic::Action::App)
                }
                Message::Completion(id, index, target) => {
                    if self.active != Some(id)
                        || self.modal_open()
                        || !self
                            .tab(id)
                            .is_some_and(|tab| tab.runtime.editable_surface_visible())
                    {
                        return Task::none();
                    }
                    if let Some(tab) = self.tab_mut(id)
                        && tab.attachment.results.completions.get(index) == Some(&target)
                        && tab.runtime.apply_completion_target(id, &target)
                    {
                        tab.attachment.results.completions.clear();
                        let focus = tab.runtime.focus_editor(id).map(cosmic::Action::App);
                        return Task::batch([self.drain(id), focus]);
                    }
                    self.drain(id)
                }
                Message::Jump(id, at) => {
                    // The diagnostics list is this message's only producer.
                    // Diagnostics are unsolicited and replace each other
                    // wholesale, so the rows on screen can describe text the
                    // buffer has moved past; jumping would land the caret on a
                    // line the diagnostic never named.
                    if !self.diagnostics_are_current(id) {
                        self.notice = Some(
                            "these diagnostics describe an earlier version of the file".into(),
                        );
                        return Task::none();
                    }
                    // From Preview or Diff, the jump shows the buffer first:
                    // the reader clicked to see the line.
                    let Some(shown) = self
                        .tab_mut(id)
                        .and_then(|tab| tab.runtime.reveal_position(id, at).ok())
                    else {
                        return Task::none();
                    };
                    self.reconcile_completion_intent(id);
                    repository_task(shown)
                }
                Message::Key(event, captured) => {
                    if cagents_ui_kit::tab_history::released(&event) {
                        self.tab_history.finish(self.active);
                    }
                    if !self.modal_open()
                        && let Some(backwards) = cagents_ui_kit::tab_history::step_direction(&event)
                    {
                        let available: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
                        self.tab_history.retain(|id| available.contains(&id));
                        if let Some(id) = self.tab_history.step(&available, self.active, backwards)
                        {
                            let select = self.select_tab(id);
                            return Task::batch([select, self.focus_active_editor()]);
                        }
                        return Task::none();
                    }
                    if let Some(task) = self.handle_find_key(&event, captured) {
                        return task;
                    }
                    if let Some(task) = self.handle_shortcut(&event, captured) {
                        return task;
                    }
                    if let keyboard::Event::KeyPressed {
                        key,
                        physical_key,
                        modifiers,
                        repeat: false,
                        ..
                    } = &event
                        && !self.modal_open()
                        && is_completion_chord(key, *physical_key, *modifiers)
                    {
                        return self.update(Message::Complete);
                    }
                    Task::none()
                }
            }
        })();
        // A tab switch dismisses the outgoing strip without moving either
        // buffer's caret or carrying the query into another file.
        let find_closed = previous_tabs.0 != self.active
            && previous_tabs
                .0
                .and_then(|id| self.tab(id))
                .is_some_and(|tab| tab.runtime.find_is_open());
        if find_closed {
            let id = previous_tabs.0.unwrap();
            drop(
                self.tab_mut(id)
                    .unwrap()
                    .runtime
                    .update(RepositoryAction::CloseFind { card: id }),
            );
        }
        let session = if navigation_changed || previous_tabs != (self.active, self.tabs.len()) {
            self.save_session()
        } else {
            Task::none()
        };
        let refresh =
            self.can_refresh_visible() && (previous_tabs.0 != self.active || !was_refresh_visible);
        // Opening the pull requests panel catches its list or review up when
        // due, as returning to the window does.
        let review_shown = match self.active {
            Some(id)
                if !refresh && self.can_refresh_visible() && self.reviewing() && !was_reviewing =>
            {
                self.handle_review(
                    id,
                    pull_request_review::Action::RefreshIfDue(std::time::Instant::now()),
                )
            }
            _ => Task::none(),
        };
        Task::batch([
            task,
            self.keep_focus_in_emptied_notices(had_notices),
            self.notification_focus(),
            self.open_requested_review(),
            // Only a change of the active tab is revealed: closing another
            // tab leaves the strip where the pointer had it.
            if previous_tabs.0 != self.active {
                self.reveal_active_tab()
            } else {
                Task::none()
            },
            if refresh {
                self.refresh_visible()
            } else {
                Task::none()
            },
            review_shown,
            session,
            self.sync_window_title(),
            if find_closed {
                // The find input just vanished; hand the keyboard to the
                // buffer the user switched to.
                self.focus_active_editor()
            } else {
                Task::none()
            },
        ])
    }

    fn subscription(&self) -> Subscription<Message> {
        let events = iced::event::listen_with(|event, status, window| match event {
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Back)) => {
                Some(Message::Navigate(Direction::Back))
            }
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Forward)) => {
                Some(Message::Navigate(Direction::Forward))
            }
            iced::Event::ClipboardReadFailed => Some(Message::ClipboardReadFailed),
            iced::Event::Keyboard(event) => Some(Message::Key(
                event,
                matches!(status, iced::event::Status::Captured),
            )),
            iced::Event::Window(window::Event::CloseRequested) => Some(Message::CloseWindow),
            iced::Event::Window(window::Event::Focused) => {
                Some(Message::WindowFocused(window, true))
            }
            iced::Event::Window(window::Event::Unfocused) => {
                Some(Message::WindowFocused(window, false))
            }
            iced::Event::Window(event) => {
                window_geometry(&event).map(|size| Message::WindowResized(window, size))
            }
            _ => None,
        });
        let refresh = if self.can_refresh_visible() {
            iced::time::every(std::time::Duration::from_secs(10)).map(|_| Message::RefreshVisible)
        } else {
            Subscription::none()
        };
        let frames = if self.sidebar_transition.is_some() {
            window::frames().map(|(_, now)| Message::Frame(now))
        } else {
            Subscription::none()
        };
        let review_requests = if self.watches_review_requests() {
            iced::time::every(pull_request_review::request_ui::monitor::tick_interval(
                self.window_focused,
            ))
            .map(|_| {
                Message::ReviewRequests(pull_request_review::request_ui::monitor::Action::Tick)
            })
        } else {
            Subscription::none()
        };
        Subscription::batch([
            events,
            refresh,
            frames,
            review_requests,
            Subscription::run(cagents_ui_kit::code_fence::updates)
                .map(|()| Message::MarkdownFencesReady),
            self.document_tone_subscription(),
            Subscription::batch(
                self.tabs
                    .iter()
                    .map(|tab| tab.runtime.document_subscription(tab.id)),
            )
            .map(Message::Repository),
        ])
    }

    fn header_start(&self) -> Vec<Element<'_, Message>> {
        vec![
            icon_button(
                Icon::Sidebar,
                if self.sidebar_open {
                    "Hide sidebar"
                } else {
                    "Show sidebar"
                },
            )
            .chord(self.shortcuts.chord(EditorShortcut::ToggleSidebar))
            .selected(self.sidebar_open)
            .on_press_maybe((!self.modal_open()).then_some(Message::ToggleSidebar))
            .into(),
            self.navigation_button(Direction::Back),
            self.navigation_button(Direction::Forward),
            icon_button(Icon::OpenFile, "Open file")
                .chord(self.shortcuts.chord(EditorShortcut::OpenFile))
                .on_press_maybe((!self.modal_open()).then_some(Message::Choose(false)))
                .into(),
            icon_button(Icon::OpenFolder, "Open folder")
                .chord(self.shortcuts.chord(EditorShortcut::OpenFolder))
                .on_press_maybe((!self.modal_open()).then_some(Message::Choose(true)))
                .into(),
        ]
    }
    fn header_end(&self) -> Vec<Element<'_, Message>> {
        self.notices_control().into_iter().collect()
    }
    fn header_center(&self) -> Vec<Element<'_, Message>> {
        vec![self.tab_strip()]
    }
    fn view(&self) -> Element<'_, Message> {
        let mut body = Vec::new();
        // The COSMIC header above has no separator of its own: always rule
        // off the content below it, tabs or placeholder alike.
        body.push(design::horizontal_rule());
        body.push(
            self.operation_recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .view()
                .map(Message::OperationRecovery),
        );
        if let Some(tab) = self.current() {
            let mut editor = Vec::new();
            let mut toolbar_controls = Vec::new();
            if tab.review.is_open()
                && let Some(control) = tab
                    .review
                    .file_comment_control(self.modal_open(), tab.runtime.can_show_file_discussion())
            {
                toolbar_controls.push(
                    toolbar_actions(vec![control])
                        .map(move |action| Message::PullRequestReview(tab.id, action)),
                );
            }
            // Both act at the caret, which only Edit shows.
            if tab.attachment.document.is_some() && tab.runtime.editable_surface_visible() {
                toolbar_controls.push(toolbar_actions(vec![
                    // Completion is a fixed chord; see `is_completion_chord`.
                    icon_button(Icon::InsertText, "Complete")
                        .chord(Some("Ctrl+Space"))
                        .on_press_maybe((!self.modal_open()).then_some(Message::Complete))
                        .into(),
                    icon_button(Icon::Info, "Show symbol information")
                        .on_press_maybe((!self.modal_open()).then_some(Message::Hover))
                        .into(),
                ]));
            }
            let findable = tab.runtime.find_available();
            let mut find = icon_button(Icon::Search, "Find in file")
                .chord(self.shortcuts.chord(EditorShortcut::FindInFile))
                .selected(tab.runtime.find_is_open())
                .on_press_maybe((!self.modal_open() && findable).then_some(Message::FindInFile));
            if !findable {
                // A comparison, a picture or a diagram has no text to find.
                find = find.disabled_reason("There's no text to find in this view");
            }
            toolbar_controls.push(find.into());
            // Where the caret is, which opens Go to line like the chord does.
            // Last, so its changing width moves none of the controls.
            if let Some(caret) = tab.runtime.caret_status() {
                toolbar_controls.push(cagents_ui_kit::interaction::tooltip(
                    widget::button::custom(design::caption(caret.label()))
                        .class(cosmic::theme::Button::Text)
                        .padding([4, 8])
                        .on_press_maybe((!self.modal_open()).then_some(Message::GoToLine)),
                    cagents_ui_kit::interaction::TipBody::from("Go to line")
                        .shortcut(self.shortcuts.chord(EditorShortcut::GoToLine)),
                ));
            }
            let trailing = widget::row::with_children(toolbar_controls)
                .spacing(design::TOOLBAR_GROUP_SPACING)
                .align_y(iced::Alignment::Center)
                .into();
            // Let the shared toolbar own its height: its Find/replace strip
            // is a complete row below the file and shell action groups.
            if let Some(toolbar) = repository_widget::selected_file_toolbar_mapped_with(
                tab.id,
                &tab.runtime,
                Some(trailing),
                &self.shortcuts.chords(),
                Message::Repository,
            ) {
                editor.push(toolbar);
                editor.push(design::horizontal_rule());
            }
            editor.push(
                repository_widget::view_with_review(
                    tab.id,
                    &tab.runtime,
                    tab.review.is_open().then_some(&tab.review),
                )
                .map(Message::Repository),
            );
            // Completions insert at the caret; outside Edit they wait for
            // it, rather than offering an edit nobody can see.
            let completions = if tab.runtime.editable_surface_visible() {
                tab.attachment.results.completions.len()
            } else {
                0
            };
            // A file with no problems gives the panel no room; one that has
            // had some keeps it until the file closes.
            // A Reload that lands as something other than text leaves no
            // file for the panel to be about.
            if completions != 0
                || !tab.attachment.results.diagnostics.is_empty()
                || (tab.problems_shown
                    && (tab.attachment.document.is_some() || tab.runtime.retains_reload_buffer()))
            {
                let mut results = Vec::new();
                for index in 0..completions {
                    if let Some(row) = completion_row(tab, index) {
                        results.push(row);
                    }
                }
                let presented = cagents_ui_kit::inspector::diagnostic_rows(
                    &tab.attachment.results.diagnostics,
                    cagents_ui_kit::inspector::LSP_ROW_LIMIT,
                );
                let stale = !presented.rows.is_empty() && !self.diagnostics_are_current(tab.id);
                let withheld = presented.withheld;
                for row in presented.rows {
                    let copy =
                        icon_button(Icon::Copy, format!("Copy full diagnostic: {}", row.label))
                            .compact()
                            .on_press(Message::Repository(RepositoryAction::CopyDiagnostic {
                                card: tab.id,
                                diagnostic: row.diagnostic.clone(),
                            }));
                    results.push(
                        widget::row::with_children(vec![
                            widget::button::custom(
                                widget::column::with_children(vec![
                                    design::caption(row.label).into(),
                                    design::body(row.message.into_owned())
                                        .wrapping(iced::widget::text::Wrapping::Word)
                                        .into(),
                                ])
                                .spacing(2),
                            )
                            .class(cosmic::theme::Button::Text)
                            .width(Length::Fill)
                            .on_press(Message::Jump(tab.id, row.at))
                            .into(),
                            copy.into(),
                        ])
                        .spacing(design::space::XS)
                        .align_y(iced::Alignment::Start)
                        .into(),
                    );
                }
                if withheld > 0 {
                    results.push(
                        design::caption(cagents_ui_kit::inspector::withheld_diagnostics_label(
                            withheld,
                        ))
                        .into(),
                    );
                }
                if results.is_empty() {
                    // Only a publication says the file is clean, which a
                    // reopened file waits for again.
                    let published = tab.attachment.diagnostics_version().is_some();
                    results.push(
                        design::caption(if published {
                            "No problems"
                        } else {
                            "Checking for problems\u{2026}"
                        })
                        .into(),
                    );
                }
                if stale {
                    // Say so where the rows are, rather than only refusing the
                    // jump once the user has already clicked one.
                    results.push(
                        design::caption(
                            "these diagnostics describe an earlier version of the file",
                        )
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                }
                editor.push(design::horizontal_rule());
                editor.push(
                    widget::scrollable(
                        widget::column::with_children(results)
                            .spacing(4)
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(150)
                    .into(),
                );
            }
            let mut workspace = Vec::new();
            let progress = self.sidebar_progress();
            if self.sidebar_mounted() {
                let width = self.sidebar_width();
                let panel = if tab.git {
                    self.sidebar_panel
                } else {
                    WorktreePanel::Files
                };
                let sidebar = if panel == WorktreePanel::PullRequests {
                    let id = tab.id;
                    sidebar::worktree_sidebar_with_body(
                        &tab.sidebar,
                        &tab.navigation,
                        width,
                        self.modal_open(),
                        panel,
                        tab.git,
                        review_panel(&tab.review, self.modal_open(), &self.shortcuts.chords())
                            .map(move |action| Message::PullRequestReview(id, action)),
                        self.settings_footer(),
                        Message::Sidebar,
                    )
                } else {
                    sidebar::worktree_sidebar_with_footer(
                        &tab.sidebar,
                        &tab.navigation,
                        width,
                        self.modal_open(),
                        panel,
                        tab.git,
                        self.settings_footer(),
                        Message::Sidebar,
                    )
                };
                workspace.push(cagents_ui_kit::interaction::reveal_leading_width(
                    sidebar, width, progress,
                ));
                // The files panel carries no trailing rule of its own: the
                // splitter draws the single sidebar border and the drag
                // handle. A second divider here would double the border.
                workspace.push(
                    Splitter::new(
                        iced::id::Id::new("ceditor.sidebar-splitter"),
                        "Resize sidebar",
                        width,
                        sidebar::EXPANDED_WIDTH_MIN,
                        sidebar::EXPANDED_WIDTH_MAX,
                        splitter::Edge::Trailing,
                        self.modal_open(),
                        |width| Message::Sidebar(SidebarAction::Resize { width }),
                        || Message::Sidebar(SidebarAction::ResizeFinished),
                    )
                    .into(),
                );
            }
            workspace.push(
                widget::column::with_children(editor)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            );
            body.push(cagents_ui_kit::interaction::drive_animation(
                widget::row::with_children(workspace).height(Length::Fill),
                self.sidebar_transition.is_some(),
            ));
        } else {
            body.push(
                widget::column::with_children(vec![
                    widget::container(
                        widget::column::with_children(vec![
                            widget::text::title1("Nothing open").into(),
                            widget::text::body("Write a note, or open a file or folder. Notes are kept as you type; save one as a file whenever you like.").into(),
                            self.empty_actions(),
                        ])
                        .spacing(16),
                    )
                    .padding(32)
                    .height(Length::Fill)
                    .into(),
                    design::horizontal_rule(),
                    self.settings_footer(),
                ])
                .height(Length::Fill)
                .into(),
            );
        }
        if self.clipboard_read_failed {
            body.push(
                widget::container(
                    widget::row::with_children(vec![
                        design::body(iced::runtime::clipboard::ReadError::MESSAGE)
                            .width(Length::Fill)
                            .into(),
                        icon_button(Icon::Close, "Dismiss clipboard error")
                            .on_press_maybe(
                                (!self.modal_open()).then_some(Message::DismissClipboardRead),
                            )
                            .into(),
                    ])
                    .align_y(iced::Alignment::Center),
                )
                .padding(design::space::S)
                .class(cosmic::theme::Container::Dialog(false))
                .into(),
            );
        }
        cagents_ui_kit::interaction::reserve_tab_history(
            widget::column::with_children(body).height(Length::Fill),
            !self.modal_open(),
            [&self.shortcuts.back, &self.shortcuts.forward]
                .map(|chord| cagents::settings::parse_shortcut(chord).ok()),
        )
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        if self.checkout_dialog.is_some() || self.checkout_history_open {
            return self.checkout_view();
        }
        if let Some(pending) = self.pending_discard() {
            return Some(dialog_overlay(
                sidebar::discard_confirmation_dialog(
                    pending,
                    widget::Id::new("dialog.question.DiscardChanges"),
                )
                .map(Message::Sidebar),
                Message::Sidebar(SidebarAction::CancelDiscard),
            ));
        }
        if let Some(pending) = self.pending_git_confirmation() {
            return Some(dialog_overlay(
                sidebar::git_confirmation_dialog(
                    pending,
                    self.current()
                        .and_then(|tab| tab.sidebar.source_control.as_ref()),
                    cagents_ui_kit::question::Question::ConfirmGitCommand.surface_id(),
                )
                .map(Message::Sidebar),
                Message::Sidebar(SidebarAction::CancelGitConfirmation),
            ));
        }
        if let Some(dialog) = &self.file_dialog {
            let title = if dialog.duplicate {
                "Duplicate file"
            } else {
                "Rename file"
            };
            let mut name = widget::text_input("File name", &dialog.name)
                .id(widget::Id::new("ceditor.file.name"));
            if !dialog.busy {
                name = name
                    .on_input(Message::FileNameChanged)
                    .on_submit(|_| Message::SubmitFileOperation);
            }
            let mut content = vec![
                widget::text::title3(title).into(),
                widget::text::body(dialog.source.to_string_lossy()).into(),
                design::caption(if dialog.duplicate {
                    "Copies the saved file on disk, not unsaved editor changes. Existing files are never replaced."
                } else {
                    "Rename in the same directory. Existing files are never replaced."
                }).into(),
                name.into(),
            ];
            if let Some(error) = &dialog.error {
                content.push(widget::text::body(error).into());
            }
            content.push(
                widget::row::with_children(vec![
                    widget::button::standard("Cancel")
                        .on_press_maybe((!dialog.busy).then_some(Message::CancelFileOperation))
                        .into(),
                    widget::button::standard(if dialog.busy { "Working…" } else { title })
                        .on_press_maybe((!dialog.busy).then_some(Message::SubmitFileOperation))
                        .into(),
                ])
                .spacing(8)
                .into(),
            );
            return Some(dialog_overlay(
                dialog_surface(widget::column::with_children(content).spacing(12), 480.0),
                Message::CancelFileOperation,
            ));
        }
        if let Some(id) = self.closing {
            let tab = self.tab(id)?;
            let untitled_note = self.tab_is_untitled(tab) && self.untitled_has_content(id);
            let ready =
                !tab.runtime.blocks_navigation() && tab.mutation.is_none() && !untitled_note;
            let mut controls = vec![
                widget::button::standard("Cancel")
                    .id(widget::Id::new("ceditor.close.cancel"))
                    .on_press(Message::CancelClose)
                    .into(),
            ];
            if ready {
                controls.push(
                    widget::button::standard("Close")
                        .id(widget::Id::new("ceditor.close.confirm"))
                        .on_press(Message::ConfirmClose)
                        .into(),
                );
            } else {
                if (tab.runtime.can_abandon_unsaved_changes() || untitled_note)
                    && tab.mutation.is_none()
                {
                    controls.push(
                        widget::button::destructive("Discard and close")
                            .id(widget::Id::new("ceditor.close.discard"))
                            .on_press(Message::DiscardClose)
                            .into(),
                    );
                }
                if tab.runtime.can_save() || untitled_note {
                    controls.push(
                        widget::button::standard(if untitled_note {
                            "Save and close…"
                        } else {
                            "Save and close"
                        })
                        .id(widget::Id::new("ceditor.close.save"))
                        .on_press(Message::SaveClose)
                        .into(),
                    );
                }
            }
            return Some(dialog_overlay(
                dialog_surface(
                    widget::column::with_children(vec![
                        widget::text::title3(if untitled_note {
                            "Save this note?"
                        } else if ready {
                            "Close tab?"
                        } else {
                            "Finish saving before closing"
                        })
                        .into(),
                        widget::text::body(tab.runtime.save_error().unwrap_or(
                            if tab.mutation.is_some() {
                                "A Git operation is still running."
                            } else if untitled_note {
                                "This note has not been saved to a file yet."
                            } else if ready {
                                "The tab is ready to close."
                            } else {
                                "This file has unsaved changes or an unfinished save."
                            },
                        ))
                        .into(),
                        widget::row::with_children(controls).spacing(8).into(),
                    ])
                    .spacing(16),
                    520.0,
                ),
                Message::CancelClose,
            ));
        }
        if let Some(palette) = &self.quick_open {
            return Some(self.quick_open_view(palette));
        }
        if !self.settings_open {
            return None;
        }
        Some(self.settings_dialog(self.window_size))
    }
}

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
                    "Preferences for the standalone editor.",
                    vec![
                        settings_field(
                            "Settings file",
                            "Your editor preferences are independent from workbench settings.",
                            design::body(self.settings_path.to_string_lossy()).into(),
                        ),
                        settings_field(
                            "Reset all settings",
                            "Restore default editor preferences and keyboard shortcuts. Open files and saved tabs are preserved.",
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
                        Message::WrapLines,
                        Message::WrapProse,
                        Message::SyntaxTheme,
                    );
                    controls.push(settings_field(
                        "Line height",
                        "Relative spacing between editor lines. Use a value from 1.0 to 2.0.",
                        widget::text_input("Line height", &self.line_height_draft)
                            .on_input(Message::LineHeightChanged)
                            .into(),
                    ));
                    vec![settings_group(
                        "Editor",
                        "Shared native editor and diff preferences.",
                        controls,
                    )]
                }
                SettingsCategory::Appearance => vec![settings_group(
                    "Appearance",
                    "Application colors and interface scale.",
                    vec![
                        settings_field(
                            "App theme",
                            "Colors for the entire application. Syntax palettes are independent.",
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
                            "Interface scale",
                            "Size of text and controls.",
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
                        "Semantic diagnostics, completion, and hover. Configure language_servers in the preferences file, then restart ceditor.",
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

fn completion_row(tab: &Tab, index: usize) -> Option<Element<'_, Message>> {
    let target = tab.attachment.results.completions.get(index)?;
    let row = widget::button::text(&target.item().label).on_press(Message::Completion(
        tab.id,
        index,
        target.clone(),
    ));
    Some(
        widget::container(cagents_ui_kit::ui_controls::owned(target.native_key(), row))
            .width(Length::Fill)
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents_ui_kit::{
        lsp::{LspDiagnostic, LspRequestId},
        repository_widget::{AsyncIdentity, EditorAction},
    };

    // Kept byte-identical to the separately pinned native Find fixture by its
    // offline preflight. This is tracked test data, never an external include.
    const NATIVE_FIND_FIXTURE_SETTINGS: &str =
        "schema_version = 3\neditor_auto_save = false\nlanguage_servers = []\n";

    fn completion_pointer_step<M: Clone>(
        mut row: Element<'_, M>,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        event: iced::mouse::Event,
    ) -> Vec<M> {
        use iced::advanced::{Layout, Shell, clipboard, layout, widget::Operation};
        use iced::{Event, Rectangle, Size, mouse};
        struct Bounds(Option<Rectangle>);
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                _: Option<&widget::Id>,
                bounds: Rectangle,
                _: &mut dyn iced::advanced::widget::operation::Focusable,
            ) {
                assert!(
                    self.0.replace(bounds).is_none(),
                    "one actual completion button"
                );
            }
        }
        tree.diff(row.as_widget_mut());
        let viewport = Rectangle::with_size(Size::new(360.0, 100.0));
        let node = row.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut bounds = Bounds(None);
        row.as_widget_mut()
            .operate(tree, Layout::new(&node), renderer, &mut bounds);
        let point = bounds
            .0
            .expect("production completion is a focusable button")
            .center();
        let mut messages = Vec::new();
        row.as_widget_mut().update(
            tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    }

    #[test]
    fn standalone_completion_press_and_held_intent_cannot_cross_a_response() {
        use cagents_ui_kit::lsp::LspCompletionItem;
        use iced::advanced::{renderer::Headless, widget::Tree};
        use iced::mouse::{Button, Event};
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cosmic::Renderer::new(
                iced::Font::default(),
                iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        for replacement in [None, Some("old"), Some("new")] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("code.rs"), "foo\n").unwrap();
            let mut app = editor();
            let id = add(
                &mut app,
                directory.path().to_str().unwrap(),
                Some("code.rs"),
            );
            load_selected(&mut app, id);
            assert_eq!(
                app.tab(id).unwrap().runtime.editor_text().as_deref(),
                Some("foo\n")
            );
            let item = LspCompletionItem {
                label: "same label".into(),
                kind: None,
                detail: None,
                documentation: None,
                sort_text: None,
                filter_text: None,
                preselect: false,
                deprecated: false,
                edit: cagents_ui_kit::lsp::LspCompletionEdit {
                    range: cagents_ui_kit::lsp::LspRange {
                        start: LspPosition::new(0, 0),
                        end: LspPosition::new(0, 3),
                    },
                    replace_range: None,
                    new_text: "old".into(),
                    snippet: None,
                },
                additional_edits: vec![],
            };
            let install = |app: &mut Editor, item| {
                let tab = app.tab_mut(id).unwrap();
                tab.set_lsp_document(Some(LspDocumentId(41)));
                tab.runtime.set_editor_completion_list(vec![item]);
                tab.attachment.results.completions = tab.runtime.editor_completion_targets(id);
            };
            install(&mut app, item.clone());
            let held = app.tab(id).unwrap().attachment.results.completions[0].clone();
            let row = completion_row(app.tab(id).unwrap(), 0).unwrap();
            let mut tree = Tree::new(row.as_widget());
            drop(row);
            assert!(
                completion_pointer_step(
                    completion_row(app.tab(id).unwrap(), 0).unwrap(),
                    &mut tree,
                    &renderer,
                    Event::ButtonPressed(Button::Left)
                )
                .is_empty()
            );
            if let Some(text) = replacement {
                let mut changed = item.clone();
                changed.edit.new_text = text.into();
                install(&mut app, changed);
                drop(app.update(Message::Completion(id, 0, held)));
                assert_eq!(
                    app.tab(id).unwrap().runtime.editor_text().as_deref(),
                    Some("foo\n")
                );
            }
            let messages = completion_pointer_step(
                completion_row(app.tab(id).unwrap(), 0).unwrap(),
                &mut tree,
                &renderer,
                Event::ButtonReleased(Button::Left),
            );
            let mut messages = if replacement.is_some() {
                assert!(
                    messages.is_empty(),
                    "the old native press cannot select the replacement"
                );
                assert!(
                    completion_pointer_step(
                        completion_row(app.tab(id).unwrap(), 0).unwrap(),
                        &mut tree,
                        &renderer,
                        Event::ButtonPressed(Button::Left)
                    )
                    .is_empty()
                );
                completion_pointer_step(
                    completion_row(app.tab(id).unwrap(), 0).unwrap(),
                    &mut tree,
                    &renderer,
                    Event::ButtonReleased(Button::Left),
                )
            } else {
                messages
            };
            assert_eq!(messages.len(), 1);
            drop(app.update(messages.pop().unwrap()));
            assert_eq!(
                app.tab(id).unwrap().runtime.editor_text().as_deref(),
                Some(if replacement == Some("new") {
                    "new\n"
                } else {
                    "old\n"
                })
            );
            assert!(
                app.tab(id)
                    .unwrap()
                    .attachment
                    .results
                    .completions
                    .is_empty()
            );
        }
    }

    #[test]
    fn native_find_fixture_settings_load_and_disable_runtime_autosave() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(settings::SETTINGS_SCHEMA_VERSION, 3);
        let directory = tempfile::tempdir().unwrap();
        let settings_path = directory.path().join("settings.toml");
        let write = |document: &str| {
            std::fs::write(&settings_path, document).unwrap();
            std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        };
        // Valid TOML alone did not qualify the original native fixture: the
        // actual loader requires its schema header before decoding settings.
        write("editor_auto_save = false\nlanguage_servers = []\n");
        assert!(settings::load(&settings_path).is_err());
        write(NATIVE_FIND_FIXTURE_SETTINGS);
        let loaded =
            settings::load(&settings_path).expect("native fixture must load, not fall back");
        assert_eq!(loaded.schema_version, settings::SETTINGS_SCHEMA_VERSION);
        assert!(!loaded.editor_auto_save);
        assert!(loaded.language_servers.is_empty());

        let root = directory.path().join("document");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("find.rs");
        let original = "fn target() {}\n";
        std::fs::write(&path, original).unwrap();
        let mut app = editor();
        app.settings_path = settings_path;
        app.settings = loaded;
        // The local fixture keeps preference tasks disabled; all file load
        // and edit actions below use the actual Ceditor/runtime boundary.
        assert!(!app.settings_writable);
        let id = add(&mut app, root.to_str().unwrap(), Some("find.rs"));
        file_loaded(&mut app, id, &root, "find.rs");
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("changed".into()),
                )),
            })),
        );
        let runtime = &mut app.tab_mut(id).unwrap().runtime;
        assert!(runtime.is_dirty());
        assert!(iced::runtime::task::into_stream(runtime.auto_save_task(id)).is_none());
        // A positive control distinguishes disabled scheduling from an editor
        // that could never schedule a save. Neither task is polled here.
        runtime.set_auto_save(true);
        assert!(iced::runtime::task::into_stream(runtime.auto_save_task(id)).is_some());
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn git_fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        init_git_fixture(directory.path());
        directory
    }

    /// A repository with one committed file at `root`. A test that discards
    /// untracked files must place `root` beneath its own temporary directory:
    /// discard keeps them in the nearest usable ancestor on the same
    /// filesystem, which for a bare temporary directory is the shared /tmp,
    /// where they outlive the test.
    fn init_git_fixture(root: &Path) {
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.invalid"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(
            root,
            &[
                "config",
                "core.hooksPath",
                root.join("hooks").to_str().unwrap(),
            ],
        );
        std::fs::write(root.join("tracked.txt"), "original\n").unwrap();
        git(root, &["add", "tracked.txt"]);
        git(root, &["commit", "-m", "Initial"]);
    }

    #[test]
    fn pr_checkout_confirms_a_pinned_commit_and_keeps_the_original_worktree() {
        use cagents_ui_kit::pull_request_review::CheckoutTarget;
        let repository = git_fixture();
        let root = repository.path();
        let data = tempfile::tempdir().unwrap();
        let destination = data.path().join("checkouts/review");
        let original = git(root, &["rev-parse", "HEAD"]);
        let mut app = editor();
        app.settings_path = data.path().join("editor/settings.toml");
        let task = app.load_checkout_journal();
        run_tasks(&mut app, task);
        assert!(app.checkout_journal.is_some(), "{:?}", app.notice);
        app.begin_checkout(CheckoutTarget::read_only(
            root.to_path_buf(),
            17,
            cagents::repository::Oid::parse(&original).unwrap(),
        ));
        drop(app.update(Message::Checkout(checkout::Action::Destination(
            destination.display().to_string(),
        ))));
        let task = app.update(Message::Checkout(checkout::Action::Resolve));
        run_tasks(&mut app, task);
        assert!(!destination.exists(), "confirmation is read-only");
        std::fs::write(root.join("tracked.txt"), "new head\n").unwrap();
        git(root, &["commit", "-am", "Move main after confirmation"]);
        let moved = git(root, &["rev-parse", "HEAD"]);
        let task = app.update(Message::Checkout(checkout::Action::Create));
        run_tasks(&mut app, task);
        assert_eq!(git(&destination, &["rev-parse", "HEAD"]), original);
        assert_eq!(git(root, &["rev-parse", "HEAD"]), moved);
        assert_eq!(
            std::fs::read_to_string(destination.join("tracked.txt")).unwrap(),
            "original\n"
        );
        let task = app.update(Message::Checkout(checkout::Action::Create));
        run_tasks(&mut app, task);
        assert_eq!(git(&destination, &["rev-parse", "HEAD"]), original);
        // A crash can lose the completion UI after Git and the durable journal
        // have committed. Reopening exposes the existing result without replay.
        let mut reopened = editor();
        reopened.settings_path = app.settings_path.clone();
        let task = reopened.load_checkout_journal();
        run_tasks(&mut reopened, task);
        let report = reopened
            .checkout_history
            .iter()
            .find(|r| {
                r.state == cagents::repository::WorktreeOperationState::Created
                    && r.request
                        .as_ref()
                        .is_some_and(|r| r.destination == destination)
            })
            .expect("completed checkout survives restart");
        let id = report.operation_id;
        drop(reopened.update(Message::Checkout(checkout::Action::History)));
        assert!(reopened.checkout_history_open);
        let task = reopened.update(Message::Checkout(checkout::Action::OpenRecorded(id)));
        run_tasks(&mut reopened, task);
        assert!(!reopened.checkout_history_open);
        assert!(
            reopened
                .tabs
                .iter()
                .any(|tab| tab.runtime.descriptor.worktree == destination)
        );
        assert_eq!(git(&destination, &["rev-parse", "HEAD"]), original);
    }

    // Like the shared checkout fixtures, isolate before Git/App state or a
    // native operation lease exists. CLOEXEC does not stop a parallel fork
    // from briefly inheriting that lease before its exec.
    fn isolated_checkout_fixture_case(case: &str) -> bool {
        use cagents::repository::{CommandSpec, ProcessExecutor, SystemProcessExecutor};
        use std::os::unix::fs::PermissionsExt;
        if std::env::var("CAGENTS_CEDITOR_CHECKOUT_CASE").as_deref() == Ok(case) {
            assert!(
                std::env::vars_os().all(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_")),
                "the owning child must precede ambient Git configuration capture"
            );
            for marker in ["XDG_RUNTIME_DIR", "XDG_DATA_HOME"] {
                let path = std::env::var_os(marker).expect("owned checkout fixture directory");
                let metadata = std::fs::metadata(path).unwrap();
                assert!(metadata.is_dir());
                assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
            }
            return false;
        }
        let private = || {
            tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap()
        };
        let runtime = private();
        let data = private();
        let mut command = CommandSpec::new(std::env::current_exe().unwrap())
            .args([
                case,
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "--color=never",
            ])
            .env("CAGENTS_CEDITOR_CHECKOUT_CASE", case)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_DATA_HOME", data.path())
            .timeout(Duration::from_secs(90))
            .output_limits(1024 * 1024, 1024 * 1024);
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                command = command.env_remove(name);
            }
        }
        let (success, stdout, stderr, status) =
            match SystemProcessExecutor.execute(&command, &CancellationToken::default()) {
                Ok(output) => (
                    output.success,
                    output.stdout,
                    output.stderr,
                    format!("exit {:?}, signal {:?}", output.exit_code, output.signal),
                ),
                Err(failure) => (
                    false,
                    failure.stdout,
                    failure.stderr,
                    format!("{:?}: {}", failure.kind, failure.message),
                ),
            };
        let stdout = String::from_utf8_lossy(&stdout);
        let stderr = String::from_utf8_lossy(&stderr);
        assert!(success, "owning case {case}: {status}\n{stdout}\n{stderr}");
        assert!(
            stdout
                .lines()
                .any(|line| line.contains(&format!("test {case} ... ok"))),
            "actual named owning test did not pass: {stdout}\n{stderr}"
        );
        assert!(
            stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
            "exact selector must run one owning case: {stdout}\n{stderr}"
        );
        print!("{stdout}");
        eprint!("{stderr}");
        true
    }

    #[test]
    fn ceditor_checkout_rejects_inflight_same_head_review_identity_changes() {
        if isolated_checkout_fixture_case(
            "app::tests::ceditor_checkout_rejects_inflight_same_head_review_identity_changes",
        ) {
            return;
        }
        use cagents::{
            github::{GitHubRepoKey, PullRequestKey},
            repository::{
                ExistingPrCheckoutRequest, Oid, PrCheckoutTracking, PullRequestRange,
                ValidatedBranchName, ValidatedRefName,
            },
        };
        let directory = git_fixture();
        let root = directory.path().canonicalize().unwrap();
        git(
            &root,
            &["remote", "add", "origin", "https://github.com/o/r.git"],
        );
        let head = Oid::parse(git(&root, &["rev-parse", "HEAD"])).unwrap();
        let repository = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
        let pr: cagents::github::PullRequest = serde_json::from_value(serde_json::json!({
            "id":"PR_7", "number":7, "title":"Change", "state":"OPEN",
            "headRefName":"main", "headRefOid":head.as_str(), "baseRefName":"main",
            "headRepository":{"name":"r"}, "headRepositoryOwner":{"login":"o"},
            "updatedAt":"2026-01-01T00:00:00Z", "url":"https://github.com/o/r/pull/7"
        }))
        .unwrap();
        let target = pull_request_review::CheckoutTarget {
            repository: root.clone(),
            number: 7,
            head: head.clone(),
            pull_request: Some(PullRequestKey::new(repository.clone(), 7).unwrap()),
            head_ref_name: "main".into(),
            head_repository: Some(repository.clone()),
        };
        let loaded = pull_request_review::Loaded {
            pull_request: pr.clone(),
            context: cagents::github::ReviewContext {
                pull_request_id: "PR_7".into(),
                head_oid: head.as_str().into(),
                base_oid: head.as_str().into(),
                viewer: "fixture".into(),
                viewer_is_author: false,
                pending: None,
            },
            files: Default::default(),
            next_file_cursor: None,
            range: PullRequestRange {
                number: 7,
                base_branch: ValidatedBranchName::parse("main").unwrap(),
                head_mirror: ValidatedRefName::parse("refs/cagents/pull/7/head").unwrap(),
                base_mirror: ValidatedRefName::parse("refs/cagents/pull/7/base").unwrap(),
                head: head.clone(),
                base_tip: head.clone(),
                merge_base: head.clone(),
            },
            entries: Vec::new(),
            discussion_stamp: None,
        };
        let service = RepositoryService::system("git");
        let plan = service
            .prepare_existing_pr_checkout(
                &ExistingPrCheckoutRequest {
                    repository: root.clone(),
                    worktree: root.clone(),
                    branch: ValidatedBranchName::parse("main").unwrap(),
                    head_repository: repository.clone(),
                    head_branch: ValidatedBranchName::parse("main").unwrap(),
                    expected_head: head.clone(),
                    remote: "origin".into(),
                    tracking: PrCheckoutTracking::ReadOnly,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            plan.disposition(),
            cagents::repository::PrCheckoutDisposition::AlreadyCurrent
        );
        // Only GitHub preparation is replaced: the backend plan/receipt and all
        // owning-tab Loaded/confirm/open reducers below are their real paths.
        let mut prepared = pull_request_review::checkout::prepare(
            &pull_request_review::CheckoutTarget::read_only(root.clone(), 7, head.clone()),
            &CancellationToken::new(),
        )
        .unwrap();
        prepared.reconciliation = Some(plan.clone());
        prepared.existing_worktree = Some(root.clone());
        for changed_source in [false, true] {
            for phase in 0..5 {
                let mut app = editor();
                let card = add(&mut app, root.to_str().unwrap(), None);
                app.tab_mut(card).unwrap().review = pull_request_review::State::new(
                    Arc::new(GitHubService::system("gh")),
                    RepositoryService::system("git"),
                );
                let owner = pull_request_review::ReviewTarget {
                    repository: repository.clone(),
                    worktree: root.clone(),
                    pull_request: Arc::new(pr.clone()),
                };
                drop(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::Open(owner),
                )));
                let generation = app.tab(card).unwrap().review.selection_generation();
                drop(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::Loaded {
                        generation,
                        load: 1,
                        result: Ok(Arc::new(loaded.clone())),
                    },
                )));
                // This request is already in flight before the checkout modal.
                drop(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::Refresh,
                )));
                app.begin_review_checkout(card, target.clone());
                let id = app
                    .checkout_dialog
                    .as_mut()
                    .unwrap()
                    .fixture_prepared(prepared.clone());
                let mut pending = None;
                if phase == 1 {
                    pending =
                        Some(app.update(Message::Checkout(checkout::Action::ReconcileExisting)));
                }
                if phase == 2 {
                    let task = app.update(Message::Checkout(checkout::Action::ReconcileExisting));
                    run_tasks(&mut app, task);
                    assert_eq!(
                        app.checkout_dialog.as_ref().unwrap().completed_for_test(),
                        Some(root.as_path()),
                        "phase={phase}, changed_source={changed_source}, error={:?}, busy={}, receipt={:?}",
                        app.checkout_dialog.as_ref().unwrap().error_for_test(),
                        app.checkout_dialog.as_ref().unwrap().busy(),
                        app.checkout_dialog
                            .as_ref()
                            .unwrap()
                            .retained_receipt_for_test(),
                    );
                }
                let completed_receipt = if phase == 4 {
                    app.checkout_dialog
                        .as_mut()
                        .unwrap()
                        .fixture_pending_existing();
                    Some(
                        service
                            .reconcile_existing_pr_checkout(&plan, &CancellationToken::new())
                            .unwrap(),
                    )
                } else {
                    None
                };
                let token = app
                    .checkout_dialog
                    .as_ref()
                    .unwrap()
                    .cancellation_for_test();
                let mut refreshed = loaded.clone();
                if changed_source {
                    refreshed
                        .pull_request
                        .head_repository_owner
                        .as_mut()
                        .unwrap()
                        .login = "other".into();
                } else {
                    refreshed.pull_request.head_ref_name = "renamed".into();
                }
                drop(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::Loaded {
                        generation,
                        load: 2,
                        result: Ok(Arc::new(refreshed)),
                    },
                )));
                let current = app.tab(card).unwrap().review.target().unwrap();
                assert_eq!(current.pull_request.head_ref_oid, head.as_str());
                assert!(
                    if changed_source {
                        current
                            .pull_request
                            .head_repository_owner
                            .as_ref()
                            .unwrap()
                            .login
                            == "other"
                    } else {
                        current.pull_request.head_ref_name == "renamed"
                    },
                    "in-flight Loaded must actually adopt metadata behind the modal"
                );
                if let Some(token) = token {
                    assert!(token.is_cancelled());
                }
                match phase {
                    0 => {
                        let task =
                            app.update(Message::Checkout(checkout::Action::ReconcileExisting));
                        run_tasks(&mut app, task);
                    }
                    1 => run_tasks(&mut app, pending.take().unwrap()),
                    2 => {
                        let task =
                            app.update(Message::Checkout(checkout::Action::Open(root.clone())));
                        run_tasks(&mut app, task);
                    }
                    3 => {
                        let task = app.update(Message::Checkout(checkout::Action::Prepared(
                            id,
                            Ok(Box::new(prepared.clone())),
                        )));
                        run_tasks(&mut app, task);
                    }
                    _ => {
                        let task =
                            app.update(Message::Checkout(checkout::Action::ExistingFinished(
                                id,
                                Ok(Box::new(completed_receipt.unwrap())),
                            )));
                        run_tasks(&mut app, task);
                    }
                }
                let dialog = app
                    .checkout_dialog
                    .as_ref()
                    .expect("stale owner must not open/close checkout");
                if phase == 4 {
                    assert_eq!(
                        dialog.retained_receipt_for_test().unwrap().path(),
                        root.as_path()
                    );
                }
                assert!(!dialog.busy());
                assert!(dialog.completed_for_test().is_none());
                assert!(dialog.error_for_test().is_some());
                assert_eq!(app.tabs.len(), 1);
                assert_eq!(git(&root, &["rev-parse", "HEAD"]), head.as_str());
            }
        }
    }

    #[test]
    fn checkout_journal_failure_remains_visible_in_the_dialog() {
        let mut app = editor();
        drop(
            app.update(Message::Checkout(checkout::Action::JournalLoaded(Err(
                "journal path is not writable".into(),
            )))),
        );
        app.begin_checkout(
            cagents_ui_kit::pull_request_review::CheckoutTarget::read_only(
                PathBuf::from("/review"),
                1,
                cagents::repository::Oid::parse("a".repeat(40)).unwrap(),
            ),
        );
        assert_eq!(
            app.checkout_error.as_deref(),
            Some("journal path is not writable")
        );
        assert!(app.checkout_view().is_some());
        assert!(app.checkout_journal.is_none());
    }

    /// Whether the open dialog's control named `name` is announced as
    /// disabled, and its description.
    fn dialog_control(app: &Editor, name: &str) -> (bool, Option<String>) {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = cagents_ui_kit::ui_controls::accessibility_probe::headless_renderer();
        let mut view = app.dialog().expect("a dialog is open");
        let mut tree = Tree::new(view.as_widget());
        let node = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 800.0)),
        );
        let nodes =
            view.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node())
            // The field's own label says the name too; the control is the
            // button.
            .find(|node| node.label() == Some(name) && format!("{:?}", node.role()) == "Button")
            .map(|node| (node.is_disabled(), node.description().map(str::to_owned)))
            .unwrap_or_else(|| panic!("no {name} control"))
    }

    /// Reset all settings writes the settings file, so while that file can't
    /// be written it is disabled and says why, as saving a preference does.
    #[test]
    fn reset_all_settings_says_why_it_is_disabled_while_settings_are_unwritable() {
        let mut app = editor();
        app.settings_open = true;
        app.settings_category = SettingsCategory::General;
        assert!(!app.settings_writable);
        assert_eq!(
            dialog_control(&app, "Reset all settings"),
            (true, Some(SETTINGS_UNWRITABLE.to_owned()))
        );
        drop(app.update(Message::ResetSettings));
        assert!(!app.settings_reset_confirm);

        app.settings_writable = true;
        assert_eq!(dialog_control(&app, "Reset all settings"), (false, None));
    }

    /// The accessible names of the open dialog's controls.
    fn dialog_names(app: &Editor) -> Vec<String> {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = cagents_ui_kit::ui_controls::accessibility_probe::headless_renderer();
        let mut view = app.dialog().expect("a dialog is open");
        let mut tree = Tree::new(view.as_widget());
        let node = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 800.0)),
        );
        let nodes =
            view.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| node.node().label().map(ToOwned::to_owned))
            .collect()
    }

    /// Each recorded worktree that can be opened has its own command, named
    /// for its branch; one still being created has none.
    #[test]
    fn checkout_history_rows_name_the_worktree_they_open() {
        use cagents::repository::{
            BaseRevision, CreateWorktreeRequest, ValidatedBranchName, WorktreeOperationReport,
            WorktreeOperationState,
        };
        let report = |branch: &str, state| WorktreeOperationReport {
            operation_id: cagents::model::OperationId::new(),
            generation: 1,
            request: Some(CreateWorktreeRequest {
                repository: PathBuf::from("/review"),
                managed_root: PathBuf::from("/review/.worktrees"),
                managed_ignore_root: None,
                destination: PathBuf::from(format!("/review/.worktrees/{branch}")),
                branch: ValidatedBranchName::parse(branch).unwrap(),
                base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
                track: false,
                operation_id: cagents::model::OperationId::new(),
                setup_intent: None,
                resolution_warnings: Vec::new(),
                replaces_missing: false,
            }),
            state,
            outcome: None,
            detail: String::new(),
            created_at_unix_ms: 0,
        };
        let mut app = editor();
        app.checkout_history_open = true;
        app.checkout_history = vec![
            report("feature", WorktreeOperationState::Created),
            report("fix", WorktreeOperationState::Prepared),
        ];
        let names = dialog_names(&app);
        assert!(
            names.iter().any(|name| name == "Open worktree feature"),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|name| name == "Open worktree fix"),
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == "Close"), "{names:?}");
    }

    /// Reset all settings keeps its place while it asks for confirmation.
    #[test]
    fn reset_all_settings_asks_for_confirmation_in_place() {
        let mut app = editor();
        app.settings_open = true;
        app.settings_category = SettingsCategory::General;
        let names = dialog_names(&app);
        assert!(
            names.iter().any(|name| name == "Reset all settings"),
            "{names:?}"
        );
        app.settings_reset_confirm = true;
        let names = dialog_names(&app);
        assert!(
            names
                .iter()
                .any(|name| name == "Confirm reset all settings"),
            "{names:?}"
        );
    }

    /// Execute actual application tasks, including mutation completion and
    /// subsequent snapshot/file refreshes, without a window or network remote.
    fn run_tasks(app: &mut Editor, task: Task<Message>) {
        run_tasks_observing(app, task, |_| {});
    }

    /// Runs `task` and everything it leads to, showing `observe` each
    /// message before the editor handles it.
    fn run_tasks_observing(
        app: &mut Editor,
        task: Task<Message>,
        mut observe: impl FnMut(&Message),
    ) {
        use cosmic::iced::futures::StreamExt;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut pending = vec![task];
                while let Some(task) = pending.pop() {
                    if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                        while let Some(action) = stream.next().await {
                            if let iced::runtime::Action::Output(cosmic::Action::App(message)) =
                                action
                            {
                                observe(&message);
                                pending.push(app.update(message));
                            }
                        }
                    }
                }
            });
    }

    fn open_real_git(app: &mut Editor, root: &Path, file: Option<&str>) -> CardId {
        let snapshot = RepositoryService::system("git")
            .snapshot(root, &CancellationToken::default())
            .unwrap();
        let task = app.add(
            Opened {
                root: root.to_path_buf(),
                file: file.map(PathBuf::from),
                snapshot: Some(Arc::new(snapshot)),
                language: None,
            },
            true,
        );
        run_tasks(app, task);
        app.active.unwrap()
    }

    /// A palette change drops the comparison styled the old way; the
    /// handler must request it again, or Diff reads "Nothing to compare".
    #[test]
    fn a_syntax_theme_change_requests_the_diff_on_screen_again() {
        let directory = git_fixture();
        let root = directory.path();
        std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
        let mut app = editor();
        let id = open_real_git(&mut app, root, Some("tracked.txt"));
        let task = app.update(Message::Repository(RepositoryAction::ApplySourceSurface {
            card: id,
            diff: true,
        }));
        run_tasks(&mut app, task);
        assert!(app.tab(id).unwrap().runtime.shows_diff());

        let requests = |app: &mut Editor, message| {
            let task = app.update(message);
            let mut requested = false;
            run_tasks_observing(app, task, |message| {
                requested |= matches!(
                    message,
                    Message::Repository(
                        RepositoryAction::DiffLoaded { .. }
                            | RepositoryAction::WorkingDiffLoaded { .. }
                    )
                );
            });
            requested
        };
        assert!(
            requests(
                &mut app,
                Message::SyntaxTheme(cagents::settings::EditorSyntaxTheme::Mocha)
            ),
            "the recoloured comparison is requested again"
        );
        // Under Match app, a named app theme's palette colours code, so
        // switching to one recolours the comparison too.
        requests(
            &mut app,
            Message::SyntaxTheme(cagents::settings::EditorSyntaxTheme::Auto),
        );
        assert!(
            requests(&mut app, Message::Theme(AppTheme::Dracula)),
            "a named app theme recolours code under Match app"
        );
    }

    fn sidebar_action(app: &mut Editor, action: SidebarAction) {
        let task = app.update(Message::Sidebar(action));
        run_tasks(app, task);
    }

    #[test]
    fn git_actions_commit_publish_and_push_through_the_sidebar() {
        let directory = git_fixture();
        let root = directory.path();
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        git(
            root,
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        let mut app = editor();
        let id = open_real_git(&mut app, root, None);
        let key = app
            .tab(id)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        sidebar_action(
            &mut app,
            SidebarAction::CommitMessageChanged {
                key: key.clone(),
                message: "Keep my message".into(),
            },
        );
        sidebar_action(
            &mut app,
            SidebarAction::Commit {
                key: key.clone(),
                message: "Keep my message".into(),
                amend: false,
            },
        );
        assert!(app.notice.as_deref().unwrap().contains("Commit failed"));
        assert_eq!(
            app.tab(id).unwrap().navigation.commit_message(),
            "Keep my message"
        );

        std::fs::write(root.join("tracked.txt"), "committed\n").unwrap();
        sidebar_action(
            &mut app,
            SidebarAction::Stage {
                key: key.clone(),
                selection: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
            },
        );
        let task = app.update(Message::Sidebar(SidebarAction::Commit {
            key: key.clone(),
            message: "Keep my message".into(),
            amend: false,
        }));
        assert!(app.tab(id).unwrap().mutation.is_some());
        assert!(
            app.tab(id)
                .unwrap()
                .sidebar
                .source_control
                .as_ref()
                .unwrap()
                .busy()
        );
        run_tasks(&mut app, task);
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert_eq!(git(root, &["log", "-1", "--format=%s"]), "Keep my message");
        assert!(app.tab(id).unwrap().navigation.commit_message().is_empty());
        assert!(app.tab(id).unwrap().mutation.is_none());

        let branch = cagents::repository::ValidatedBranchName::parse("main").unwrap();
        sidebar_action(
            &mut app,
            SidebarAction::OpenPublish {
                key: key.clone(),
                branch: branch.clone(),
                remotes: vec!["origin".into()],
            },
        );
        let publish = app
            .tab(id)
            .unwrap()
            .navigation
            .publish_draft()
            .unwrap()
            .push_action()
            .unwrap();
        sidebar_action(&mut app, publish);
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert_eq!(
            git(remote.path(), &["rev-parse", "refs/heads/main"]),
            git(root, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
            "origin/main"
        );

        std::fs::write(root.join("tracked.txt"), "pushed again\n").unwrap();
        sidebar_action(
            &mut app,
            SidebarAction::Stage {
                key: key.clone(),
                selection: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
            },
        );
        sidebar_action(
            &mut app,
            SidebarAction::Commit {
                key: key.clone(),
                message: "Second".into(),
                amend: false,
            },
        );
        let target = app
            .tab(id)
            .unwrap()
            .sidebar
            .source_control
            .as_ref()
            .unwrap()
            .upstream
            .clone()
            .unwrap();
        sidebar_action(
            &mut app,
            SidebarAction::Push {
                key,
                branch,
                target,
            },
        );
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert_eq!(
            git(remote.path(), &["rev-parse", "refs/heads/main"]),
            git(root, &["rev-parse", "HEAD"])
        );
    }

    #[test]
    fn git_actions_discard_requires_the_mounted_confirmation_and_escape_cancels() {
        let directory = tempfile::tempdir().unwrap();
        let root = &directory.path().join("checkout");
        std::fs::create_dir(root).unwrap();
        init_git_fixture(root);
        std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
        std::fs::write(root.join("new.txt"), "untracked\n").unwrap();
        let mut app = editor();
        let id = open_real_git(&mut app, root, None);
        let key = app
            .tab(id)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        let request = cagents::repository::DiscardRequest {
            worktree: root.to_path_buf(),
            tracked: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
            untracked: vec![RepoPath::parse("new.txt").unwrap()],
            confirmed: false,
        };
        sidebar_action(
            &mut app,
            SidebarAction::ConfirmDiscard {
                key: key.clone(),
                request: cagents::repository::DiscardRequest {
                    confirmed: true,
                    ..request.clone()
                },
            },
        );
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "changed\n"
        );
        sidebar_action(
            &mut app,
            SidebarAction::RequestDiscard {
                key: key.clone(),
                request: request.clone(),
            },
        );
        assert!(app.modal_open());
        assert!(app.dialog().is_some());
        drop(app.update(Message::NewTab));
        drop(app.update(Message::Settings));
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.settings_open);
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            false,
        )));
        assert!(!app.modal_open());
        assert!(root.join("new.txt").exists());

        sidebar_action(&mut app, SidebarAction::RequestDiscard { key, request });
        let confirm = app.pending_discard().unwrap().confirm_action();
        sidebar_action(&mut app, confirm);
        assert!(!app.modal_open());
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "original\n"
        );
        assert!(!root.join("new.txt").exists());
        assert!(
            !app.tab(id)
                .unwrap()
                .sidebar
                .source_control
                .as_ref()
                .unwrap()
                .has_changes()
        );
    }

    #[test]
    fn git_actions_reject_stale_keys_and_dirty_buffers_in_other_tabs() {
        let directory = git_fixture();
        let root = directory.path();
        let mut app = editor();
        app.settings.editor_auto_save = false;
        let dirty = open_real_git(&mut app, root, Some("tracked.txt"));
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: dirty,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("unsaved".into()),
                )),
            })),
        );
        assert!(app.tab(dirty).unwrap().runtime.is_dirty());
        let other = open_real_git(&mut app, root, None);
        assert_ne!(dirty, other);
        let stale = app
            .tab(dirty)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        let key = app
            .tab(other)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        sidebar_action(
            &mut app,
            SidebarAction::CommitMessageChanged {
                key: stale,
                message: "wrong tab".into(),
            },
        );
        assert!(
            app.tab(other)
                .unwrap()
                .navigation
                .commit_message()
                .is_empty()
        );
        sidebar_action(
            &mut app,
            SidebarAction::Commit {
                key,
                message: "blocked".into(),
                amend: false,
            },
        );
        assert!(app.notice.as_deref().unwrap().contains("Save open files"));
        assert!(app.tabs.iter().all(|tab| tab.mutation.is_none()));
        assert_eq!(git(root, &["log", "-1", "--format=%s"]), "Initial");
        assert!(app.tab(dirty).unwrap().runtime.is_dirty());
        let key = app
            .tab(other)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        sidebar_action(
            &mut app,
            SidebarAction::RequestDiscard {
                key,
                request: cagents::repository::DiscardRequest {
                    worktree: root.to_path_buf(),
                    tracked: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
                    untracked: Vec::new(),
                    confirmed: false,
                },
            },
        );
        let confirm = app.pending_discard().unwrap().confirm_action();
        sidebar_action(&mut app, confirm);
        assert!(app.notice.as_deref().unwrap().contains("Save open files"));
        assert!(app.tab(dirty).unwrap().runtime.is_dirty());
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "original\n"
        );
    }

    #[test]
    fn git_actions_discard_serializes_sibling_tabs_and_refreshes_their_buffers() {
        let directory = git_fixture();
        let root = directory.path();
        std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
        let mut app = editor();
        app.settings.editor_auto_save = false;
        let file = open_real_git(&mut app, root, Some("tracked.txt"));
        let folder = open_real_git(&mut app, root, None);
        let key = app
            .tab(folder)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        sidebar_action(
            &mut app,
            SidebarAction::RequestDiscard {
                key: key.clone(),
                request: cagents::repository::DiscardRequest {
                    worktree: root.to_path_buf(),
                    tracked: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
                    untracked: Vec::new(),
                    confirmed: false,
                },
            },
        );
        let confirm = app.pending_discard().unwrap().confirm_action();
        let task = app.update(Message::Sidebar(confirm));
        assert!(
            app.tabs
                .iter()
                .all(|tab| tab.mutation == Some(MutationKind::Discard))
        );
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: file,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("racing edit".into()),
                )),
            })),
        );
        assert!(!app.tab(file).unwrap().runtime.is_dirty());
        sidebar_action(
            &mut app,
            SidebarAction::Stage {
                key,
                selection: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
            },
        );
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("pending Git operations")
        );
        let arriving = open_real_git(&mut app, root, None);
        assert_eq!(
            app.tab(arriving).unwrap().mutation,
            Some(MutationKind::Discard)
        );
        run_tasks(&mut app, task);
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert!(app.tabs.iter().all(|tab| tab.mutation.is_none()));
        assert_eq!(
            app.tab(file).unwrap().runtime.editor_text().as_deref(),
            Some("original\n")
        );
        assert!(
            app.tabs
                .iter()
                .all(|tab| !tab.sidebar.source_control.as_ref().unwrap().has_changes())
        );
    }

    fn editor() -> Editor {
        Editor {
            core: Core::default(),
            tabs: Vec::new(),
            review_requests: Default::default(),
            notifications: Default::default(),
            active: None,
            selection_epoch: 0,
            settings: AppSettings::default(),
            shortcuts: crate::preferences::EditorShortcuts::default(),
            shortcut_draft: crate::preferences::EditorShortcuts::default(),
            settings_category: SettingsCategory::Editing,
            settings_search: String::new(),
            line_height_draft: AppSettings::default().terminal_line_height.to_string(),
            window_size: iced::Size::new(1200.0, 900.0),
            chrome: Default::default(),
            history: History::default(),
            tab_history: cagents_ui_kit::tab_history::TabHistory::default(),
            closed_tabs: tabs::ClosedTabs::default(),
            settings_reset_confirm: false,
            settings_path: PathBuf::new(),
            settings_open: false,
            quick_open: None,
            settings_writable: false,
            quick_open_generation: 0,
            notice: None,
            clipboard_read_failed: false,
            notices_open: false,
            file_dialog: None,
            checkout_dialog: None,
            checkout_journal: None,
            checkout_history: Vec::new(),
            checkout_history_open: false,
            checkout_error: None,
            closing: None,
            close_confirmed: false,
            exiting: false,
            window_focused: false,
            lsp: LspManager::new(Vec::new()),
            language_server_assistance: false,
            next_document: 1,
            operation_recovery: Default::default(),
            restoring_session: false,
            saved_session: crate::preferences::Session::default(),
            sidebar_open: true,
            pending_save_as: HashMap::new(),
            opening_saved_notes: HashMap::new(),
            sidebar_transition: None,
            document_tone_stale: false,
            sidebar_panel: WorktreePanel::Files,
            preference_lane: Arc::new(std::sync::Mutex::new(PreferenceLanes {
                applied: [0; PreferenceFile::COUNT],
                settings_base: AppSettings::default(),
                resets_written: 0,
            })),
            preference_generation: 0,
            settings_resets: 0,
        }
    }

    fn character_key(character: &str, code: keyboard::key::Code) -> keyboard::Event {
        let key = keyboard::Key::Character(character.into());
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        }
    }

    fn named_key(named: keyboard::key::Named, modifiers: keyboard::Modifiers) -> keyboard::Event {
        let key = keyboard::Key::Named(named);
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    /// Opens `file` from `root` into tab `id` as an editable buffer.
    fn file_loaded(app: &mut Editor, id: CardId, root: &Path, file: &str) {
        files_loaded(app, id);
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: root.to_path_buf(),
                    path: file.into(),
                    generation: 1,
                },
                result: cagents_ui_kit::editor::load_file(
                    root,
                    Path::new(file),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        assert!(
            app.tab(id).unwrap().runtime.editor_text().is_some(),
            "the buffer for {file} never opened",
        );
    }

    #[test]
    fn only_the_main_window_sizes_the_editor() {
        let mut app = editor();
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        let size = iced::Size::new(1_600.0, 1_000.0);
        let opened = |size| window::Event::Opened {
            size,
            position: None,
        };
        // The first size comes as Opened, later ones as Resized.
        assert_eq!(window_geometry(&opened(size)), Some(size));
        assert_eq!(window_geometry(&window::Event::Resized(size)), Some(size));
        assert_eq!(window_geometry(&window::Event::Focused), None);
        drop(app.update(Message::WindowResized(main, size)));
        // A text field's context menu is a popup surface with its own size.
        let popup = window::Id::unique();
        let menu = iced::Size::new(240.0, 72.0);
        for event in [opened(menu), window::Event::Resized(menu)] {
            let size = window_geometry(&event).expect("popup geometry");
            drop(app.update(Message::WindowResized(popup, size)));
        }
        assert_eq!(app.window_size, size);
    }

    #[test]
    fn review_discovery_catches_up_only_when_the_main_window_regains_focus() {
        let mut app = editor();
        let main = window::Id::RESERVED;
        let other = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        app.window_focused = true;
        let watch = |app: &mut Editor, root: &str, repository: &str| {
            let tab = add(app, root, None);
            drop(
                app.tab_mut(tab).unwrap().review.set_source(Some(
                    pull_request_review::ReviewSource {
                        repository: cagents::github::GitHubRepoKey::new(
                            "github.com",
                            None,
                            "owner",
                            repository,
                        )
                        .unwrap(),
                        worktree: root.into(),
                    },
                )),
            );
        };
        watch(&mut app, "/first", "first");
        for (window, focused) in [(other, false), (other, true), (main, true)] {
            drop(app.update(Message::WindowFocused(window, focused)));
            assert!(app.window_focused);
            assert_eq!(app.review_requests.snapshots().count(), 0);
        }
        drop(app.update(Message::WindowFocused(main, false)));
        assert!(!app.window_focused);
        assert_eq!(app.review_requests.snapshots().count(), 0);
        drop(app.update(Message::WindowFocused(main, true)));
        assert!(app.window_focused);
        assert_eq!(app.review_requests.snapshots().count(), 1);

        // A newly bound repository exposes a second, observable catch-up
        // pass: duplicate focus events must not start discovery again.
        watch(&mut app, "/second", "second");
        let revision = app.review_requests.revision();
        for (window, focused) in [(main, true), (other, false), (other, true)] {
            drop(app.update(Message::WindowFocused(window, focused)));
            assert_eq!(app.review_requests.revision(), revision);
            assert_eq!(app.review_requests.snapshots().count(), 1);
        }
        drop(app.update(Message::WindowFocused(main, false)));
        drop(app.update(Message::WindowFocused(main, true)));
        assert_eq!(app.review_requests.snapshots().count(), 2);
        assert_ne!(app.review_requests.revision(), revision);
    }

    #[test]
    fn control_tab_navigates_history_and_focus_loss_commits_it() {
        let mut app = editor();
        app.core.set_main_window_id(Some(window::Id::RESERVED));
        let first = add(&mut app, "/workspace", Some("a.rs"));
        let second = add(&mut app, "/workspace", Some("b.rs"));
        let third = add(&mut app, "/workspace", Some("c.rs"));
        for id in [first, second, third] {
            drop(app.update(Message::Select(id)));
        }
        let next = || {
            Message::Key(
                named_key(keyboard::key::Named::Tab, keyboard::Modifiers::CTRL),
                false,
            )
        };
        drop(app.update(next()));
        assert_eq!(app.active, Some(second));
        drop(app.update(next()));
        assert_eq!(app.active, Some(first));
        drop(app.update(Message::Key(
            named_key(
                keyboard::key::Named::Tab,
                keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
            ),
            false,
        )));
        assert_eq!(app.active, Some(second));
        drop(app.update(Message::WindowFocused(window::Id::RESERVED, false)));
        drop(app.update(next()));
        assert_eq!(app.active, Some(third));
        app.settings_open = true;
        drop(app.update(next()));
        assert_eq!(app.active, Some(third));
    }

    #[test]
    fn navigation_branches_after_a_new_visit_and_skips_closed_tabs() {
        let mut app = editor();
        let first = add(&mut app, "/one", None);
        let second = add(&mut app, "/two", None);
        let third = add(&mut app, "/three", None);
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(second));
        drop(app.update(Message::QuickOpen));
        assert!(app.quick_open.is_some());
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(second));
        app.quick_open = None;
        drop(app.update(Message::Navigate(Direction::Forward)));
        assert_eq!(app.active, Some(third));
        drop(app.update(Message::Navigate(Direction::Back)));
        drop(app.update(Message::Select(first)));
        drop(app.update(Message::Navigate(Direction::Forward)));
        assert_eq!(app.active, Some(first));
        drop(app.update(Message::CloseTab(first)));
        assert_eq!(app.active, Some(second));
        drop(app.update(Message::Navigate(Direction::Forward)));
        assert_eq!(app.active, Some(second));
    }

    #[test]
    fn closing_a_background_tab_collapses_visits_on_both_sides() {
        let mut app = editor();
        let a = add(&mut app, "/a", None);
        let b = add(&mut app, "/b", None);
        let c = add(&mut app, "/c", None);
        drop(app.update(Message::Select(b)));
        let d = add(&mut app, "/d", None);
        drop(app.update(Message::CloseTab(c)));
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(b));
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(a));
        drop(app.update(Message::Select(b)));
        drop(app.update(Message::Select(a)));
        drop(app.update(Message::CloseTab(b)));
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(a));
        assert!(app.tab(d).is_some());
    }

    #[test]
    fn navigation_restores_a_replaced_file_and_its_caret_without_losing_edits() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for file in ["a.txt", "b.txt"] {
            std::fs::write(root.join(file), "one\ntwo\n").unwrap();
        }
        let mut app = configured(&directory);
        app.settings.editor_auto_save = false;
        let id = add(&mut app, root.to_str().unwrap(), Some("a.txt"));
        load_selected(&mut app, id);
        let caret = LspPosition::new(1, 2);
        assert!(app.tab_mut(id).unwrap().runtime.move_cursor_to(caret));
        let open = app.request_file(id, "b.txt".into());
        run_tasks(&mut app, open);
        assert_eq!(app.current().unwrap().title, "b.txt");
        let back = app.update(Message::Navigate(Direction::Back));
        run_tasks(&mut app, back);
        assert_eq!(app.current().unwrap().title, "a.txt");
        assert_eq!(
            app.current().unwrap().runtime.cursor_position(),
            Some(caret)
        );
        let forward = app.update(Message::Navigate(Direction::Forward));
        run_tasks(&mut app, forward);
        assert_eq!(app.current().unwrap().title, "b.txt");
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("unsaved".into()),
                )),
            })),
        );
        let back = app.update(Message::Navigate(Direction::Back));
        run_tasks(&mut app, back);
        assert!(app.current().unwrap().runtime.is_dirty());
        assert_eq!(app.current().unwrap().title, "b.txt");
        assert!(app.current().unwrap().pending_file.is_none());
        let other = add(&mut app, "/other", None);
        drop(app.update(Message::CloseTab(id)));
        assert_eq!(app.closing, Some(id));
        drop(app.update(Message::CancelClose));
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(other));
        assert!(app.tab(id).unwrap().runtime.is_dirty());
    }

    #[test]
    fn navigation_round_trips_the_folder_listing() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", None);
        files_loaded(&mut app, id);
        drop(app.request_file(id, "a.txt".into()));
        drop(app.update(Message::FileResolved(id, 1, Ok("/workspace/a.txt".into()))));
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.current().unwrap().title, "workspace");
        assert!(app.current().unwrap().owned_file.is_none());
        drop(app.update(Message::Navigate(Direction::Forward)));
        drop(app.update(Message::FileResolved(id, 2, Ok("/workspace/a.txt".into()))));
        assert_eq!(app.current().unwrap().title, "a.txt");
    }

    #[test]
    fn navigation_drops_missing_files_and_ignores_superseded_resolutions() {
        let mut app = editor();
        let other = add(&mut app, "/other", None);
        let id = add(&mut app, "/workspace", Some("a.txt"));
        files_loaded(&mut app, id);
        drop(app.request_file(id, "b.txt".into()));
        drop(app.update(Message::FileResolved(id, 1, Ok("/workspace/b.txt".into()))));
        drop(app.update(Message::Navigate(Direction::Back)));
        drop(app.update(Message::Select(other)));
        drop(app.update(Message::FileResolved(id, 2, Ok("/workspace/a.txt".into()))));
        assert_eq!(app.active, Some(other));
        assert_eq!(app.tab(id).unwrap().title, "b.txt");
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(id));
        drop(app.update(Message::Navigate(Direction::Back)));
        drop(app.update(Message::FileResolved(id, 3, Err("missing".into()))));
        assert_eq!(app.notice.as_deref(), Some("missing"));
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(app.active, Some(other));
    }

    #[test]
    fn reordered_tabs_preserve_dirty_documents_focus_and_saved_order() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut app = configured(&directory);
        app.settings_writable = true;
        app.settings.editor_auto_save = false;
        let mut ids = Vec::new();
        for file in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(root.join(file), file).unwrap();
            let id = add(&mut app, root.to_str().unwrap(), Some(file));
            load_selected(&mut app, id);
            ids.push(id);
        }
        let active = ids[2];
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: active,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("unsaved".into()),
                )),
            })),
        );
        let text = app.tab(active).unwrap().runtime.editor_text();
        drop(app.update(Message::ReorderTab {
            card: active,
            before: Some(ids[0]),
        }));
        assert_eq!(
            app.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            [ids[2], ids[0], ids[1]]
        );
        assert_eq!(app.active, Some(active));
        assert_eq!(app.tab(active).unwrap().runtime.editor_text(), text);
        assert!(app.tab(active).unwrap().runtime.is_dirty());
        flush_session(&mut app);
        let restored = crate::preferences::load_session(&app.settings_path).unwrap();
        assert_eq!(
            restored.paths,
            [root.join("c.rs"), root.join("a.rs"), root.join("b.rs")]
        );
        assert_eq!(restored.active, Some(0));
        drop(app.update(Message::CloseTab(ids[0])));
        assert_eq!(
            app.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            [ids[2], ids[1]]
        );
        let order = app.session();
        drop(app.update(Message::ReorderTab {
            card: ids[1],
            before: Some(ids[0]),
        }));
        assert_eq!(
            app.session(),
            order,
            "a removed destination cannot turn into an append"
        );
    }

    #[test]
    fn a_tab_left_behind_while_find_was_open_still_accepts_edits() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
        std::fs::write(root.join("b.rs"), "beta\n").unwrap();
        let mut app = editor();
        let first = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, first, root, "a.rs");
        let second = add(&mut app, root.to_str().unwrap(), Some("b.rs"));
        file_loaded(&mut app, second, root, "b.rs");
        drop(app.update(Message::Select(first)));
        drop(app.update(Message::FindInFile));
        assert!(app.find_is_open());
        // Clicking another tab's title while find is open used to leave the
        // outgoing tab holding search mode, where it drops every edit.
        drop(app.update(Message::Select(second)));
        assert!(!app.find_is_open());
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            false,
        )));
        drop(app.update(Message::Select(first)));
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: first,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("typed".into()),
                )),
            })),
        );
        assert!(
            app.tab(first)
                .unwrap()
                .runtime
                .editor_text()
                .unwrap()
                .contains("typed"),
            "the tab find was opened on silently discarded the edit",
        );
    }

    #[test]
    fn find_previous_from_the_first_match_wraps_to_the_last() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for total in [3usize, 5, 7] {
            let file = format!("matches{total}.txt");
            std::fs::write(root.join(&file), "hit\n".repeat(total)).unwrap();
            let mut app = editor();
            let id = add(&mut app, root.to_str().unwrap(), Some(&file));
            file_loaded(&mut app, id, root, &file);
            drop(app.update(Message::FindInFile));
            drop(
                app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                    card: id,
                    query: "hit".into(),
                })),
            );
            assert_eq!(
                app.tab(id).unwrap().runtime.find_match_position(),
                Some((0, total))
            );
            drop(
                app.update(Message::Repository(RepositoryAction::FindPrevious {
                    card: id,
                })),
            );
            assert_eq!(
                app.tab(id).unwrap().runtime.find_match_position(),
                Some((total - 1, total)),
                "previous from the first match did not wrap for {total} matches",
            );
            drop(app.update(Message::Repository(RepositoryAction::FindNext { card: id })));
            assert_eq!(
                app.tab(id).unwrap().runtime.find_match_position(),
                Some((0, total))
            );
        }
    }

    #[test]
    fn ctrl_h_opens_find_with_its_replace_row() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, root, "a.rs");
        drop(app.update(Message::Key(
            character_key("h", keyboard::key::Code::KeyH),
            false,
        )));
        let runtime = &app.tab(id).unwrap().runtime;
        assert!(runtime.find_is_open());
        assert!(runtime.replace_is_open());
    }

    #[test]
    fn the_find_bar_does_not_swallow_other_shortcuts() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, root, "a.rs");
        drop(app.update(Message::FindInFile));
        let save = character_key("s", keyboard::key::Code::KeyS);
        assert!(
            app.handle_find_key(&save, true).is_none(),
            "find claimed Ctrl+S, which reads as a data-loss risk",
        );
        // Left and Right belong to the query input's caret.
        for arrow in [
            keyboard::key::Named::ArrowLeft,
            keyboard::key::Named::ArrowRight,
        ] {
            assert!(
                app.handle_find_key(&named_key(arrow, keyboard::Modifiers::empty()), true)
                    .is_none(),
            );
        }
        let sidebar_open = app.sidebar_open;
        drop(app.update(Message::Key(
            character_key("b", keyboard::key::Code::KeyB),
            false,
        )));
        assert_ne!(
            app.sidebar_open, sidebar_open,
            "no shortcut reached the shortcut table while the find bar was open",
        );
        assert!(app.find_is_open(), "an unrelated chord closed the find bar");
    }

    #[test]
    fn standalone_find_tracks_real_edits_undo_redo_and_preserves_selection_on_close() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("a.rs"), "hit hit\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, root, "a.rs");
        drop(app.update(Message::FindInFile));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card: id,
                query: "hit".into(),
            })),
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, 2))
        );
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("changed".into()),
                )),
            })),
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some("changed hit\n")
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, 1))
        );
        drop(app.update(Message::Repository(RepositoryAction::Undo { card: id })));
        assert_eq!(
            app.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some("hit hit\n")
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, 2))
        );
        drop(app.update(Message::Repository(RepositoryAction::Redo { card: id })));
        assert_eq!(
            app.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some("changed hit\n")
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, 1))
        );
        assert!(app.find_is_open());
        drop(app.update(Message::Repository(RepositoryAction::FindNext { card: id })));
        let cursor = app.tab(id).unwrap().runtime.cursor_position();
        let selection = app.tab(id).unwrap().runtime.selected_text();
        assert_eq!(selection.as_deref(), Some("hit"));
        drop(app.update(Message::Repository(RepositoryAction::CloseFind {
            card: id,
        })));
        assert!(!app.find_is_open());
        assert_eq!(app.tab(id).unwrap().runtime.cursor_position(), cursor);
        assert_eq!(app.tab(id).unwrap().runtime.selected_text(), selection);
    }

    #[test]
    fn standalone_find_leaves_captured_buffer_keys_to_their_owner() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("a.rs"), "hit\nhit\nhit\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, root, "a.rs");
        drop(app.update(Message::FindInFile));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card: id,
                query: "hit".into(),
            })),
        );
        for key in [
            keyboard::key::Named::Enter,
            keyboard::key::Named::ArrowUp,
            keyboard::key::Named::ArrowDown,
            keyboard::key::Named::Escape,
        ] {
            let event = named_key(key, keyboard::Modifiers::empty());
            assert!(
                app.handle_find_key(&event, true).is_none(),
                "captured buffer key was claimed: {key:?}"
            );
            let cursor = app.tab(id).unwrap().runtime.cursor_position();
            let selection = app.tab(id).unwrap().runtime.selected_text();
            drop(app.update(Message::Key(event, true)));
            assert_eq!(
                app.tab(id).unwrap().runtime.find_match_position(),
                Some((0, 3))
            );
            assert_eq!(app.tab(id).unwrap().runtime.cursor_position(), cursor);
            assert_eq!(app.tab(id).unwrap().runtime.selected_text(), selection);
            assert!(app.find_is_open());
        }
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            false,
        )));
        assert!(!app.find_is_open());
    }

    #[test]
    fn digit_chords_fire_from_the_physical_digit_row() {
        let mut app = editor();
        app.shortcuts.toggle_sidebar = "Ctrl+1".into();
        let sidebar_open = app.sidebar_open;
        // Layouts that shift the digit row report a symbol as the logical key,
        // which is why the canonical matcher consults the physical digit.
        let key = keyboard::Key::Character("!".into());
        drop(app.update(Message::Key(
            keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Digit1),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::CTRL,
                text: None,
                repeat: false,
            },
            false,
        )));
        assert_ne!(
            app.sidebar_open, sidebar_open,
            "the configured digit chord never fired",
        );
    }

    fn dialog_scroll_step(
        app: &Editor,
        tree: &mut iced::advanced::widget::Tree,
        id: widget::Id,
        task: Task<Message>,
    ) -> f32 {
        use iced::advanced::{Layout, layout, renderer::Headless, widget::Operation};
        use iced::{Size, futures::StreamExt};
        struct Probe(widget::Id, Option<f32>);
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                _: iced::Rectangle,
                _: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn iced::advanced::widget::operation::Scrollable,
            ) {
                if id == Some(&self.0) {
                    self.1 = Some(translation.y);
                }
            }
        }
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let renderer = executor
            .block_on(<cosmic::Renderer as Headless>::new(
                iced::Font::DEFAULT,
                iced::Pixels::from(16),
                Some("tiny-skia"),
            ))
            .unwrap();
        let mut view = app.dialog().unwrap();
        tree.diff(view.as_widget_mut());
        let node = view.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1000.0, 800.0)),
        );
        executor.block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Widget(mut operation) = action {
                        view.as_widget_mut().operate(
                            tree,
                            Layout::new(&node),
                            &renderer,
                            operation.as_mut(),
                        );
                    }
                }
            }
        });
        let mut probe = Probe(id, None);
        view.as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut probe);
        probe.1.expect("dialog result scrollable is mounted")
    }

    #[test]
    fn quick_open_keyboard_selection_stays_visible_and_queries_reset_scroll() {
        use iced::advanced::widget::Tree;
        let mut app = editor();
        let directory = tempfile::tempdir().unwrap();
        add(&mut app, directory.path().to_str().unwrap(), None);
        drop(app.update(Message::QuickOpen));
        app.quick_open.as_mut().unwrap().list(
            (0..40)
                .map(|index| PathBuf::from(format!("file-{index}.rs")))
                .collect(),
        );
        let mut tree = Tree::new(app.dialog().unwrap().as_widget());
        let id = widget::Id::new("ceditor.quick-open.results");
        // Up wraps from the first to the last result, far beyond the viewport.
        let previous = app.update(Message::QuickOpenPrevious);
        assert!(dialog_scroll_step(&app, &mut tree, id.clone(), previous) > 1000.0);
        let next = app.update(Message::QuickOpenNext);
        assert_eq!(dialog_scroll_step(&app, &mut tree, id.clone(), next), 0.0);
        let previous = app.update(Message::QuickOpenPrevious);
        assert!(dialog_scroll_step(&app, &mut tree, id.clone(), previous) > 1000.0);
        // Every row still matches, so shorter content can't clamp the scroll
        // and disguise a missing reveal operation.
        let query = app.update(Message::QuickOpenQueryChanged("file".into()));
        assert_eq!(dialog_scroll_step(&app, &mut tree, id, query), 0.0);
    }

    #[test]
    fn editor_settings_navigation_reveals_the_content_start() {
        use iced::advanced::widget::Tree;
        let mut app = editor();
        app.settings_open = true;
        app.settings_category = SettingsCategory::Keyboard;
        let mut tree = Tree::new(app.dialog().unwrap().as_widget());
        let id = cagents_ui_kit::settings_widgets::content_id();
        let scroll = || {
            iced::widget::operation::scroll_to(
                id.clone(),
                iced::widget::operation::AbsoluteOffset { x: 0.0, y: 300.0 },
            )
        };
        assert!(dialog_scroll_step(&app, &mut tree, id.clone(), scroll()) > 0.0);
        let category = app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard));
        assert_eq!(
            dialog_scroll_step(&app, &mut tree, id.clone(), category),
            0.0
        );
        assert!(dialog_scroll_step(&app, &mut tree, id.clone(), scroll()) > 0.0);
        let query = app.update(Message::SettingsSearchChanged("keyboard".into()));
        assert_eq!(dialog_scroll_step(&app, &mut tree, id, query), 0.0);
    }

    #[test]
    fn quick_open_is_driveable_from_the_keyboard() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
        std::fs::write(root.join("b.rs"), "beta\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), None);
        drop(
            app.update(Message::Repository(RepositoryAction::FilesLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: root.to_path_buf(),
                    path: ".".into(),
                    generation: 1,
                },
                result: repository_widget::load_directory_files(root),
            })),
        );
        drop(app.update(Message::QuickOpen));
        let selection = |app: &Editor| app.quick_open.as_ref().unwrap().selection();
        let palette = app.quick_open.as_ref().expect("quick open did not open");
        let results: Vec<_> = (0..)
            .map_while(|index| palette.path(index).map(Path::to_path_buf))
            .collect();
        assert_eq!(results.len(), 2, "quick open listed {results:?}");
        assert_eq!(selection(&app), 0);
        let down = named_key(
            keyboard::key::Named::ArrowDown,
            keyboard::Modifiers::empty(),
        );
        drop(app.update(Message::Key(down.clone(), false)));
        assert_eq!(selection(&app), 1);
        // Down from the last row wraps, and Up from the first row wraps back.
        drop(app.update(Message::Key(down, false)));
        assert_eq!(selection(&app), 0);
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::ArrowUp, keyboard::Modifiers::empty()),
            false,
        )));
        assert_eq!(selection(&app), 1);
        let selected = results[1].clone();
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::Enter, keyboard::Modifiers::empty()),
            false,
        )));
        assert!(
            app.quick_open.is_none(),
            "Enter did not open the selected result"
        );
        assert_eq!(
            app.tab(id)
                .unwrap()
                .pending_file
                .as_ref()
                .map(|pending| pending.path.clone()),
            Some(selected),
        );
    }

    fn caret(app: &Editor, id: CardId) -> Option<(usize, usize)> {
        let status = app.tab(id)?.runtime.caret_status()?;
        Some((status.line, status.column))
    }

    #[test]
    fn go_to_line_moves_the_caret_from_the_palette() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
        file_loaded(&mut app, id, root, "notes.txt");
        assert_eq!(caret(&app, id), Some((1, 1)));
        drop(app.update(Message::GoToLine));
        let palette = app.quick_open.as_ref().expect("Go to line opened nothing");
        assert_eq!(palette.query, ":");
        // Nothing to choose until a number is typed.
        assert!(palette.path(0).is_none());
        drop(app.update(Message::QuickOpenActivate));
        assert!(app.quick_open.is_some());
        drop(app.update(Message::QuickOpenQueryChanged(":3:2".into())));
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::Enter, keyboard::Modifiers::empty()),
            false,
        )));
        assert!(app.quick_open.is_none());
        assert_eq!(caret(&app, id), Some((3, 2)));
        // The chord closes the palette it opened, and Quick open's chord
        // turns it into a file search.
        drop(app.update(Message::GoToLine));
        drop(app.update(Message::GoToLine));
        assert!(app.quick_open.is_none());
        drop(app.update(Message::GoToLine));
        drop(app.update(Message::QuickOpen));
        let palette = app
            .quick_open
            .as_ref()
            .expect("Quick open closed Go to line");
        assert_eq!(palette.query, "");
        // And the other way round; then Quick open's chord closes its own.
        drop(app.update(Message::GoToLine));
        assert_eq!(app.quick_open.as_ref().map(|p| p.query.as_str()), Some(":"));
        drop(app.update(Message::QuickOpen));
        drop(app.update(Message::QuickOpen));
        assert!(app.quick_open.is_none());
    }

    #[test]
    fn closing_quick_open_gives_the_keyboard_back_to_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "one\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
        file_loaded(&mut app, id, root, "notes.txt");
        let focus = app.focus_active_editor().units();
        assert!(focus > 0);
        drop(app.update(Message::QuickOpen));
        let escape = app.update(Message::Key(
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            false,
        ));
        assert!(app.quick_open.is_none());
        assert_eq!(escape.units(), focus);
        drop(app.update(Message::QuickOpen));
        assert_eq!(app.update(Message::CloseQuickOpen).units(), focus);
        // The chord that opened it closes it the same way.
        drop(app.update(Message::GoToLine));
        assert_eq!(app.update(Message::GoToLine).units(), focus);
        assert!(app.quick_open.is_none());
    }

    #[test]
    fn a_finished_walk_keeps_the_chosen_file_and_ignores_an_earlier_palette() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = editor();
        add(&mut app, directory.path().to_str().unwrap(), None);
        drop(app.update(Message::QuickOpen));
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let palette = app.quick_open.as_mut().unwrap();
        palette.list(paths(&["b.rs", "d.rs"]));
        let stale = palette.listed(paths(&["stale.rs"]));
        drop(app.update(Message::QuickOpenNext));
        let palette = app.quick_open.as_ref().unwrap();
        let chosen = palette.path(palette.selection()).unwrap().to_path_buf();
        // The full listing puts other files around the one the reader moved
        // to; the selection follows it rather than its old row.
        let listed = palette.listed(paths(&["a.rs", "b.rs", "c.rs", "d.rs"]));
        drop(app.update(listed));
        let palette = app.quick_open.as_ref().unwrap();
        assert_eq!(palette.path(palette.selection()), Some(chosen.as_path()));
        assert_eq!(palette.path(3), Some(Path::new("d.rs")));
        // So does the file a typed query showed first, which Enter would
        // have opened, even when a better match arrives.
        drop(app.update(Message::QuickOpenQueryChanged("b".into())));
        let listed = app
            .quick_open
            .as_ref()
            .unwrap()
            .listed(paths(&["a/b.rs", "b", "b.rs"]));
        drop(app.update(listed));
        let palette = app.quick_open.as_ref().unwrap();
        assert_eq!(palette.path(0), Some(Path::new("b")));
        assert_eq!(palette.path(palette.selection()), Some(Path::new("b.rs")));
        // A click names its file, so it opens that file whatever row it
        // now sits on.
        drop(app.update(Message::QuickOpenPick(Some(PathBuf::from("a/b.rs")))));
        assert!(app.quick_open.is_none());
        // A reader who hasn't moved or typed stays at the top of the fuller
        // list.
        drop(app.update(Message::QuickOpen));
        let palette = app.quick_open.as_mut().unwrap();
        palette.list(paths(&["b.rs"]));
        let listed = palette.listed(paths(&["a.rs", "b.rs"]));
        drop(app.update(listed));
        let palette = app.quick_open.as_ref().unwrap();
        assert_eq!(palette.selection(), 0);
        assert_eq!(palette.path(0), Some(Path::new("a.rs")));
        // The first palette's walk finishing late changes nothing.
        drop(app.update(stale));
        let palette = app.quick_open.as_ref().unwrap();
        assert_eq!(palette.path(0), Some(Path::new("a.rs")));
        assert_eq!(palette.path(1), Some(Path::new("b.rs")));
        assert_eq!(palette.path(2), None);
    }

    #[test]
    fn go_to_line_waits_for_a_file_still_opening() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
        files_loaded(&mut app, id);
        assert!(app.tab(id).unwrap().runtime.document_opening());
        drop(app.update(Message::GoToLine));
        drop(app.update(Message::QuickOpenQueryChanged(":3:2".into())));
        drop(app.update(Message::QuickOpenActivate));
        assert!(app.quick_open.is_none(), "Go to line waited in the palette");
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: root.to_path_buf(),
                    path: "notes.txt".into(),
                    generation: 1,
                },
                result: cagents_ui_kit::editor::load_file(
                    root,
                    Path::new("notes.txt"),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        assert_eq!(caret(&app, id), Some((3, 2)));
    }

    #[test]
    fn a_path_with_a_line_moves_to_the_tab_that_has_the_file_open() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "one\n").unwrap();
        std::fs::write(root.join("other.txt"), "a\nb\nc\nd\n").unwrap();
        let mut app = editor();
        let owner = add(&mut app, root.to_str().unwrap(), Some("other.txt"));
        file_loaded(&mut app, owner, &root, "other.txt");
        let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
        assert_ne!(owner, id);
        file_loaded(&mut app, id, &root, "notes.txt");
        drop(app.update(Message::QuickOpen));
        app.quick_open
            .as_mut()
            .unwrap()
            .list(vec![PathBuf::from("notes.txt"), PathBuf::from("other.txt")]);
        drop(app.update(Message::QuickOpenQueryChanged("other:3".into())));
        drop(app.update(Message::QuickOpenActivate));
        let request = app.tab(id).unwrap().pending_file.as_ref().unwrap().request;
        drop(app.update(Message::FileResolved(
            id,
            request,
            Ok(root.join("other.txt")),
        )));
        assert_eq!(app.active, Some(owner));
        assert_eq!(caret(&app, owner), Some((3, 1)));
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("notes.txt"))
        );
    }

    #[test]
    fn a_path_with_a_line_opens_the_file_at_that_line() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "one\n").unwrap();
        std::fs::write(root.join("other.txt"), "a\nb\nc\nd\n").unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
        file_loaded(&mut app, id, &root, "notes.txt");
        drop(app.update(Message::QuickOpen));
        app.quick_open
            .as_mut()
            .unwrap()
            .list(vec![PathBuf::from("notes.txt"), PathBuf::from("other.txt")]);
        drop(app.update(Message::QuickOpenQueryChanged("oth:3".into())));
        drop(app.update(Message::QuickOpenActivate));
        let pending = app.tab(id).unwrap().pending_file.as_ref().unwrap();
        assert_eq!(pending.path, Path::new("other.txt"));
        assert_eq!(
            pending.line,
            Some(LineTarget {
                line: 3,
                column: None
            })
        );
        let request = pending.request;
        drop(app.update(Message::FileResolved(
            id,
            request,
            Ok(root.join("other.txt")),
        )));
        // The second open is the tab's second load.
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: root.clone(),
                    path: "other.txt".into(),
                    generation: 2,
                },
                result: cagents_ui_kit::editor::load_file(
                    &root,
                    Path::new("other.txt"),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        assert_eq!(caret(&app, id), Some((3, 1)));
        // A line of the file already open moves there without reopening it.
        drop(app.update(Message::QuickOpen));
        app.quick_open
            .as_mut()
            .unwrap()
            .list(vec![PathBuf::from("other.txt")]);
        drop(app.update(Message::QuickOpenQueryChanged("other.txt:2".into())));
        drop(app.update(Message::QuickOpenActivate));
        assert!(app.tab(id).unwrap().pending_file.is_none());
        assert_eq!(caret(&app, id), Some((2, 1)));
    }

    fn completion_find_fixture() -> (Editor, tempfile::TempDir, CardId, LspDocumentId) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("code.rs"), "tail tail\n").unwrap();
        let mut app = editor();
        let card = add(
            &mut app,
            directory.path().to_str().unwrap(),
            Some("code.rs"),
        );
        load_selected(&mut app, card);
        app.lsp = LspManager::new(AppSettings::default().language_servers);
        app.language_server_assistance = true;
        app.tab_mut(card).unwrap().runtime.resync_lsp();
        drop(app.drain(card));
        let doc = app.tab(card).unwrap().runtime.lsp_document().unwrap();
        assert!(app.lsp.document_version(doc).is_some());
        (app, directory, card, doc)
    }

    /// #7795: completion and symbol information ask about the caret, which
    /// Preview does not show, so they wait for Edit; a diagnostic clicked
    /// from Preview shows the buffer with the caret on its line.
    #[test]
    fn language_actions_wait_for_the_buffer_and_a_diagnostic_click_shows_it() {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = executor.enter();
        let (mut app, _directory, card, doc) = completion_find_fixture();
        drop(
            app.tab_mut(card)
                .unwrap()
                .runtime
                .update(RepositoryAction::ApplyMarkdownMode {
                    card,
                    preview: true,
                }),
        );
        drop(app.update(Message::Complete));
        drop(app.update(Message::Hover));
        let tab = app.tab_mut(card).unwrap();
        assert!(tab.attachment.completion_request().is_none());
        assert!(tab.attachment.take_hover_request().is_none());

        let version = app.lsp.document_version(doc).unwrap();
        assert!(app.tab_mut(card).unwrap().attachment.accept_diagnostics(
            Vec::new(),
            version,
            Some(version)
        ));
        let at = LspPosition::new(0, 5);
        drop(app.update(Message::Jump(card, at)));
        let runtime = &app.tab(card).unwrap().runtime;
        assert!(runtime.editable_surface_visible());
        assert_eq!(runtime.cursor_position(), Some(at));

        drop(app.update(Message::Complete));
        assert!(
            app.tab(card)
                .unwrap()
                .attachment
                .completion_request()
                .is_some()
        );
    }

    fn completion_item_for_find(label: &str) -> cagents_ui_kit::lsp::LspCompletionItem {
        cagents_ui_kit::lsp::LspCompletionItem {
            label: label.into(),
            kind: None,
            detail: None,
            documentation: None,
            sort_text: None,
            filter_text: None,
            preselect: false,
            deprecated: false,
            edit: cagents_ui_kit::lsp::LspCompletionEdit {
                range: cagents_ui_kit::lsp::LspRange::new(
                    LspPosition::new(0, 0),
                    LspPosition::new(0, 0),
                ),
                replace_range: None,
                new_text: label.into(),
                snippet: None,
            },
            additional_edits: Vec::new(),
        }
    }

    fn request_completion_for_find(app: &mut Editor, card: CardId) -> (LspRequestId, LspPosition) {
        drop(app.update(Message::Complete));
        app.tab(card)
            .unwrap()
            .attachment
            .completion_request()
            .unwrap()
    }

    fn completion_reply_for_find(
        app: &mut Editor,
        doc: LspDocumentId,
        request: LspRequestId,
        label: &str,
    ) {
        drop(app.update(Message::Lsp(
            app.lsp.generation(),
            Some(LspEvent::Completion {
                request,
                doc,
                items: vec![completion_item_for_find(label)],
            }),
        )));
    }

    fn navigate_find_key(app: &mut Editor, backwards: bool) {
        let key = keyboard::Key::Named(keyboard::key::Named::F3);
        drop(app.update(Message::Key(
            keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::F3),
                location: keyboard::Location::Standard,
                modifiers: if backwards {
                    keyboard::Modifiers::SHIFT
                } else {
                    keyboard::Modifiers::empty()
                },
                text: None,
                repeat: false,
            },
            false,
        )));
    }

    #[test]
    fn standalone_completion_callback_cannot_apply_to_an_inactive_tab() {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = executor.enter();
        let (mut app, directory, card, doc) = completion_find_fixture();
        std::fs::write(directory.path().join("other.rs"), "other buffer\n").unwrap();
        let other = add(
            &mut app,
            directory.path().to_str().unwrap(),
            Some("other.rs"),
        );
        load_selected(&mut app, other);
        drop(app.update(Message::Select(card)));
        let request = request_completion_for_find(&mut app, card);
        completion_reply_for_find(&mut app, doc, request.0, "queued");
        let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
        let version = app.lsp.document_version(doc);
        drop(app.update(Message::Select(other)));
        assert_eq!(app.active, Some(other));
        assert_eq!(
            app.tab(card).unwrap().attachment.results.completions,
            vec![target.clone()]
        );
        drop(app.update(Message::Completion(card, 0, target.clone())));
        assert_eq!(app.active, Some(other));
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("tail tail\n")
        );
        assert_eq!(
            app.tab(other).unwrap().runtime.editor_text().as_deref(),
            Some("other buffer\n")
        );
        assert!(!app.tab(card).unwrap().runtime.is_dirty());
        assert!(!app.tab(other).unwrap().runtime.is_dirty());
        assert_eq!(app.lsp.document_version(doc), version);
        assert_eq!(
            app.tab(card).unwrap().attachment.results.completions,
            vec![target]
        );

        // Returning to A and requesting a fresh answer still applies normally.
        drop(app.update(Message::Select(card)));
        let fresh = request_completion_for_find(&mut app, card);
        completion_reply_for_find(&mut app, doc, fresh.0, "fresh");
        let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
        drop(app.update(Message::Completion(card, 0, target)));
        assert_eq!(app.active, Some(card));
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("freshtail tail\n")
        );
        assert_eq!(
            app.tab(other).unwrap().runtime.editor_text().as_deref(),
            Some("other buffer\n")
        );
    }

    #[test]
    fn standalone_find_round_trip_refuses_old_completion_and_preserves_fresh_scroll_application() {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = executor.enter();
        let (mut app, _directory, card, doc) = completion_find_fixture();
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card,
                query: "tail".into(),
            })),
        );
        let shown = request_completion_for_find(&mut app, card);
        completion_reply_for_find(&mut app, doc, shown.0, "shown");
        let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
        let old = request_completion_for_find(&mut app, card);
        let version = app.lsp.document_version(doc);
        navigate_find_key(&mut app, false);
        assert_ne!(
            app.tab(card).unwrap().runtime.cursor_position(),
            Some(old.1)
        );
        assert!(
            app.tab(card)
                .unwrap()
                .attachment
                .completion_request()
                .is_none()
        );
        assert!(
            app.tab(card)
                .unwrap()
                .attachment
                .results
                .completions
                .is_empty()
        );
        navigate_find_key(&mut app, true);
        assert_eq!(
            app.tab(card).unwrap().runtime.cursor_position(),
            Some(old.1)
        );
        assert_eq!(app.lsp.document_version(doc), version);
        completion_reply_for_find(&mut app, doc, old.0, "late");
        drop(app.update(Message::Completion(card, 0, target)));
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("tail tail\n")
        );
        assert!(
            app.tab(card)
                .unwrap()
                .attachment
                .results
                .completions
                .is_empty()
        );

        let superseded = request_completion_for_find(&mut app, card);
        let fresh = request_completion_for_find(&mut app, card);
        completion_reply_for_find(&mut app, doc, superseded.0, "older");
        assert_eq!(
            app.tab(card).unwrap().attachment.completion_request(),
            Some(fresh)
        );
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: EditorAction::Scroll { lines: 2 },
            })),
        );
        assert_eq!(
            app.tab(card).unwrap().attachment.completion_request(),
            Some(fresh)
        );
        completion_reply_for_find(&mut app, doc, fresh.0, "fresh");
        let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: EditorAction::Scroll { lines: 2 },
            })),
        );
        assert_eq!(
            app.tab(card).unwrap().attachment.results.completions,
            vec![target.clone()]
        );
        drop(app.update(Message::Completion(card, 0, target)));
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("freshtail tail\n")
        );
    }

    #[test]
    fn standalone_history_change_retires_queued_completion_at_the_same_caret() {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = executor.enter();
        let (mut app, _directory, card, doc) = completion_find_fixture();
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card,
                query: "tail".into(),
            })),
        );
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card,
                action: EditorAction::Edit(widget::text_editor::Edit::Paste(Arc::new(
                    "head".into(),
                ))),
            })),
        );
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("head tail\n")
        );
        assert_eq!(
            app.tab(card).unwrap().runtime.cursor_position(),
            Some(LspPosition::new(0, 4))
        );
        for (action, text, dirty) in [
            (RepositoryAction::Undo { card }, "tail tail\n", false),
            (RepositoryAction::Redo { card }, "head tail\n", true),
        ] {
            let pending = request_completion_for_find(&mut app, card);
            let version = app.lsp.document_version(doc);
            let intent = app.tab(card).unwrap().runtime.editor_completion_intent();
            // This answer was already queued against the pre-history version.
            // The manager has no version proof in Completion itself.
            let queued = Message::Lsp(
                app.lsp.generation(),
                Some(LspEvent::Completion {
                    request: pending.0,
                    doc,
                    items: vec![completion_item_for_find("old-version")],
                }),
            );
            drop(app.update(Message::Repository(action)));
            let tab = app.tab(card).unwrap();
            assert_eq!(tab.runtime.editor_text().as_deref(), Some(text));
            assert_eq!(tab.runtime.cursor_position(), Some(pending.1));
            assert_eq!(tab.runtime.is_dirty(), dirty);
            assert_eq!(tab.runtime.editor_completion_intent(), intent);
            assert!(app.lsp.document_version(doc) > version);
            assert!(tab.attachment.completion_request().is_none());
            drop(app.update(queued));
            assert!(
                app.tab(card)
                    .unwrap()
                    .attachment
                    .results
                    .completions
                    .is_empty()
            );
            assert_eq!(
                app.tab(card).unwrap().runtime.editor_text().as_deref(),
                Some(text)
            );
        }
        let fresh = request_completion_for_find(&mut app, card);
        completion_reply_for_find(&mut app, doc, fresh.0, "fresh");
        let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
        drop(app.update(Message::Completion(card, 0, target)));
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("freshhead tail\n")
        );
    }

    #[test]
    fn standalone_deferred_find_admission_preserves_rejected_callbacks_and_retires_real_selection()
    {
        use cosmic::iced::futures::{StreamExt, executor::block_on};
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = executor.enter();
        for hidden in [false, true] {
            let (mut app, _directory, card, doc) = completion_find_fixture();
            drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
            drop(
                app.update(Message::Repository(RepositoryAction::FindOptionsChanged {
                    card,
                    option: cagents_ui_kit::ui_controls::FindOption::Regex,
                    enabled: true,
                })),
            );
            let shown = request_completion_for_find(&mut app, card);
            completion_reply_for_find(&mut app, doc, shown.0, "shown");
            let targets = app
                .tab(card)
                .unwrap()
                .attachment
                .results
                .completions
                .clone();
            let pending = request_completion_for_find(&mut app, card);
            let version = app.lsp.document_version(doc);
            app.settings_open = true;
            assert!(app.modal_open());
            drop(app.update(Message::Repository(RepositoryAction::FindNext { card })));
            app.settings_open = false;
            assert_eq!(
                app.tab(card).unwrap().attachment.completion_request(),
                Some(pending)
            );
            let task =
                app.tab_mut(card)
                    .unwrap()
                    .runtime
                    .update(RepositoryAction::FindQueryChanged {
                        card,
                        query: "tail".into(),
                    });
            let mut stream =
                iced::runtime::task::into_stream(task).expect("real deferred regex worker");
            // Only the Find future is polled; manager tasks remain on the
            // entered but undriven runtime, with no server process execution.
            let result = block_on(async {
                loop {
                    let event = stream.next().await.expect("Find produces its callback");
                    if let iced::runtime::Action::Output(
                        result @ RepositoryAction::FindLoaded { .. },
                    ) = event
                    {
                        break result;
                    }
                }
            });
            let mut stale = result.clone();
            let RepositoryAction::FindLoaded { ticket, .. } = &mut stale else {
                unreachable!()
            };
            *ticket = Default::default();
            drop(app.update(Message::Repository(stale)));
            let mut foreign = result.clone();
            let RepositoryAction::FindLoaded {
                card: foreign_card, ..
            } = &mut foreign
            else {
                unreachable!()
            };
            *foreign_card = CardId::new();
            drop(app.update(Message::Repository(foreign)));
            assert_eq!(
                app.tab(card).unwrap().attachment.results.completions,
                targets
            );
            assert_eq!(
                app.tab(card).unwrap().attachment.completion_request(),
                Some(pending)
            );
            if hidden {
                drop(app.tab_mut(card).unwrap().runtime.update(
                    RepositoryAction::ApplyMarkdownMode {
                        card,
                        preview: true,
                    },
                ));
                assert!(
                    app.tab(card)
                        .unwrap()
                        .runtime
                        .editor_focus_target(card)
                        .is_none()
                );
            }
            drop(app.update(Message::Repository(result)));
            assert_eq!(
                app.tab(card).unwrap().runtime.editor_text().as_deref(),
                Some("tail tail\n")
            );
            assert_eq!(app.lsp.document_version(doc), version);
            if hidden {
                assert_eq!(
                    app.tab(card).unwrap().runtime.cursor_position(),
                    Some(pending.1)
                );
                assert_eq!(
                    app.tab(card).unwrap().attachment.completion_request(),
                    Some(pending)
                );
                assert_eq!(
                    app.tab(card).unwrap().attachment.results.completions,
                    targets
                );
            } else {
                assert_ne!(
                    app.tab(card).unwrap().runtime.cursor_position(),
                    Some(pending.1)
                );
                assert!(
                    app.tab(card)
                        .unwrap()
                        .attachment
                        .completion_request()
                        .is_none()
                );
                assert!(
                    app.tab(card)
                        .unwrap()
                        .attachment
                        .results
                        .completions
                        .is_empty()
                );
                completion_reply_for_find(&mut app, doc, pending.0, "late");
                assert!(
                    app.tab(card)
                        .unwrap()
                        .attachment
                        .results
                        .completions
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn control_space_is_the_completion_chord() {
        use keyboard::{
            Key, Modifiers,
            key::{Code, Named, Physical},
        };

        // A modifier-held space carries no text, so the physical code is the
        // only reliable signal; the character form is the fallback.
        assert!(is_completion_chord(
            &Key::Character("x".into()),
            Physical::Code(Code::Space),
            Modifiers::CTRL
        ));
        assert!(is_completion_chord(
            &Key::Character(" ".into()),
            Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            Modifiers::CTRL
        ));
        assert!(!is_completion_chord(
            &Key::Character(" ".into()),
            Physical::Code(Code::Space),
            Modifiers::empty()
        ));
        assert!(!is_completion_chord(
            &Key::Named(Named::Enter),
            Physical::Code(Code::Enter),
            Modifiers::CTRL
        ));
    }

    #[test]
    fn settings_controls_remain_interactive_over_the_overlay() {
        let mut app = editor();
        app.settings_open = true;
        drop(app.update(Message::AutoSave(true)));
        assert!(app.settings.editor_auto_save);
    }

    #[test]
    fn document_links_deduplicate_tabs_and_keep_the_latest_pending_anchor() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("target.md");
        std::fs::write(&path, "# First\n\n# Second\n").unwrap();
        let mut app = configured(&directory);
        app.selection_epoch = 2;
        drop(app.update(Message::DocumentOpened(
            2,
            Some("second".into()),
            Editor::resolve_open(path.clone()),
        )));
        let id = app.active.unwrap();
        drop(app.update(Message::DocumentOpened(
            1,
            Some("first".into()),
            Editor::resolve_open(path.clone()),
        )));
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(
            app.tab(id).unwrap().pending_fragment.as_deref(),
            Some("second")
        );
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: directory.path().to_path_buf(),
                    path: PathBuf::from("target.md"),
                    generation: 999,
                },
                result: cagents_ui_kit::editor::load_file(
                    directory.path(),
                    Path::new("target.md"),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        assert_eq!(
            app.tab(id).unwrap().pending_fragment.as_deref(),
            Some("second")
        );
        load_selected(&mut app, id);
        assert!(app.tab(id).unwrap().pending_fragment.is_none());
        app.settings_open = true;
        drop(app.update(Message::DocumentOpened(
            2,
            Some("first".into()),
            Editor::resolve_open(path),
        )));
        assert_eq!(
            app.tab(id).unwrap().pending_fragment.as_deref(),
            Some("first")
        );
        app.settings_open = false;
        drop(app.update(Message::Select(id)));
        assert!(app.tab(id).unwrap().pending_fragment.is_none());
    }

    /// Whether `task` focuses `control`, as the window would carry it out
    /// with `control` mounted and unfocused.
    fn focuses(task: Task<Message>, control: &widget::Id) -> bool {
        focuses_while(task, control, false)
    }

    /// Whether `task` focuses `control`, as the window would carry it out
    /// with `control` mounted and unfocused beside another control, which
    /// holds the keyboard if `held_elsewhere`.
    fn focuses_while(task: Task<Message>, control: &widget::Id, held_elsewhere: bool) -> bool {
        use iced::advanced::widget::operation::{Focusable, Outcome};
        use iced::futures::{FutureExt, StreamExt};
        struct Control(bool);
        impl Focusable for Control {
            fn is_focused(&self) -> bool {
                self.0
            }
            fn focus(&mut self) {
                self.0 = true;
            }
            fn unfocus(&mut self) {
                self.0 = false;
            }
        }
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return false;
        };
        let mut asked = Control(false);
        let mut elsewhere = Control(held_elsewhere);
        let other = widget::Id::new("ceditor.test.elsewhere");
        while let Some(Some(action)) = stream.next().now_or_never() {
            let iced::runtime::Action::Widget(mut operation) = action else {
                continue;
            };
            loop {
                operation.focusable(Some(&other), iced::Rectangle::default(), &mut elsewhere);
                operation.focusable(Some(control), iced::Rectangle::default(), &mut asked);
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
        asked.0
    }

    /// Escape or Close closes the notices back on their control, rather
    /// than leaving the keyboard nowhere; a press outside leaves it where
    /// the press put it.
    #[test]
    fn dismissing_the_notices_returns_to_their_control() {
        let control = widget::Id::new(NOTICES_CONTROL_ID);
        let focuses = |task| focuses(task, &control);

        let mut app = editor();
        app.notice = Some("boom".into());
        drop(app.update(Message::Notices));
        assert!(app.notices_open);
        assert!(focuses(
            app.update(Message::DismissNotices(control.clone()))
        ));
        assert!(!app.notices_open);
        assert!(!focuses(
            app.update(Message::DismissNotices(control.clone()))
        ));

        drop(app.update(Message::Notices));
        assert!(focuses(app.update(Message::Notices)), "its control again");
        drop(app.update(Message::Notices));
        assert!(!focuses(app.update(Message::CloseNotices)), "outside");
        assert!(!app.notices_open);
    }

    /// When the last notice clears on its own while the popover is open,
    /// "Dismiss notices" goes, and the keyboard that was on it lands on the
    /// popover's close button rather than nowhere. Focus already elsewhere
    /// stays there, and while a notice remains, or once the popover is
    /// closed, focus is left alone.
    #[test]
    fn the_keyboard_moves_to_close_when_dismiss_notices_goes() {
        let close = widget::Id::new(NOTICES_CLOSE_ID);
        // A Git operation that finishes cleanly clears the last notice.
        let finished = |app: &mut Editor, id| {
            app.tab_mut(id).unwrap().mutation = Some(MutationKind::Stage);
            app.update(Message::Mutation(
                id,
                Ok(MutationOutcome::Applied { paths: Vec::new() }),
            ))
        };
        let open = |notice: &str| {
            let mut app = editor();
            let id = add(&mut app, "/workspace", None);
            app.notice = Some(notice.into());
            drop(app.update(Message::Notices));
            assert!(app.notices_open);
            (app, id)
        };

        let (mut app, id) = open("Pushing needs your approval");
        let task = finished(&mut app, id);
        assert!(!app.has_notices());
        assert!(app.notices_open, "the popover stays open on No notices");
        assert!(focuses(task, &close));

        let (mut app, id) = open("Pushing needs your approval");
        assert!(
            !focuses_while(finished(&mut app, id), &close, true),
            "the keyboard is already elsewhere, such as in the editor"
        );

        let (mut app, id) = open("Pushing needs your approval");
        app.tab_mut(id).unwrap().lsp_error = Some("rust-analyzer exited".into());
        assert!(
            !focuses(finished(&mut app, id), &close),
            "a notice is left, and Dismiss notices with it"
        );

        let (mut app, id) = open("Pushing needs your approval");
        drop(app.update(Message::Notices));
        assert!(!app.notices_open);
        assert!(
            !focuses(finished(&mut app, id), &close),
            "the popover is closed"
        );
    }

    #[test]
    fn notices_control_hides_when_there_is_nothing_to_show() {
        let app = editor();
        assert!(app.notices_control().is_none());

        let mut with_notice = editor();
        with_notice.notice = Some("boom".into());
        assert!(with_notice.notices_control().is_some());

        let mut open_empty = editor();
        open_empty.notices_open = true;
        assert!(open_empty.notices_control().is_some());
    }

    #[test]
    fn toggling_the_sidebar_flips_visibility() {
        let mut app = editor();
        assert!(app.sidebar_open);
        drop(app.update(Message::ToggleSidebar));
        assert!(!app.sidebar_open);
        let closing = app
            .sidebar_transition
            .expect("closing must animate like the cagents inspector");
        assert_eq!(closing.to, 0.0);
        drop(app.update(Message::Frame(Instant::now() + SIDEBAR_TRANSITION_DURATION)));
        assert!(app.sidebar_transition.is_none());
        assert_eq!(app.sidebar_progress(), 0.0);
        drop(app.update(Message::ToggleSidebar));
        assert!(app.sidebar_open);
        assert!(app.sidebar_transition.is_some());
    }

    #[test]
    fn sidebar_can_switch_to_changes_for_a_git_tab() {
        let mut app = editor();
        assert_eq!(app.sidebar_panel, WorktreePanel::Files);
        drop(
            app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
                panel: WorktreePanel::Changes,
            })),
        );
        assert_eq!(app.sidebar_panel, WorktreePanel::Changes);
        drop(
            app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
                panel: WorktreePanel::Files,
            })),
        );
        assert_eq!(app.sidebar_panel, WorktreePanel::Files);
    }

    #[test]
    fn settings_opens_from_the_sidebar_footer() {
        let mut app = editor();
        assert!(!app.settings_open);
        drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
        assert!(app.settings_open);
        drop(app.update(Message::Settings));
        assert!(!app.settings_open);
    }

    #[test]
    fn tabs_shrink_with_their_count_and_hold_their_width_under_the_pointer() {
        let mut app = editor();
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Measured(1_500.0))));
        let ids: Vec<_> = (0..3)
            .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
            .collect();
        let roomy = app.tab_width();
        assert!(
            roomy >= 136.0,
            "three tabs keep a comfortable width: {roomy}"
        );
        for index in 3..11 {
            add(&mut app, "/workspace", Some(&format!("{index}.rs")));
        }
        let crowded = app.tab_width();
        assert!(crowded < roomy, "eleven tabs share the strip: {crowded}");
        assert!(crowded >= cagents_ui_kit::tab_strip::SHRUNK_TAB_WIDTH);
        // Closing under the pointer keeps the width, so the next close
        // control comes to rest where the pointer is.
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Hover(true))));
        drop(app.update(Message::CloseTab(ids[0])));
        assert_eq!(app.tab_width(), crowded);
        // A tab added under the pointer, by its New note control, is
        // made room for, and closes after it hold that width again.
        for index in 11..14 {
            add(&mut app, "/workspace", Some(&format!("{index}.rs")));
        }
        let added = app.tab_width();
        drop(app.update(Message::CloseTab(ids[1])));
        assert_eq!(app.tab_width(), added);
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Hover(false))));
        assert!(app.tab_width() > added);
    }

    #[test]
    fn selecting_a_tab_scrolls_only_when_it_is_out_of_view() {
        let mut app = editor();
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Measured(600.0))));
        let ids: Vec<_> = (0..11)
            .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
            .collect();
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Scrolled(0.0))));
        drop(app.update(Message::Select(ids[1])));
        assert!(
            app.reveal_active_tab().units() == 0,
            "a tab in view stays put"
        );
        drop(app.update(Message::Select(ids[10])));
        assert!(
            app.reveal_active_tab().units() > 0,
            "a tab out of view scrolls"
        );
        // A window too narrow to show it brings the active tab back into view.
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Scrolled(0.0))));
        drop(app.update(Message::Select(ids[3])));
        assert_eq!(app.reveal_active_tab().units(), 0);
        assert!(
            app.tab_strip_event(chrome::TabStripEvent::Measured(220.0))
                .units()
                > 0
        );
        // A wider one leaves the strip where it was scrolled.
        assert_eq!(
            app.tab_strip_event(chrome::TabStripEvent::Measured(600.0))
                .units(),
            0
        );
    }

    #[test]
    fn escape_backs_out_of_settings_and_the_close_prompt() {
        let escape = || {
            Message::Key(
                named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
                false,
            )
        };
        let mut app = editor();
        drop(app.update(Message::Settings));
        drop(app.update(Message::Key(
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            true,
        )));
        assert!(
            app.settings_open,
            "a menu or field that took Escape goes first"
        );
        app.settings_reset_confirm = true;
        drop(app.update(escape()));
        assert!(app.settings_open, "the pending reset goes first");
        assert!(!app.settings_reset_confirm);
        drop(app.update(escape()));
        assert!(!app.settings_open);

        let id = add(&mut app, "/workspace", Some("a.rs"));
        app.closing = Some(id);
        drop(app.update(escape()));
        assert_eq!(app.closing, None);
        assert!(app.tab(id).is_some(), "the tab stays open");
    }

    #[test]
    fn the_window_title_names_the_active_file_its_folder_and_unsaved_changes() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("notes.txt"), "saved\n").unwrap();
        let mut app = configured(&directory);
        assert_eq!(app.window_title(), "ceditor");
        let root = directory.path().to_str().unwrap();
        let folder = directory
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        add(&mut app, root, None);
        assert_eq!(app.window_title(), format!("{folder} — ceditor"));
        let file = add(&mut app, root, Some("notes.txt"));
        load_selected(&mut app, file);
        assert_eq!(
            app.window_title(),
            format!("notes.txt — {folder} — ceditor")
        );
        paste(&mut app, file, "unsaved ");
        assert_eq!(
            app.window_title(),
            format!("• notes.txt — {folder} — ceditor")
        );
        // A file named as another tab's is told apart as its tab is.
        std::fs::create_dir(directory.path().join("sub")).unwrap();
        std::fs::write(directory.path().join("sub/notes.txt"), "other\n").unwrap();
        add(&mut app, root, Some("sub/notes.txt"));
        assert_eq!(
            app.window_title(),
            format!("notes.txt · sub — {folder} — ceditor")
        );
    }

    #[test]
    fn the_tab_that_slides_under_the_pointer_after_a_close_is_the_hovered_one() {
        let mut app = editor();
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Measured(1_500.0))));
        let ids: Vec<_> = (0..11)
            .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
            .collect();
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::Hover(true))));
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::HoverTab(ids[3]))));
        drop(app.update(Message::CloseTab(ids[3])));
        assert!(
            app.tab_hovered(ids[4]),
            "the next tab's close control is under the pointer"
        );
        // The last tab leaves nothing in its place.
        drop(app.update(Message::TabStrip(chrome::TabStripEvent::HoverTab(ids[10]))));
        drop(app.update(Message::CloseTab(ids[10])));
        assert!(app.tabs.iter().all(|tab| !app.tab_hovered(tab.id)));
    }

    #[test]
    fn filter_files_brings_a_hidden_file_list_into_view() {
        let mut app = editor();
        let plain = add(&mut app, "/plain", None);
        app.sidebar_panel = WorktreePanel::Changes;
        drop(app.filter_files());
        assert_eq!(
            app.sidebar_panel,
            WorktreePanel::Changes,
            "a folder without Git leaves the Git tabs' panel alone"
        );
        assert!(app.tab(plain).unwrap().navigation.files_filter_open());

        let id = add(&mut app, "/workspace", None);
        app.tab_mut(id).unwrap().git = true;
        drop(app.update(Message::ToggleSidebar));
        assert!(!app.sidebar_open);
        let task = app.filter_files().unwrap();
        assert!(app.sidebar_open);
        assert_eq!(app.sidebar_panel, WorktreePanel::Files);
        assert!(app.tab(id).unwrap().navigation.files_filter_open());
        let key = app
            .tab(id)
            .unwrap()
            .navigation
            .active_worktree()
            .cloned()
            .unwrap();
        assert!(focuses(task, &sidebar::files_filter_focus_id(&key)));
        // The sidebar mounts at once, so the filter is there to take focus.
        assert!(app.sidebar_mounted());
        // Pressed again with the list hidden, the filter stays open.
        drop(app.update(Message::ToggleSidebar));
        drop(app.filter_files());
        assert!(app.sidebar_open);
        assert!(app.tab(id).unwrap().navigation.files_filter_open());
        // With the list in view it toggles, as the list's own control does.
        drop(app.filter_files());
        assert!(!app.tab(id).unwrap().navigation.files_filter_open());
    }

    #[test]
    fn worktrees_are_offered_only_where_they_mean_something() {
        let mut app = editor();
        assert!(!app.worktrees_relevant(), "the empty window");
        let id = add(&mut app, "/workspace", Some("a.rs"));
        assert!(!app.worktrees_relevant(), "a folder without Git");
        app.tab_mut(id).unwrap().git = true;
        assert!(app.worktrees_relevant());
        app.tab_mut(id).unwrap().git = false;
        app.checkout_history_open = true;
        assert!(app.worktrees_relevant(), "while its history is open");
        app.checkout_history_open = false;
        app.checkout_history = vec![cagents::repository::WorktreeOperationReport {
            operation_id: cagents::model::OperationId::new(),
            generation: 1,
            request: None,
            state: cagents::repository::WorktreeOperationState::Prepared,
            outcome: None,
            detail: String::new(),
            created_at_unix_ms: 0,
        }];
        assert!(app.worktrees_relevant(), "once there is a history");
    }

    #[test]
    fn settings_category_selection_works_while_settings_is_open() {
        let mut app = editor();
        app.settings_open = true;
        drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard)));
        assert_eq!(app.settings_category, SettingsCategory::Keyboard);
    }

    /// Runs the preference write `update` handed to the blocking pool. Unit
    /// tests have no executor to drain a `Task`, and the persisted bytes are
    /// the contract under test.
    fn flush_settings(app: &mut Editor) {
        app.capture_settings(false).run().unwrap();
    }

    fn flush_assistance(app: &mut Editor) {
        let settings = app.settings_write();
        let enabled = app.language_server_assistance;
        app.capture_preference(PreferenceWrite::Assistance { settings, enabled })
            .run()
            .unwrap();
    }

    fn flush_session(app: &mut Editor) {
        let session = app.session();
        app.capture_preference(PreferenceWrite::Session(session))
            .run()
            .unwrap();
    }

    #[test]
    fn a_second_editors_preference_save_keeps_the_first_editors_change() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);

        first.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut first);
        second.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
        flush_settings(&mut second);

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(persisted.editor_wrap_lines, !defaults.editor_wrap_lines);
        assert_eq!(
            persisted.editor_syntax_theme,
            settings::EditorSyntaxTheme::Mocha
        );
    }

    #[test]
    fn a_preference_save_keeps_another_editors_cleared_value() {
        let directory = tempfile::tempdir().unwrap();
        let initial = AppSettings {
            editor_font_size: Some(18.0),
            ..AppSettings::default()
        };
        settings::save(directory.path().join("settings.toml"), &initial).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);

        first.settings.editor_font_size = None;
        flush_settings(&mut first);
        second.settings.editor_auto_save = !initial.editor_auto_save;
        flush_settings(&mut second);

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(persisted.editor_font_size, None);
        assert_eq!(persisted.editor_auto_save, !initial.editor_auto_save);
    }

    #[test]
    fn the_base_advances_only_after_a_successful_save() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut app = loaded(&directory);

        app.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut app);
        assert_eq!(
            settings::load(&app.settings_path)
                .unwrap()
                .editor_wrap_lines,
            !defaults.editor_wrap_lines
        );
        app.settings.editor_wrap_lines = defaults.editor_wrap_lines;
        flush_settings(&mut app);
        assert_eq!(
            settings::load(&app.settings_path)
                .unwrap()
                .editor_wrap_lines,
            defaults.editor_wrap_lines
        );

        app.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        let path = app.settings_path.clone();
        app.settings_path = directory.path().join("blocked");
        std::fs::create_dir(&app.settings_path).unwrap();
        assert!(app.capture_settings(false).run().is_err());
        app.settings_path = path;
        flush_settings(&mut app);
        assert_eq!(
            settings::load(&app.settings_path)
                .unwrap()
                .editor_wrap_lines,
            !defaults.editor_wrap_lines
        );
    }

    #[test]
    fn reset_all_settings_replaces_the_file_whole() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);

        first.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut first);
        second.settings.editor_auto_save = !defaults.editor_auto_save;
        flush_settings(&mut second);
        first.settings_open = true;
        drop(first.update(Message::ResetSettings));
        let task = first.update(Message::ResetSettings);
        run_tasks(&mut first, task);

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(
            toml::Value::try_from(persisted).unwrap(),
            toml::Value::try_from(defaults).unwrap()
        );
    }

    #[test]
    fn a_save_that_overtakes_a_reset_still_resets() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);
        second.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut second);

        first.settings = AppSettings::default();
        let reset = first.capture_settings(true);
        first.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
        let newer = first.capture_settings(false);
        // The blocking pool finishes the newer capture first; the reset it
        // supersedes is then dropped, so the newer write must carry it.
        newer.run().unwrap();
        reset.run().unwrap();

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(persisted.editor_wrap_lines, defaults.editor_wrap_lines);
        assert_eq!(
            persisted.editor_syntax_theme,
            settings::EditorSyntaxTheme::Mocha
        );

        // Once the reset is written, later saves merge again.
        second.settings.editor_auto_save = !defaults.editor_auto_save;
        flush_settings(&mut second);
        first.settings.editor_font_size = Some(17.0);
        first.capture_settings(false).run().unwrap();
        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(persisted.editor_auto_save, !defaults.editor_auto_save);
        assert_eq!(persisted.editor_font_size, Some(17.0));
    }

    #[test]
    fn a_save_after_a_failed_reset_still_resets() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);
        second.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut second);

        let path = first.settings_path.clone();
        first.settings_path = directory.path().join("blocked");
        std::fs::create_dir(&first.settings_path).unwrap();
        first.settings = AppSettings::default();
        assert!(first.capture_settings(true).run().is_err());
        first.settings_path = path;
        // The reset never reached the disk, so the next save must still
        // replace the file rather than merge over another editor's change.
        first.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
        first.capture_settings(false).run().unwrap();

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(persisted.editor_wrap_lines, defaults.editor_wrap_lines);
        assert_eq!(
            persisted.editor_syntax_theme,
            settings::EditorSyntaxTheme::Mocha
        );
    }

    #[test]
    fn an_assistance_save_after_a_failed_reset_completes_the_reset() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);
        second.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut second);

        let path = first.settings_path.clone();
        first.settings_path = directory.path().join("blocked");
        std::fs::create_dir(&first.settings_path).unwrap();
        first.settings = AppSettings::default();
        assert!(first.capture_settings(true).run().is_err());
        first.settings_path = path;
        // Storage recovers and the next write this editor makes is the
        // assistance preference, which also carries settings.toml.
        first.language_server_assistance = true;
        flush_assistance(&mut first);

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(
            toml::Value::try_from(persisted).unwrap(),
            toml::Value::try_from(defaults).unwrap()
        );
        assert!(crate::preferences::load_language_server_assistance(&first.settings_path).unwrap());
    }

    #[test]
    fn an_older_assistance_capture_keeps_newer_settings_and_writes_its_flag() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut app = loaded(&directory);

        app.language_server_assistance = true;
        let settings = app.settings_write();
        let older = app.capture_preference(PreferenceWrite::Assistance {
            settings,
            enabled: true,
        });
        app.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        let newer = app.capture_settings(false);
        // The blocking pool finishes the newer settings capture first.
        newer.run().unwrap();
        older.run().unwrap();

        assert_eq!(
            settings::load(&app.settings_path)
                .unwrap()
                .editor_wrap_lines,
            !defaults.editor_wrap_lines
        );
        assert!(crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
    }

    #[test]
    fn an_assistance_save_keeps_another_editors_preference_change() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = AppSettings::default();
        settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
        let mut first = loaded(&directory);
        let mut second = loaded(&directory);

        first.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
        flush_settings(&mut first);
        second.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
        second.language_server_assistance = true;
        flush_assistance(&mut second);
        second.settings.editor_syntax_theme = defaults.editor_syntax_theme;
        flush_settings(&mut second);

        let persisted = settings::load(&first.settings_path).unwrap();
        assert_eq!(persisted.editor_wrap_lines, !defaults.editor_wrap_lines);
        assert_eq!(persisted.editor_syntax_theme, defaults.editor_syntax_theme);
        assert!(
            crate::preferences::load_language_server_assistance(&second.settings_path).unwrap()
        );
    }

    /// The problems panel takes no room from a file with no problems, opens
    /// with the first, and then stays through problems clearing and a
    /// Reload that keeps the buffer, until the file closes.
    #[test]
    fn the_problems_panel_opens_once_and_holds_its_room_until_the_file_closes() {
        use cagents_ui_kit::lsp::{LspRange, LspSeverity};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.rs"), "first\nsecond\n").unwrap();
        let opened = || {
            let mut app = editor();
            app.language_server_assistance = true;
            app.lsp = LspManager::new(app.settings.language_servers.clone());
            let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
            file_loaded(&mut app, id, directory.path(), "a.rs");
            let doc = app.tab(id).unwrap().runtime.lsp_document().unwrap();
            (app, id, doc)
        };
        let publish = |app: &mut Editor, doc, problems: usize| {
            let generation = app.lsp.generation();
            let version = app.lsp.document_version(doc).unwrap();
            let items = (0..problems)
                .map(|_| {
                    LspDiagnostic::new(
                        LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 3)),
                        LspSeverity::Error,
                        "standing error".into(),
                        None,
                        None,
                    )
                })
                .collect();
            drop(app.update(Message::Lsp(
                generation,
                Some(LspEvent::Diagnostics {
                    doc,
                    version,
                    items,
                }),
            )));
        };

        let (mut app, id, doc) = opened();
        publish(&mut app, doc, 0);
        assert!(!app.tab(id).unwrap().problems_shown);
        publish(&mut app, doc, 1);
        assert!(app.tab(id).unwrap().problems_shown);
        publish(&mut app, doc, 0);
        assert!(app.tab(id).unwrap().problems_shown);
        app.close_document(id);
        assert!(!app.tab(id).unwrap().problems_shown);

        let (mut app, id, doc) = opened();
        publish(&mut app, doc, 1);
        drop(app.update(Message::Repository(RepositoryAction::Reload { card: id })));
        let tab = app.tab(id).unwrap();
        assert!(tab.runtime.retains_reload_buffer());
        assert!(tab.attachment.document.is_none());
        assert!(tab.problems_shown);
        // The read lands and the server is given the same file again: the
        // panel keeps its room while the server checks it.
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: directory.path().to_path_buf(),
                    path: "a.rs".into(),
                    generation: 2,
                },
                result: cagents_ui_kit::editor::load_file(
                    directory.path(),
                    Path::new("a.rs"),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        let tab = app.tab(id).unwrap();
        assert!(!tab.runtime.retains_reload_buffer());
        assert!(tab.attachment.document.is_some());
        assert!(tab.problems_shown);

        // Turning assistance off during a Reload's read ends the panel too:
        // no server will be given the file once it lands.
        let (mut app, id, doc) = opened();
        publish(&mut app, doc, 1);
        drop(app.update(Message::Repository(RepositoryAction::Reload { card: id })));
        drop(app.set_language_server_assistance(false));
        let tab = app.tab(id).unwrap();
        assert!(tab.runtime.retains_reload_buffer());
        assert!(!tab.problems_shown && tab.lsp_path.is_none());
    }

    #[test]
    fn lsp_diagnostics_reach_standalone_editor_navigation_and_follow_edits() {
        use cagents_ui_kit::lsp::{LspError, LspRange, LspSeverity};
        use cagents_ui_kit::repository_widget::EditorLspAction;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let directory = tempfile::tempdir().unwrap();
        let original = "first\nsecond\nthird\n";
        std::fs::write(directory.path().join("a.rs"), original).unwrap();
        let mut app = editor();
        app.language_server_assistance = true;
        app.lsp = LspManager::new(app.settings.language_servers.clone());
        let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, directory.path(), "a.rs");
        let doc = app.tab(id).unwrap().runtime.lsp_document().unwrap();
        // Discovery stays pending: this tests real application routing and
        // protocol version fences without launching any language server.
        assert_eq!(app.lsp.document_version(doc), Some(1));
        let generation = app.lsp.generation();
        let diagnostic = |line| {
            LspDiagnostic::new(
                LspRange::new(LspPosition::new(line, 0), LspPosition::new(line, 3)),
                LspSeverity::Error,
                "standing error".into(),
                None,
                None,
            )
        };
        let publish = |version, line| {
            Message::Lsp(
                generation,
                Some(LspEvent::Diagnostics {
                    doc,
                    version,
                    items: vec![diagnostic(line)],
                }),
            )
        };
        let next = || {
            Message::Repository(RepositoryAction::Language {
                card: id,
                action: EditorLspAction::Diagnostic(true),
            })
        };
        drop(app.update(publish(1, 2)));
        assert!(
            app.tab(id)
                .unwrap()
                .runtime
                .diagnostic_navigation_available()
        );
        drop(app.update(next()));
        assert_eq!(
            app.tab(id).unwrap().runtime.cursor_position(),
            Some(LspPosition::new(2, 0))
        );

        app.tab_mut(id)
            .unwrap()
            .runtime
            .move_cursor_to(LspPosition::new(0, 0));
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("// before\n".into()),
                )),
            })),
        );
        assert_eq!(app.lsp.document_version(doc), Some(2));
        assert_eq!(
            app.tab(id).unwrap().attachment.results.diagnostics[0]
                .range
                .start,
            LspPosition::new(3, 0)
        );
        drop(app.update(next()));
        assert_eq!(
            app.tab(id).unwrap().runtime.cursor_position(),
            Some(LspPosition::new(3, 0))
        );

        drop(app.update(publish(1, 0)));
        assert_eq!(
            app.tab(id).unwrap().attachment.results.diagnostics[0]
                .range
                .start,
            LspPosition::new(3, 0)
        );
        drop(app.update(publish(2, 1)));
        drop(app.update(next()));
        assert_eq!(
            app.tab(id).unwrap().runtime.cursor_position(),
            Some(LspPosition::new(1, 0))
        );
        drop(app.update(Message::Lsp(
            generation,
            Some(LspEvent::DocumentDesynced {
                doc,
                version: 2,
                error: LspError::InconsistentEdits,
            }),
        )));
        assert!(
            app.tab(id)
                .unwrap()
                .attachment
                .results
                .diagnostics
                .is_empty()
        );
        assert!(
            !app.tab(id)
                .unwrap()
                .runtime
                .diagnostic_navigation_available()
        );
        drop(app.update(publish(2, 1)));
        assert!(
            app.tab(id)
                .unwrap()
                .runtime
                .diagnostic_navigation_available()
        );
        app.close_document(id);
        assert!(
            app.tab(id)
                .unwrap()
                .attachment
                .results
                .diagnostics
                .is_empty()
        );
        assert!(
            !app.tab(id)
                .unwrap()
                .runtime
                .diagnostic_navigation_available()
        );
    }

    #[test]
    fn inexact_editor_changes_invalidate_standalone_diagnostics_through_the_real_drain() {
        use cagents_ui_kit::lsp::{LspRange, LspSeverity};
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = executor.enter();
        for (original, published_version, preserves) in [
            ("first\nerror\r", 1, false),
            ("first\nerror\n", 0, false),
            ("first\nerror\n", 1, true),
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("a.rs"), original).unwrap();
            let mut app = editor();
            app.language_server_assistance = true;
            app.lsp = LspManager::new(app.settings.language_servers.clone());
            let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
            file_loaded(&mut app, id, directory.path(), "a.rs");
            let doc = app.tab(id).unwrap().runtime.lsp_document().unwrap();
            let generation = app.lsp.generation();
            let publish = |version| {
                Message::Lsp(
                    generation,
                    Some(LspEvent::Diagnostics {
                        doc,
                        version,
                        items: vec![LspDiagnostic::new(
                            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 5)),
                            LspSeverity::Error,
                            "standing error".into(),
                            None,
                            None,
                        )],
                    }),
                )
            };
            drop(app.update(publish(1)));
            let attachment = &mut app.tab_mut(id).unwrap().attachment;
            assert!(attachment.accept_diagnostics(
                attachment.results.diagnostics.clone(),
                published_version,
                Some(published_version),
            ));
            app.tab_mut(id)
                .unwrap()
                .runtime
                .move_cursor_to(LspPosition::new(0, 0));
            drop(
                app.update(Message::Repository(RepositoryAction::EditorAction {
                    card: id,
                    action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                        Arc::new("\n".into()),
                    )),
                })),
            );
            assert_eq!(app.lsp.document_version(doc), Some(2));
            assert_eq!(
                app.tab(id)
                    .unwrap()
                    .attachment
                    .results
                    .diagnostics
                    .is_empty(),
                !preserves
            );
            assert_eq!(
                app.tab(id).unwrap().attachment.diagnostics_version(),
                preserves.then_some(2)
            );
            if preserves {
                assert_eq!(
                    app.tab(id).unwrap().attachment.results.diagnostics[0]
                        .range
                        .start,
                    LspPosition::new(2, 0)
                );
            }
            assert_eq!(
                app.tab(id)
                    .unwrap()
                    .runtime
                    .diagnostic_navigation_available(),
                preserves
            );
            drop(app.update(publish(1)));
            assert_eq!(
                app.tab(id)
                    .unwrap()
                    .attachment
                    .results
                    .diagnostics
                    .is_empty(),
                !preserves
            );
            drop(app.update(publish(2)));
            assert!(
                app.tab(id)
                    .unwrap()
                    .runtime
                    .diagnostic_navigation_available()
            );
            assert!(app.diagnostics_are_current(id));
        }
    }

    #[test]
    fn a_jump_into_stale_diagnostics_is_refused_and_explained() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", Some("a.rs"));
        app.tab_mut(id)
            .unwrap()
            .set_lsp_document(Some(LspDocumentId(1)));
        assert!(
            app.tab_mut(id)
                .unwrap()
                .attachment
                .accept_diagnostics(Vec::new(), 3, Some(3))
        );
        // The manager holds no version for that document, so nothing on
        // screen can be vouched for and the caret must not move.
        assert!(!app.diagnostics_are_current(id));
        drop(app.update(Message::Jump(id, LspPosition::new(4, 0))));
        assert_eq!(
            app.notice.as_deref(),
            Some("these diagnostics describe an earlier version of the file"),
        );
    }

    #[test]
    fn find_preferences_load_share_persist_and_reset_across_standalone_tabs() {
        use cagents_ui_kit::ui_controls::FindOption;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
            std::fs::write(root.join(name), "foo FOO\n").unwrap();
        }
        let mut app = configured(&directory);
        app.settings_writable = true;
        app.settings.editor_find_options.case_sensitive = true;
        app.settings.editor_replace_preserve_case = true;
        let first = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
        load_selected(&mut app, first);
        let second = add(&mut app, root.to_str().unwrap(), Some("b.rs"));
        load_selected(&mut app, second);
        for id in [first, second] {
            assert_eq!(
                app.tab(id).unwrap().runtime.find_preferences(),
                (app.settings.editor_find_options, true)
            );
        }
        let task = app.update(Message::Repository(RepositoryAction::FindOptionsChanged {
            card: first,
            option: FindOption::Regex,
            enabled: true,
        }));
        run_tasks(&mut app, task);
        let task = app.update(Message::Repository(RepositoryAction::PreserveCaseChanged {
            card: first,
            enabled: false,
        }));
        run_tasks(&mut app, task);
        let persisted = settings::load(&app.settings_path).unwrap();
        assert!(persisted.editor_find_options.case_sensitive);
        assert!(persisted.editor_find_options.regex);
        assert!(!persisted.editor_replace_preserve_case);
        let third = add(&mut app, root.to_str().unwrap(), Some("c.rs"));
        load_selected(&mut app, third);
        for id in [first, second, third] {
            assert_eq!(
                app.tab(id).unwrap().runtime.find_preferences(),
                (persisted.editor_find_options, false)
            );
        }
        let mut reopened = configured(&directory);
        reopened.settings_writable = true;
        reopened.settings = persisted;
        let fourth = add(&mut reopened, root.to_str().unwrap(), Some("d.rs"));
        load_selected(&mut reopened, fourth);
        assert_eq!(
            reopened.tab(fourth).unwrap().runtime.find_preferences(),
            (app.settings.editor_find_options, false)
        );
        app.settings_open = true;
        drop(app.update(Message::ResetSettings));
        let task = app.update(Message::ResetSettings);
        run_tasks(&mut app, task);
        let defaults = AppSettings::default();
        for id in [first, second, third] {
            assert_eq!(
                app.tab(id).unwrap().runtime.find_preferences(),
                (
                    defaults.editor_find_options,
                    defaults.editor_replace_preserve_case
                )
            );
        }
        let reset = settings::load(&app.settings_path).unwrap();
        assert_eq!(reset.editor_find_options, defaults.editor_find_options);
        assert_eq!(
            reset.editor_replace_preserve_case,
            defaults.editor_replace_preserve_case
        );
    }

    #[test]
    fn sidebar_resize_clamps_and_persists_the_width() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = editor();
        app.settings_path = directory.path().join("settings.toml");
        app.settings_writable = true;
        drop(app.update(Message::Sidebar(SidebarAction::Resize { width: 9999.0 })));
        assert_eq!(app.sidebar_width(), sidebar::EXPANDED_WIDTH_MAX);
        drop(app.update(Message::Sidebar(SidebarAction::ResizeFinished)));
        flush_settings(&mut app);
        let persisted = settings::load(&app.settings_path).unwrap();
        assert_eq!(persisted.sidebar_width, sidebar::EXPANDED_WIDTH_MAX);
    }

    #[test]
    fn assistance_opt_in_and_disable_leave_the_open_buffer_intact() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.rs"), "fn main() {}\n").unwrap();
        let mut app = editor();
        app.settings_path = directory.path().join("settings.toml");
        assert!(!crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
        app.settings_writable = true;
        for server in &mut app.settings.language_servers {
            server.command = vec![
                directory
                    .path()
                    .join("missing-server")
                    .to_string_lossy()
                    .into_owned(),
            ];
        }
        app.lsp = LspManager::new(app.settings.language_servers.clone());
        let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
        files_loaded(&mut app, id);
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: directory.path().to_path_buf(),
                    path: "a.rs".into(),
                    generation: 1,
                },
                result: cagents_ui_kit::editor::load_file(
                    directory.path(),
                    Path::new("a.rs"),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        assert!(app.tab(id).unwrap().runtime.lsp_document().is_none());
        assert!(app.tab(id).unwrap().lsp_error.is_none());
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("// unsaved\n".into()),
                )),
            })),
        );
        drop(app.update(Message::LanguageServerAssistance(true)));
        let first_document = app.tab(id).unwrap().runtime.lsp_document().unwrap();
        assert!(app.tab(id).unwrap().lsp_error.is_some());
        flush_assistance(&mut app);
        assert!(crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
        drop(app.update(Message::LanguageServerAssistance(false)));
        assert!(app.tab(id).unwrap().runtime.lsp_document().is_none());
        flush_assistance(&mut app);
        assert!(!crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
        assert!(app.tab(id).unwrap().runtime.is_dirty());
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("a.rs"))
        );
        drop(app.update(Message::LanguageServerAssistance(true)));
        assert_ne!(
            app.tab(id).unwrap().runtime.lsp_document(),
            Some(first_document)
        );
        assert!(app.tab(id).unwrap().runtime.lsp_document().is_some());
        assert!(app.tab(id).unwrap().runtime.is_dirty());
        drop(app.update(Message::LanguageServerAssistance(false)));
    }

    #[test]
    fn closing_notices_preserves_failure_evidence_until_dismissal() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", Some("a.rs"));
        let doc = LspDocumentId(1);
        app.tab_mut(id).unwrap().set_lsp_document(Some(doc));
        app.lsp = LspManager::new(cagents::settings::AppSettings::default().language_servers);
        let language = app.lsp.language_for(Path::new("/workspace/a.rs")).unwrap();
        // With no async runtime, the real manager refuses registration. Its
        // reason has no SessionHandle and must survive the delivery fence.
        let status = app.lsp.open(
            doc,
            Path::new("/workspace/a.rs"),
            Path::new("/workspace"),
            language,
            1,
            "",
        );
        let expected = language_server_failure(status).expect("real admission refusal");
        assert_eq!(app.lsp.status(doc), LspStatus::Disabled);
        let event = app.lsp.events().try_recv().unwrap();
        let generation = app.lsp.generation();
        drop(app.update(Message::Lsp(generation, Some(event.clone()))));
        let evidence = app.tab(id).unwrap().lsp_error.clone().unwrap();
        assert_eq!(evidence, expected);
        drop(app.update(Message::Notices));
        assert!(app.modal_open());
        drop(app.update(Message::CloseNotices));
        assert!(!app.modal_open());
        assert_eq!(app.tab(id).unwrap().lsp_error.as_ref(), Some(&evidence));
        drop(app.update(Message::Notices));
        drop(app.update(Message::Dismiss));
        assert!(app.tab(id).unwrap().lsp_error.is_none());
        assert!(!app.modal_open());
        app.lsp.close(doc);
        drop(app.update(Message::Lsp(generation, Some(event))));
        assert!(
            app.tab(id).unwrap().lsp_error.is_none(),
            "closed producer cannot restore a dismissed error"
        );
    }

    #[test]
    fn language_server_failure_preserves_the_full_stderr_evidence() {
        let failure = language_server_failure(LspStatus::Failed {
            server: "rust-analyzer".into(),
            reason: "initialize failed".into(),
            stderr_tail: vec![
                "toolchain unavailable".into(),
                "infinite recursion detected".into(),
            ],
        })
        .unwrap();
        assert!(failure.contains("initialize failed"));
        assert!(failure.contains("toolchain unavailable\ninfinite recursion detected"));
    }

    /// A Git tab's header names its branch from the sidebar's row, which
    /// follows each snapshot; only a detached `HEAD` is called detached.
    #[test]
    fn a_git_tab_names_the_branch_each_snapshot_reads() {
        use cagents::repository::HeadState;
        let branch = |name: &str| {
            let mut snapshot = changes_snapshot(Vec::new());
            snapshot.status.head = HeadState::Branch {
                name: name.into(),
                oid: "11".repeat(20),
            };
            snapshot
        };
        let row = |app: &Editor, id: CardId| {
            let tab = app.tab(id).unwrap();
            let worktree = &tab.sidebar.projects[0].worktrees[0];
            (worktree.branch.clone(), worktree.detached)
        };
        let mut app = editor();
        let id = add(&mut app, "/workspace", None);
        app.tab_mut(id).unwrap().git = true;
        drop(app.refresh_snapshot(id, false));
        drop(app.update(Message::Snapshot(id, Ok(branch("main")))));
        assert_eq!(row(&app, id), (Some("main".into()), false));
        drop(app.refresh_snapshot(id, false));
        drop(app.update(Message::Snapshot(id, Ok(branch("feature")))));
        assert_eq!(row(&app, id), (Some("feature".into()), false));

        let mut unborn = changes_snapshot(Vec::new());
        unborn.status.head = HeadState::Unborn {
            branch: Some("main".into()),
        };
        let fresh = checkout_row(WorktreeId::new(), "/fresh".into(), Some(&unborn));
        assert_eq!(
            (fresh.branch.as_deref(), fresh.detached),
            (Some("main"), false)
        );
        let mut detached = changes_snapshot(Vec::new());
        detached.status.head = HeadState::Detached {
            oid: "22".repeat(20),
        };
        assert!(checkout_row(WorktreeId::new(), "/d".into(), Some(&detached)).detached);
    }

    #[test]
    fn mutation_refresh_discards_superseded_snapshot_results() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", None);
        app.tab_mut(id).unwrap().git = true;
        drop(app.refresh_snapshot(id, false));
        drop(app.refresh_snapshot(id, true));
        drop(app.refresh_snapshot(id, true));

        // The old read must not publish even an error after a mutation has
        // requested a replacement.
        drop(app.update(Message::Snapshot(id, Err("superseded".into()))));
        assert!(app.notice.is_none());
        drop(app.update(Message::Snapshot(id, Err("current".into()))));
        assert_eq!(app.notice.as_deref(), Some("current"));

        // Several forced requests coalesce to one replacement, not a queue
        // that can keep publishing results after that replacement completes.
        drop(app.update(Message::Snapshot(id, Err("unexpected".into()))));
        assert_eq!(app.notice.as_deref(), Some("current"));
    }

    #[test]
    fn restoring_git_tabs_shares_worktree_snapshots() {
        use cagents::process::{CommandSpec, ProcessFailure, ProcessOutput, SystemProcessExecutor};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct CountingGit(AtomicUsize);

        impl ProcessExecutor for CountingGit {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.0.fetch_add(1, Ordering::Relaxed);
                SystemProcessExecutor.execute(command, cancellation)
            }
        }

        let repository = git_fixture();
        let root = repository.path().canonicalize().unwrap();
        let subdir = root.join("subdir");
        let nested = root.join("nested");
        for directory in [&subdir, &nested] {
            std::fs::create_dir(directory).unwrap();
        }
        git(&nested, &["init", "-b", "main"]);
        let paths = [
            root.join("tracked.txt"),
            root.join("other.txt"),
            subdir.join("file.txt"),
            nested.join("file.txt"),
        ];
        for path in &paths[1..] {
            std::fs::write(path, "contents\n").unwrap();
        }
        let paths = crate::preferences::Session {
            paths: paths.into(),
            active: Some(2),
            ..Default::default()
        }
        .startup_paths(Vec::new());
        let executor = Arc::new(CountingGit::default());
        let opened =
            OpenBatch::new(RepositoryService::new("git", Arc::clone(&executor))).restore(paths);
        let opened: Vec<_> = opened
            .into_iter()
            .map(|(focus, opened)| (focus, opened.unwrap()))
            .collect();

        // One root lookup per file and seven snapshot calls per worktree, the
        // last locating any stopped merge, rebase or pick.
        assert_eq!(executor.0.load(Ordering::Relaxed), 4 + 2 * 7);
        let snapshot = opened[0].1.snapshot.as_ref().unwrap();
        for (focus, opened) in &opened[..3] {
            assert_eq!(opened.root, root);
            assert!(Arc::ptr_eq(snapshot, opened.snapshot.as_ref().unwrap()));
            assert_eq!(
                *focus,
                opened.file.as_deref() == Some(Path::new("subdir/file.txt"))
            );
        }
        assert_eq!(opened[3].1.root, nested);
        assert!(!Arc::ptr_eq(
            snapshot,
            opened[3].1.snapshot.as_ref().unwrap()
        ));
    }

    #[test]
    fn restoring_git_tabs_detects_a_repository_created_mid_batch() {
        let repository = git_fixture();
        let root = repository.path().canonicalize().unwrap();
        let nested = root.join("nested");
        let directory = nested.join("subdir");
        std::fs::create_dir_all(&directory).unwrap();
        let first = directory.join("first.txt");
        let second = directory.join("second.txt");
        std::fs::write(&first, "first").unwrap();
        std::fs::write(&second, "second").unwrap();

        let mut batch = OpenBatch::new(RepositoryService::system("git"));
        let first = batch.resolve(first).unwrap();
        assert_eq!(first.root, root);
        assert_eq!(
            first.file.as_deref(),
            Some(Path::new("nested/subdir/first.txt"))
        );

        git(&nested, &["init", "-b", "main"]);
        let second = batch.resolve(second).unwrap();
        assert_eq!(second.root, nested);
        assert_eq!(second.file.as_deref(), Some(Path::new("subdir/second.txt")));
        assert!(!Arc::ptr_eq(
            first.snapshot.as_ref().unwrap(),
            second.snapshot.as_ref().unwrap(),
        ));
    }

    #[test]
    fn opening_git_metadata_uses_the_registered_worktree() {
        let repository = git_fixture();
        let root = repository.path().canonicalize().unwrap();
        let opened = Editor::resolve_open(root.join(".git")).unwrap();
        assert_eq!(opened.root, root);
        assert!(opened.file.is_none());
        assert!(opened.snapshot.is_some());
    }

    #[test]
    fn restoring_tabs_skips_missing_files_without_losing_order_or_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let first = root.join("z.txt");
        let last = root.join("a.txt");
        std::fs::write(&first, "first").unwrap();
        std::fs::write(&last, "last").unwrap();
        let session = crate::preferences::Session {
            paths: vec![first.clone(), root.join("missing.txt"), last.clone()],
            active: Some(2),
            sidebar_open: true,
            expanded_directories: Default::default(),
            languages: Default::default(),
        };
        let opened = Editor::resolve_startup(session.startup_paths(Vec::new()));
        let mut app = editor();
        app.restoring_session = true;
        drop(app.update(Message::SessionOpened(0, opened)));
        assert_eq!(
            app.session(),
            crate::preferences::Session {
                paths: vec![first, last],
                active: Some(1),
                sidebar_open: true,
                expanded_directories: Default::default(),
                languages: Default::default(),
            }
        );
    }

    #[test]
    fn opened_raw_byte_tabs_persist_and_restore_real_session_files() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let normal = root.join("normal.txt");
        let raw = root.join(OsString::from_vec(b"raw-\xff.txt".to_vec()));
        std::fs::write(&normal, "normal contents\n").unwrap();
        std::fs::write(&raw, "raw contents\n").unwrap();
        let mut app = configured(&directory);
        for (path, contents) in [(&normal, "normal contents\n"), (&raw, "raw contents\n")] {
            drop(app.update(Message::DocumentOpened(
                0,
                None,
                Editor::resolve_open(path.clone()),
            )));
            let id = app.active.unwrap();
            load_selected(&mut app, id);
            assert_eq!(
                app.tab(id).unwrap().runtime.editor_text().as_deref(),
                Some(contents)
            );
            flush_session(&mut app);
        }
        let saved = crate::preferences::load_session(&app.settings_path).unwrap();
        assert_eq!(saved.paths, vec![normal, raw]);
        assert_eq!(saved.active, Some(1));
        let opened = Editor::resolve_startup(saved.startup_paths(Vec::new()));
        let mut restored = configured(&directory);
        restored.restoring_session = true;
        drop(restored.update(Message::SessionOpened(0, opened)));
        assert_eq!(restored.session(), saved);
        let id = restored.active.unwrap();
        load_selected(&mut restored, id);
        assert_eq!(
            restored.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some("raw contents\n")
        );
        flush_session(&mut restored);
        assert_eq!(
            crate::preferences::load_session(&restored.settings_path).unwrap(),
            saved
        );
    }

    #[test]
    fn explicit_startup_file_is_selected_without_duplicating_a_restored_tab() {
        let mut app = editor();
        let opened = |file: &str| {
            Ok(Opened {
                root: "/workspace".into(),
                file: Some(file.into()),
                snapshot: None,
                language: None,
            })
        };
        drop(app.update(Message::SessionOpened(
            0,
            vec![
                (false, opened("a.rs")),
                (false, opened("b.rs")),
                (true, opened("a.rs")),
            ],
        )));
        assert_eq!(
            app.session(),
            crate::preferences::Session {
                paths: vec!["/workspace/a.rs".into(), "/workspace/b.rs".into()],
                active: Some(0),
                sidebar_open: true,
                expanded_directories: Default::default(),
                languages: Default::default(),
            }
        );
    }

    #[test]
    fn window_shutdown_keeps_tabs_but_individual_close_removes_them_from_session() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = editor();
        app.settings_path = directory.path().join("settings.toml");
        app.settings_writable = true;
        let first = add(&mut app, "/workspace", Some("a.rs"));
        let second = add(&mut app, "/workspace", Some("b.rs"));
        drop(app.update(Message::Select(first)));
        assert_eq!(
            app.session().paths,
            vec![
                PathBuf::from("/workspace/a.rs"),
                PathBuf::from("/workspace/b.rs")
            ]
        );
        drop(app.update(Message::CloseTab(second)));
        let remaining = app.session();
        assert_eq!(remaining.paths, vec![PathBuf::from("/workspace/a.rs")]);
        assert_eq!(remaining.active, Some(0));
        flush_session(&mut app);
        drop(app.update(Message::CloseWindow));
        assert!(app.tabs.is_empty());
        assert_eq!(
            crate::preferences::load_session(&app.settings_path).unwrap(),
            remaining
        );
    }

    #[test]
    fn window_shutdown_retries_a_session_that_was_captured_but_not_written() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = editor();
        app.settings_path = directory.path().join("missing/settings.toml");
        app.settings_writable = true;
        let _ = add(&mut app, "/workspace", Some("a.rs"));
        let failed = app.capture_session_save().unwrap();
        assert!(failed.run().is_err());
        std::fs::create_dir(directory.path().join("missing")).unwrap();

        drop(app.update(Message::CloseWindow));

        assert_eq!(
            crate::preferences::load_session(&app.settings_path)
                .unwrap()
                .paths,
            vec![PathBuf::from("/workspace/a.rs")]
        );
    }

    #[test]
    fn cancelling_a_chooser_preserves_the_document_and_existing_notice() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", Some("a.rs"));
        app.notice = Some("An earlier save failed".into());
        let result = chosen_path(Err(cosmic::dialog::file_chooser::Error::Cancelled));
        assert_eq!(result, Ok(None));
        drop(app.update(Message::Chosen(app.selection_epoch, result)));
        assert_eq!(app.active, Some(id));
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.notice.as_deref(), Some("An earlier save failed"));

        let failure = chosen_path(Err(cosmic::dialog::file_chooser::Error::UrlAbsolute));
        assert!(failure.is_err());
        drop(app.update(Message::Chosen(app.selection_epoch, failure)));
        assert_ne!(app.notice.as_deref(), Some("An earlier save failed"));
    }

    #[test]
    fn same_root_tabs_union_expanded_folders_in_session() {
        let mut app = editor();
        let first = add(&mut app, "/workspace", Some("a.rs"));
        add(&mut app, "/workspace", Some("b.rs"));
        // Expand a folder in the first tab while the second tab on the same
        // root never opened anything: the fresh tab must not wipe it.
        app.active = Some(first);
        let key = app
            .tab(first)
            .unwrap()
            .navigation
            .active_worktree()
            .cloned()
            .unwrap();
        drop(app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
            key,
            path: RepoPath::parse("src").unwrap(),
        })));
        assert_eq!(
            app.session().expanded_directories.get("/workspace"),
            Some(&vec!["src".to_owned()]),
            "a fresh same-root tab wiped the opened folder",
        );
        // Collapsing everything still sticks once every tab agrees.
        let key = app
            .tab(first)
            .unwrap()
            .navigation
            .active_worktree()
            .cloned()
            .unwrap();
        drop(app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
            key,
            path: RepoPath::parse("src").unwrap(),
        })));
        assert!(
            !app.session()
                .expanded_directories
                .contains_key("/workspace")
        );
    }

    fn add(app: &mut Editor, root: &str, file: Option<&str>) -> CardId {
        drop(app.add(
            Opened {
                root: root.into(),
                file: file.map(PathBuf::from),
                snapshot: None,
                language: None,
            },
            true,
        ));
        app.active.unwrap()
    }

    #[test]
    fn review_alert_waits_for_its_repository_and_ignores_superseded_verification() {
        use cagents::notifications::{Target, review::ReviewRequest, ui::Action as Observed};
        use notification_ui::Action;
        let mut app = editor();
        let request = ReviewRequest {
            host: "github.com".into(),
            port: None,
            owner: "o".into(),
            repository: "r".into(),
            number: 51,
            viewer: "viewer".into(),
            request: "first".into(),
        };
        drop(
            app.notification_action(Action::Observed(Observed::Activated(Target::PullRequest(
                request.clone(),
            )))),
        );
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("Open this review's repository")
        );
        let other = add(&mut app, "/other", None);
        let wanted = add(&mut app, "/wanted", None);
        drop(app.tab_mut(wanted).unwrap().review.set_source(Some(
            pull_request_review::ReviewSource {
                repository: request.repository_key(),
                worktree: "/wanted".into(),
            },
        )));
        drop(app.select_tab(other));
        let newer = ReviewRequest {
            request: "second".into(),
            ..request.clone()
        };
        drop(
            app.notification_action(Action::Observed(Observed::Activated(Target::PullRequest(
                newer.clone(),
            )))),
        );
        drop(app.notification_action(Action::Verified {
            request,
            result: Ok(()),
        }));
        assert_eq!(
            app.active,
            Some(other),
            "older async verification cannot open an obsolete request"
        );
        drop(app.notification_action(Action::Verified {
            request: newer,
            result: Ok(()),
        }));
        assert_eq!(app.active, Some(wanted));
        assert!(app.sidebar_open);
        assert_eq!(app.sidebar_panel, WorktreePanel::PullRequests);
    }

    #[test]
    fn navigation_chords_can_be_reassigned_or_cleared() {
        let mut app = editor();
        let left = named_key(keyboard::key::Named::ArrowLeft, keyboard::Modifiers::ALT);
        let right = named_key(keyboard::key::Named::ArrowRight, keyboard::Modifiers::ALT);
        assert_eq!(app.pressed_shortcut(&left), Some(EditorShortcut::Back));
        assert_eq!(app.pressed_shortcut(&right), Some(EditorShortcut::Forward));
        app.shortcuts
            .set(EditorShortcut::Forward, "Alt+Left".into());
        assert!(app.shortcuts.validate().is_err());
        app.shortcuts.set(EditorShortcut::Back, String::new());
        app.shortcuts.validate().unwrap();
        assert_eq!(app.shortcuts.chord(EditorShortcut::Back), None);
        assert_eq!(app.pressed_shortcut(&left), Some(EditorShortcut::Forward));
        assert_eq!(app.pressed_shortcut(&right), None);
        for reserved in ["Ctrl+Tab", "Ctrl+Shift+Tab"] {
            app.shortcuts.set(EditorShortcut::Back, reserved.into());
            assert!(app.shortcuts.validate().is_err());
        }
    }

    /// Alt+Down and its siblings are ordinary editing chords elsewhere, so
    /// they act on a review only while one is open and on screen.
    #[test]
    fn review_chords_stay_with_the_editor_unless_a_review_is_on_screen() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", None);
        app.tab_mut(id).unwrap().git = true;
        let next = named_key(keyboard::key::Named::ArrowDown, keyboard::Modifiers::ALT);
        assert!(
            app.handle_shortcut(&next, false).is_none(),
            "no review is open"
        );

        app.sidebar_panel = WorktreePanel::PullRequests;
        assert!(
            app.handle_shortcut(&next, false).is_none(),
            "still none open"
        );

        let target = pull_request_review::ReviewTarget {
            repository: cagents::github::GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            worktree: "/workspace".into(),
            pull_request: Arc::new(
                serde_json::from_value(serde_json::json!({
                    "number": 1,
                    "title": "Change",
                    "state": "OPEN",
                    "headRefName": "feature",
                    "baseRefName": "main",
                    "updatedAt": "2026-01-01T00:00:00Z",
                    "url": "https://github.com/o/r/pull/1",
                }))
                .unwrap(),
            ),
        };
        drop(
            app.tab_mut(id)
                .unwrap()
                .review
                .update(pull_request_review::Action::Open(target)),
        );
        assert!(
            app.handle_shortcut(&next, false).is_some(),
            "review on screen"
        );

        app.sidebar_panel = WorktreePanel::Files;
        assert!(
            app.handle_shortcut(&next, false).is_none(),
            "review panel hidden"
        );
        app.sidebar_panel = WorktreePanel::PullRequests;
        app.sidebar_open = false;
        assert!(
            app.handle_shortcut(&next, false).is_none(),
            "sidebar closed"
        );
    }

    #[test]
    fn shifted_symbols_do_not_shadow_existing_physical_editor_shortcuts() {
        let mut app = editor();
        app.shortcuts.new_tab = "Ctrl+Shift+!".into();
        app.shortcuts.toggle_sidebar = "Ctrl+Shift+1".into();
        let event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("1".into()),
            modified_key: keyboard::Key::Character("!".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Digit1),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
            text: None,
            repeat: false,
        };
        assert!(app.sidebar_open);
        drop(app.handle_shortcut(&event, false));
        assert!(
            !app.sidebar_open,
            "the existing physical action takes precedence over earlier NewTab"
        );
        assert!(app.tabs.is_empty());

        app.shortcuts.new_tab = "Ctrl+T".into();
        app.shortcuts.toggle_sidebar = "Ctrl+Shift+!".into();
        drop(app.handle_shortcut(&event, false));
        assert!(
            app.sidebar_open,
            "a symbol-only binding uses the modified native key"
        );
        assert!(app.tabs.is_empty());
    }

    #[test]
    fn the_review_lists_the_origin_repository_before_other_github_remotes() {
        let remote = |name: &str, url: &str| cagents::repository::RemoteRecord {
            name: name.into(),
            fetch_url: Some(url.into()),
            push_url: None,
            gh_resolved: None,
        };
        let root = Path::new("/repo");
        let source = review_source_for_remotes(
            root,
            &[
                remote("upstream", "git@github.com:acme/widgets.git"),
                remote("origin", "https://github.com/someone/widgets.git"),
            ],
        )
        .expect("a GitHub remote names a repository to review");
        assert_eq!(source.repository.owner, "someone");
        assert_eq!(source.worktree, root);

        let source = review_source_for_remotes(
            root,
            &[remote("upstream", "git@github.com:acme/widgets.git")],
        )
        .expect("any GitHub remote will do without origin");
        assert_eq!(source.repository.owner, "acme");

        assert!(
            review_source_for_remotes(root, &[remote("origin", "https://example.org/x.git")])
                .is_none(),
            "a remote off GitHub has no pull requests to list"
        );
        assert!(review_source(root, None).is_none());
    }

    #[test]
    fn the_pull_requests_panel_is_a_sidebar_panel() {
        let mut app = editor();
        drop(
            app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
                panel: WorktreePanel::PullRequests,
            })),
        );
        assert_eq!(app.sidebar_panel, WorktreePanel::PullRequests);
        let id = add(&mut app, "/repo", None);
        // A tab without a repository has no review to select from; the
        // choice is dropped rather than reaching the runtime.
        drop(app.update(Message::PullRequestReview(
            id,
            pull_request_review::Action::Select(7),
        )));
        assert!(app.tab(id).unwrap().review.target().is_none());
    }

    fn files_loaded(app: &mut Editor, id: CardId) {
        let worktree = app.tab(id).unwrap().runtime.descriptor.worktree.clone();
        drop(
            app.update(Message::Repository(RepositoryAction::FilesLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree,
                    path: ".".into(),
                    generation: 1,
                },
                result: Ok(Vec::new()),
            })),
        );
    }

    #[test]
    fn file_operation_names_stay_in_the_source_directory() {
        let source = Path::new("src/original.txt");
        for name in [
            "",
            ".",
            "..",
            "../outside.txt",
            "/outside.txt",
            "nested/file.txt",
            "file.txt/",
        ] {
            assert!(file_operation_destination(source, name).is_err());
        }
        assert!(file_operation_destination(source, "original.txt").is_err());
        assert_eq!(
            file_operation_destination(source, " renamed λ.txt ").unwrap(),
            Path::new("src/ renamed λ.txt "),
        );
    }

    #[test]
    fn dirty_file_cannot_be_renamed_but_can_be_duplicated_from_disk() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.txt"), "saved").unwrap();
        let mut app = editor();
        let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.txt"));
        files_loaded(&mut app, id);
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: directory.path().to_path_buf(),
                    path: "a.txt".into(),
                    generation: 1,
                },
                result: cagents_ui_kit::editor::load_file(
                    directory.path(),
                    Path::new("a.txt"),
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("unsaved".into()),
                )),
            })),
        );
        assert!(app.tab(id).unwrap().runtime.is_dirty());
        drop(app.begin_file_operation(id, "a.txt".into(), false));
        assert!(app.file_dialog.is_none());
        assert!(app.tab(id).unwrap().runtime.is_dirty());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("a.txt")).unwrap(),
            "saved"
        );

        drop(app.begin_file_operation(id, "a.txt".into(), true));
        assert!(app.file_dialog.as_ref().unwrap().duplicate);
        drop(app.update(Message::CancelFileOperation));
        assert!(app.tab(id).unwrap().runtime.is_dirty());
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("a.txt"))
        );
    }

    #[test]
    fn renamed_file_reopens_under_its_new_path_and_releases_the_old_owner() {
        let mut app = editor();
        let owner = add(&mut app, "/workspace", Some("src/old.txt"));
        files_loaded(&mut app, owner);
        let folder = add(&mut app, "/workspace/src", None);
        files_loaded(&mut app, folder);
        drop(app.begin_file_operation(folder, "old.txt".into(), false));
        app.file_dialog.as_mut().unwrap().busy = true;
        drop(app.finish_file_operation(Ok("new.txt".into())));
        assert_eq!(app.active, Some(folder));
        assert_eq!(app.file_owner(Path::new("/workspace/src/old.txt")), None);
        assert_eq!(
            app.file_owner(Path::new("/workspace/src/new.txt")),
            Some(owner)
        );
        assert_eq!(app.tab(owner).unwrap().runtime.selected_path(), None);

        // A refreshed file list permits the renamed document to reopen.
        drop(
            app.update(Message::Repository(RepositoryAction::FilesLoaded {
                identity: AsyncIdentity {
                    card: owner,
                    worktree: "/workspace".into(),
                    path: ".".into(),
                    generation: 2,
                },
                result: Ok(Vec::new()),
            })),
        );
        assert_eq!(
            app.tab(owner).unwrap().runtime.selected_path(),
            Some(Path::new("src/new.txt")),
        );
    }
    #[test]
    fn repeated_opens_and_overlapping_folder_tabs_reuse_the_buffer_owner() {
        let mut app = editor();
        let owner = add(&mut app, "/workspace", Some("src/a.rs"));
        assert_eq!(add(&mut app, "/workspace", Some("src/a.rs")), owner);
        assert_eq!(app.tabs.len(), 1);
        let folder = add(&mut app, "/workspace/src", None);
        files_loaded(&mut app, folder);
        drop(app.request_file(folder, "a.rs".into()));
        drop(app.update(Message::FileResolved(
            folder,
            1,
            Ok("/workspace/src/a.rs".into()),
        )));
        assert_eq!(app.active, Some(owner));
        assert_eq!(app.tab(folder).unwrap().runtime.selected_path(), None);
        files_loaded(&mut app, owner);
        assert_eq!(
            app.tab(owner).unwrap().runtime.selected_path(),
            Some(Path::new("src/a.rs"))
        );
        drop(app.update(Message::Select(folder)));
        drop(app.request_file(folder, "a.rs".into()));
        drop(app.update(Message::FileResolved(
            folder,
            2,
            Ok("/workspace/src/a.rs".into()),
        )));
        assert_eq!(app.active, Some(owner));
        assert_eq!(app.tab(folder).unwrap().runtime.selected_path(), None);
    }

    #[test]
    fn returning_to_files_releases_the_buffer_for_reopening_in_either_tab() {
        let mut app = editor();
        let original = add(&mut app, "/workspace", Some("src/a.rs"));
        files_loaded(&mut app, original);
        drop(
            app.update(Message::Repository(RepositoryAction::BackToFiles {
                card: original,
            })),
        );
        drop(app.request_file(original, "src/a.rs".into()));
        drop(app.update(Message::FileResolved(
            original,
            1,
            Ok("/workspace/src/a.rs".into()),
        )));
        assert_eq!(
            app.tab(original).unwrap().runtime.selected_path(),
            Some(Path::new("src/a.rs"))
        );
        drop(
            app.update(Message::Repository(RepositoryAction::BackToFiles {
                card: original,
            })),
        );
        let folder = add(&mut app, "/workspace/src", None);
        files_loaded(&mut app, folder);
        drop(app.request_file(folder, "a.rs".into()));
        drop(app.update(Message::FileResolved(
            folder,
            1,
            Ok("/workspace/src/a.rs".into()),
        )));
        assert_eq!(app.active, Some(folder));
        assert_eq!(
            app.tab(folder).unwrap().runtime.selected_path(),
            Some(Path::new("a.rs"))
        );
        assert_eq!(app.tab(original).unwrap().runtime.selected_path(), None);
    }

    #[test]
    fn modal_dismissal_resumes_inactive_and_new_tabs_without_stealing_focus() {
        for settings in [true, false] {
            let mut app = editor();
            let pending = add(&mut app, "/workspace", Some("a.rs"));
            let active = add(&mut app, "/other", None);
            app.settings_open = settings;
            app.closing = (!settings).then_some(active);
            files_loaded(&mut app, pending);
            drop(app.add(
                Opened {
                    root: "/new".into(),
                    file: Some("b.rs".into()),
                    snapshot: None,
                    language: None,
                },
                true,
            ));
            let new = app.tabs.last().unwrap().id;
            files_loaded(&mut app, new);
            assert_eq!(app.tab(pending).unwrap().runtime.selected_path(), None);
            assert_eq!(app.tab(new).unwrap().runtime.selected_path(), None);
            drop(app.update(if settings {
                Message::Settings
            } else {
                Message::CancelClose
            }));
            assert_eq!(app.active, Some(active));
            assert_eq!(
                app.tab(pending).unwrap().runtime.selected_path(),
                Some(Path::new("a.rs"))
            );
            assert_eq!(
                app.tab(new).unwrap().runtime.selected_path(),
                Some(Path::new("b.rs"))
            );
        }
    }

    #[test]
    fn later_navigation_fences_initial_opens_and_older_path_resolution() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", Some("initial.rs"));
        drop(app.request_file(id, "older.rs".into()));
        drop(app.request_file(id, "latest.rs".into()));
        files_loaded(&mut app, id);
        drop(app.update(Message::FileResolved(
            id,
            1,
            Ok("/workspace/older.rs".into()),
        )));
        assert_eq!(app.tab(id).unwrap().runtime.selected_path(), None);
        drop(app.update(Message::FileResolved(
            id,
            2,
            Ok("/workspace/latest.rs".into()),
        )));
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("latest.rs"))
        );
        drop(app.update(Message::Opened(
            0,
            Ok(Opened {
                root: "/late".into(),
                file: Some("arrival.rs".into()),
                snapshot: None,
                language: None,
            }),
        )));
        assert_eq!(app.active, Some(id));
        let late = app.tabs.last().unwrap().id;
        files_loaded(&mut app, late);
        assert_eq!(app.active, Some(id));
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("latest.rs"))
        );
        assert_eq!(
            app.tab(late).unwrap().runtime.selected_path(),
            Some(Path::new("arrival.rs"))
        );
    }

    #[test]
    fn background_completion_requires_an_explicit_close_confirmation() {
        let mut app = editor();
        let id = add(&mut app, "/workspace", None);
        app.tab_mut(id).unwrap().mutation = Some(MutationKind::Stage);
        drop(app.request_close(id));
        drop(app.update(Message::ConfirmClose));
        assert!(app.tab(id).is_some());
        drop(app.update(Message::Mutation(id, Err("operation failed".into()))));
        assert!(app.tab(id).is_some());
        assert_eq!(app.closing, Some(id));
        drop(app.update(Message::ConfirmClose));
        assert!(app.tab(id).is_none());
    }

    fn configured(directory: &tempfile::TempDir) -> Editor {
        let mut app = editor();
        app.settings_path = directory.path().join("settings.toml");
        app
    }

    fn loaded(directory: &tempfile::TempDir) -> Editor {
        let mut app = configured(directory);
        app.settings = settings::load(&app.settings_path).unwrap();
        app.preference_lane.lock().unwrap().settings_base = app.settings.clone();
        app.settings_writable = true;
        app
    }

    fn load_selected(app: &mut Editor, id: CardId) {
        files_loaded(app, id);
        let tab = app.tab(id).unwrap();
        let worktree = tab.runtime.descriptor.worktree.clone();
        let path = tab
            .pending_file
            .as_ref()
            .map(|pending| pending.path.clone())
            .or_else(|| tab.runtime.selected_path().map(Path::to_path_buf))
            .unwrap();
        drop(
            app.update(Message::Repository(RepositoryAction::FileLoaded {
                identity: AsyncIdentity {
                    card: id,
                    worktree: worktree.clone(),
                    path: path.clone(),
                    generation: 1,
                },
                result: cagents_ui_kit::editor::load_file(
                    &worktree,
                    &path,
                    cagents_ui_kit::editor::PdfTone::Original,
                ),
            })),
        );
    }

    #[test]
    fn notes_kept_as_untitled_dash_n_are_renamed_with_their_session() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().join("untitled");
        std::fs::create_dir_all(&notes).unwrap();
        for (name, text) in [
            ("Untitled", "one"),
            ("Untitled-2", "two"),
            ("Untitled-10", "ten"),
            ("Untitled-3", "taken"),
            ("Untitled 3", "already here"),
            ("Untitled-x", "not a number"),
        ] {
            std::fs::write(notes.join(name), text).unwrap();
        }
        let elsewhere = directory.path().join("Untitled-2");
        // A start that stopped between linking and unlinking a note.
        std::fs::write(notes.join("Untitled-4"), "four").unwrap();
        std::fs::hard_link(notes.join("Untitled-4"), notes.join("Untitled 4")).unwrap();
        let mut paths = vec![
            notes.join("Untitled-10"),
            notes.join("Untitled"),
            elsewhere.clone(),
            notes.join("Untitled-2"),
        ];
        migrate_untitled_names(&notes, &mut paths);
        assert_eq!(
            paths,
            vec![
                notes.join("Untitled 10"),
                notes.join("Untitled"),
                elsewhere,
                notes.join("Untitled 2"),
            ]
        );
        let read = |name: &str| std::fs::read_to_string(notes.join(name)).ok();
        assert_eq!(read("Untitled 2").as_deref(), Some("two"));
        assert_eq!(read("Untitled 10").as_deref(), Some("ten"));
        assert_eq!(read("Untitled-2"), None);
        // A taken name leaves both notes as they were.
        assert_eq!(read("Untitled-3").as_deref(), Some("taken"));
        assert_eq!(read("Untitled 3").as_deref(), Some("already here"));
        assert_eq!(read("Untitled-x").as_deref(), Some("not a number"));
        assert_eq!(read("Untitled-4"), None);
        assert_eq!(read("Untitled 4").as_deref(), Some("four"));

        // A session saved before an earlier start renamed its notes still
        // finds them.
        let mut stale = vec![notes.join("Untitled-2")];
        migrate_untitled_names(&notes, &mut stale);
        assert_eq!(stale, vec![notes.join("Untitled 2")]);
    }

    #[test]
    fn save_as_suggests_the_extension_of_the_language_a_note_reads_as() {
        let name = |chosen, markdown| suggested_note_name("Untitled 2".into(), chosen, markdown);
        assert_eq!(name(None, true), "Untitled 2.md");
        assert_eq!(name(None, false), "Untitled 2.txt");
        assert_eq!(
            name(Some(DocumentLanguage::Markdown), false),
            "Untitled 2.md"
        );
        assert_eq!(
            name(Some(DocumentLanguage::PlainText), true),
            "Untitled 2.txt"
        );
        assert_eq!(
            suggested_note_name("todo.md".into(), Some(DocumentLanguage::PlainText), false),
            "todo.md"
        );
    }

    #[test]
    fn new_tab_creates_scratch_notes_until_they_are_saved() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let first = app.active.unwrap();
        assert_eq!(app.tab(first).unwrap().title, "Untitled");
        assert!(app.tab_is_untitled(app.tab(first).unwrap()));
        // The notes' directory is no repository and has no name anyone gave
        // it: the sidebar shows a folder called what the notes are.
        let source = app
            .tab(first)
            .unwrap()
            .sidebar
            .source_control
            .as_ref()
            .unwrap();
        assert!(source.is_folder());
        assert_eq!(source.heading(), UNTITLED_FOLDER_TITLE);
        assert_eq!(source.unpushable_reason(), None);
        let scratch = directory.path().join("untitled").join("Untitled");
        assert!(scratch.is_file());
        load_selected(&mut app, first);
        assert_eq!(
            app.tab(first).unwrap().title,
            "Untitled",
            "opening the scratch file must not rename the tab to the on-disk name"
        );
        // The listing that replaces the loading panel keeps the name.
        let source = app
            .tab(first)
            .unwrap()
            .sidebar
            .source_control
            .as_ref()
            .unwrap();
        assert!(source.folder_listing().is_some(), "the listing was applied");
        assert_eq!(source.heading(), UNTITLED_FOLDER_TITLE);
        drop(app.update(Message::NewTab));
        assert_eq!(app.tabs.len(), 2);
        // The tab and the sidebar row both show the note's file name.
        assert_eq!(app.tabs[1].title, "Untitled 2");
        assert!(
            directory
                .path()
                .join("untitled")
                .join("Untitled 2")
                .is_file()
        );
        assert_eq!(
            app.session().paths,
            vec![
                scratch.clone(),
                directory.path().join("untitled").join("Untitled 2")
            ]
        );
    }

    #[test]
    fn new_tab_is_idle_while_a_modal_is_open() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        app.settings_open = true;
        drop(app.update(Message::NewTab));
        assert!(app.tabs.is_empty());
        assert!(!directory.path().join("untitled").exists());
    }

    #[test]
    fn a_modal_refuses_editor_input_but_never_an_async_completion() {
        let card = CardId::new();
        assert!(repository_action_allowed_while_modal(
            &RepositoryAction::FindReplacementLoaded {
                card,
                ticket: card.as_uuid(),
                result: Ok(None)
            }
        ));
        assert!(repository_action_allowed_while_modal(
            &RepositoryAction::FindLoaded {
                card,
                ticket: card.as_uuid(),
                result: Ok(Some(Default::default())),
            }
        ));
        assert!(!repository_action_allowed_while_modal(
            &RepositoryAction::EditorAction {
                card,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("blocked".into()),
                )),
            }
        ));
        // A dropped page render leaves the document viewer reading "Rendering
        // page" for a page it never draws, because accepting the result is
        // the only thing that clears the fence.
        assert!(repository_action_allowed_while_modal(
            &RepositoryAction::PdfPageRendered {
                card,
                request: 1,
                result: Err("fixture".into()),
            }
        ));
    }

    #[test]
    fn closing_an_empty_untitled_tab_deletes_the_scratch_file() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let scratch = app.untitled_scratch_path(id).unwrap();
        drop(app.update(Message::CloseTab(id)));
        assert!(app.tabs.is_empty());
        assert!(!scratch.exists());
    }

    #[test]
    fn closing_an_untitled_note_asks_before_discarding_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("draft note\n".into()),
                )),
            })),
        );
        drop(app.update(Message::CloseTab(id)));
        assert_eq!(app.closing, Some(id));
        assert!(app.tab(id).is_some());
        drop(app.update(Message::DiscardClose));
        assert!(app.tab(id).is_none());
        assert!(!directory.path().join("untitled").join("Untitled").exists());
    }

    #[test]
    fn save_as_turns_a_note_into_its_file_where_the_note_was() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        drop(app.update(Message::NewTab));
        let other = app.active.unwrap();
        drop(app.select_tab(id));
        load_selected(&mut app, id);
        paste(&mut app, id, "# Plan\n\nkeep this\n");
        let caret = app
            .tab(id)
            .unwrap()
            .runtime
            .navigation()
            .and_then(|navigation| navigation.editor)
            .unwrap()
            .caret;
        drop(
            app.tab_mut(id)
                .unwrap()
                .runtime
                .update(RepositoryAction::ApplyMarkdownMode {
                    card: id,
                    preview: true,
                }),
        );
        let destination = directory.path().join("kept.md");
        let scratch = app.untitled_scratch_path(id).unwrap();
        drop(app.save_as(id));
        let task = app.finish_save_as(id, Ok(Some(destination.clone())));
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "# Plan\n\nkeep this\n"
        );
        run_tasks(&mut app, task);

        assert!(!scratch.exists());
        assert!(app.tab(id).is_none());
        assert_eq!(app.tabs.len(), 2);
        let saved = &app.tabs[0];
        assert_eq!(app.tabs[1].id, other, "the file takes the note's place");
        assert_eq!(app.active, Some(saved.id));
        assert!(!app.tab_is_untitled(saved));
        assert_eq!(saved.title, "kept.md");
        assert_eq!(
            saved
                .runtime
                .navigation()
                .and_then(|navigation| navigation.editor)
                .map(|editor| editor.caret),
            Some(caret)
        );
        assert!(
            saved.runtime.editor_text().is_some() && !saved.runtime.editable_surface_visible(),
            "the file is previewed as the note was"
        );
    }

    #[test]
    fn save_and_close_closes_the_note_it_saves() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "closing\n");
        let scratch = app.untitled_scratch_path(id).unwrap();
        drop(app.update(Message::CloseTab(id)));
        assert_eq!(app.closing, Some(id));
        // The chooser it opens is answered below.
        drop(app.update(Message::SaveClose));
        assert!(app.pending_save_as.contains_key(&id));
        let destination = directory.path().join("closed.txt");
        let task = app.finish_save_as(id, Ok(Some(destination.clone())));
        run_tasks(&mut app, task);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "closing\n");
        assert!(app.tabs.is_empty(), "the saved note is not reopened");
        assert_eq!(app.closing, None);
        assert!(!scratch.exists());
    }

    #[test]
    fn cancelling_save_and_close_keeps_the_note_and_its_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "keep me\n");
        let scratch = app.untitled_scratch_path(id).unwrap();
        drop(app.update(Message::CloseTab(id)));
        drop(app.update(Message::SaveClose));
        // An autosave finishing while the chooser is up must find nothing
        // confirmed to close.
        assert!(!app.close_confirmed);
        drop(app.finish_save_as(id, Ok(None)));
        assert_eq!(app.closing, Some(id), "the prompt is still asking");
        assert!(app.tab(id).is_some());
        assert_eq!(app.untitled_text(id), "keep me\n");
        drop(app.update(Message::CancelClose));
        assert!(app.tab(id).is_some());
        assert!(scratch.exists());
    }

    #[test]
    fn save_and_close_while_a_saved_note_opens_closes_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "done\n");
        drop(app.save_as(id));
        let destination = directory.path().join("done.txt");
        let task = app.finish_save_as(id, Ok(Some(destination.clone())));
        drop(app.update(Message::CloseTab(id)));
        drop(app.update(Message::SaveClose));
        run_tasks(&mut app, task);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "done\n");
        assert!(app.tabs.is_empty());
        assert_eq!(app.closing, None);
    }

    #[test]
    fn discarding_a_saved_note_while_its_file_opens_closes_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "kept\n");
        let scratch = app.untitled_scratch_path(id).unwrap();
        drop(app.save_as(id));
        let destination = directory.path().join("kept.txt");
        let task = app.finish_save_as(id, Ok(Some(destination.clone())));
        drop(app.update(Message::CloseTab(id)));
        drop(app.update(Message::DiscardClose));
        run_tasks(&mut app, task);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "kept\n");
        assert!(app.tabs.is_empty(), "the discarded note is not reopened");
        assert_eq!(app.closing, None);
        assert!(!scratch.exists());
    }

    #[test]
    fn a_note_saved_as_keeps_what_was_typed_while_its_file_opened() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "first\n");
        let scratch = app.untitled_scratch_path(id);
        drop(app.save_as(id));
        let destination = directory.path().join("later.txt");
        drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
        paste(&mut app, id, "second\n");
        let note = SavedNote {
            card: id,
            selection_epoch: app.selection_epoch,
            scratch,
            path: destination.clone(),
            text: "first\n".into(),
            editor: None,
            preview: false,
            waits: 0,
        };
        drop(app.open_saved_note(note, Editor::resolve_open(destination.clone())));
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "first\nsecond\n"
        );
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.tab_is_untitled(&app.tabs[0]));
    }

    fn paste(app: &mut Editor, id: CardId, text: &str) {
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new(text.into()),
                )),
            })),
        );
    }

    #[test]
    fn save_as_keeps_edits_made_while_the_chooser_is_open() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "before the chooser\n");
        let scratch = app.untitled_scratch_path(id).unwrap();
        drop(app.save_as(id));
        // The system chooser leaves the editor usable, and a paste requested
        // before it opened can land while it is up.
        paste(&mut app, id, "while choosing\n");

        let destination = directory.path().join("note.md");
        let task = app.finish_save_as(id, Ok(Some(destination.clone())));
        run_tasks(&mut app, task);

        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "before the chooser\nwhile choosing\n"
        );
        assert!(app.tab(id).is_none());
        assert!(!scratch.exists());
        assert!(app.pending_save_as.is_empty());
    }

    #[test]
    fn save_as_saves_the_chosen_note_after_its_tab_opens_another() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let first = app.untitled_scratch_path(id).unwrap();
        std::fs::write(&first, "first note\n").unwrap();
        load_selected(&mut app, id);
        drop(app.save_as(id));

        let second = first.with_file_name("Untitled 2");
        std::fs::write(&second, "second note\n").unwrap();
        let request = app.tab(id).unwrap().next_open;
        drop(app.request_file(id, "Untitled 2".into()));
        drop(app.update(Message::FileResolved(id, request, Ok(second.clone()))));
        load_selected(&mut app, id);
        assert_eq!(app.untitled_text(id), "second note\n");

        let destination = directory.path().join("first.md");
        let task = app.finish_save_as(id, Ok(Some(destination.clone())));
        run_tasks(&mut app, task);

        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "first note\n"
        );
        assert!(app.tab(id).is_some(), "the tab now shows a different note");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second note\n");
        // The saved note moved to its file, which opened in a tab of its own.
        assert!(!first.exists());
        assert!(app.tabs.iter().any(|tab| tab.title == "first.md"));
    }

    #[test]
    fn concurrent_save_as_choosers_each_save_their_own_note() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        let mut notes = Vec::new();
        for text in ["first\n", "second\n"] {
            drop(app.update(Message::NewTab));
            let id = app.active.unwrap();
            load_selected(&mut app, id);
            paste(&mut app, id, text);
            drop(app.save_as(id));
            notes.push(id);
        }
        // A second chooser for a note that already has one is not opened.
        drop(app.save_as(notes[0]));
        assert_eq!(app.pending_save_as.len(), 2);

        for (index, id) in notes.iter().enumerate() {
            let destination = directory.path().join(format!("{index}.md"));
            let task = app.finish_save_as(*id, Ok(Some(destination)));
            run_tasks(&mut app, task);
        }

        assert_eq!(
            std::fs::read_to_string(directory.path().join("0.md")).unwrap(),
            "first\n"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("1.md")).unwrap(),
            "second\n"
        );
        // Each note became its file, in its own tab.
        assert_eq!(
            app.tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect::<Vec<_>>(),
            ["0.md", "1.md"]
        );
    }

    #[test]
    fn cancelling_window_close_keeps_tabs_settled_before_the_prompt() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("clean.txt"), "clean\n").unwrap();
        std::fs::write(directory.path().join("dirty.txt"), "saved\n").unwrap();
        let mut app = configured(&directory);
        app.settings_writable = true;
        // Without autosave, closing asks what to do with the edits.
        app.settings.editor_auto_save = false;
        let root = directory.path().to_str().unwrap();
        let clean = add(&mut app, root, Some("clean.txt"));
        load_selected(&mut app, clean);
        let dirty = add(&mut app, root, Some("dirty.txt"));
        load_selected(&mut app, dirty);
        paste(&mut app, dirty, "unsaved ");
        assert!(app.tab(dirty).unwrap().runtime.is_dirty());
        flush_session(&mut app);
        let session = app.session();

        drop(app.update(Message::CloseWindow));
        assert_eq!(app.closing, Some(dirty));
        assert_eq!(
            app.tabs.len(),
            2,
            "no tab closes before every tab is settled"
        );

        drop(app.update(Message::CancelClose));
        assert!(!app.exiting);
        assert_eq!(
            app.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            vec![clean, dirty]
        );
        assert!(app.tab(dirty).unwrap().runtime.is_dirty());
        assert_eq!(app.session(), session);

        // Settling the remaining tab finishes the shutdown.
        drop(app.update(Message::CloseWindow));
        assert_eq!(app.closing, Some(dirty));
        drop(app.update(Message::DiscardClose));
        assert!(app.tabs.is_empty());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("dirty.txt")).unwrap(),
            "saved\n"
        );
    }

    #[test]
    fn save_as_does_not_replace_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let destination = directory.path().join("existing.md");
        std::fs::write(&destination, "original\n").unwrap();
        drop(app.save_as(id));
        drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "original\n");
        assert!(app.tab(id).is_some());
        assert_eq!(
            app.notice.as_deref(),
            Some("A file already exists at that path.")
        );
    }

    #[test]
    fn saving_an_untitled_tab_requests_a_destination() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let task = app.update(Message::Repository(RepositoryAction::Save {
            card: id,
            overwrite: false,
        }));
        drop(task);
        assert!(app.tab(id).is_some());
        assert!(app.tab_is_untitled(app.tab(id).unwrap()));
        assert!(app.pending_save_as.contains_key(&id));
    }

    #[test]
    fn window_close_keeps_untitled_scratch_files_for_restore() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        app.settings_writable = true;
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let scratch = app.untitled_scratch_path(id).unwrap();
        std::fs::write(&scratch, "keep me\n").unwrap();
        load_selected(&mut app, id);
        assert!(app.untitled_has_content(id));
        assert!(!app.tab(id).unwrap().runtime.blocks_navigation());
        // The navigation write went to the blocking pool; flush it so the
        // assertion below reads real bytes.
        flush_session(&mut app);
        drop(app.update(Message::CloseWindow));
        assert!(scratch.is_file());
        assert_eq!(std::fs::read_to_string(&scratch).unwrap(), "keep me\n");
        let session = crate::preferences::load_session(&app.settings_path).unwrap();
        assert_eq!(session.paths, vec![scratch]);
    }

    fn choose_language(app: &mut Editor, id: CardId, language: Option<DocumentLanguage>) {
        drop(
            app.update(Message::Repository(RepositoryAction::ChooseLanguage {
                card: id,
                language,
            })),
        );
    }

    fn shown_language(app: &Editor, id: CardId) -> Option<DocumentLanguage> {
        Editor::tab_language(app.tab(id).unwrap())
    }

    #[test]
    fn an_untitled_note_keeps_its_chosen_language_across_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let scratch = app.untitled_scratch_path(id).unwrap();
        load_selected(&mut app, id);
        choose_language(&mut app, id, Some(DocumentLanguage::PlainText));
        let session = app.session();
        assert_eq!(session.paths, vec![scratch]);
        assert_eq!(session.languages, vec![Some(DocumentLanguage::PlainText)]);

        // The next session reopens the note with the choice, and a new note
        // beside it starts without one.
        let opened = Editor::resolve_startup(session.startup_paths(Vec::new()));
        let mut restored = configured(&directory);
        restored.restoring_session = true;
        drop(restored.update(Message::SessionOpened(0, opened)));
        let note = restored.active.unwrap();
        assert_eq!(
            shown_language(&restored, note),
            Some(DocumentLanguage::PlainText)
        );
        assert_eq!(restored.session(), session);
        drop(restored.update(Message::NewTab));
        assert_eq!(shown_language(&restored, restored.active.unwrap()), None);

        // Handing the note back to its content forgets the choice.
        choose_language(&mut app, id, None);
        assert!(app.session().languages.is_empty());
    }

    #[test]
    fn a_tab_keeps_only_the_language_of_the_note_it_shows() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        let first = app.untitled_scratch_path(id).unwrap();
        load_selected(&mut app, id);
        choose_language(&mut app, id, Some(DocumentLanguage::Markdown));

        let second = first.with_file_name("Untitled 2");
        std::fs::write(&second, "second note\n").unwrap();
        let request = app.tab(id).unwrap().next_open;
        drop(app.request_file(id, "Untitled 2".into()));
        drop(app.update(Message::FileResolved(id, request, Ok(second.clone()))));
        load_selected(&mut app, id);
        // The note the tab left is not what the session reopens it on, so
        // its choice does not come back after a restart.
        assert_eq!(app.session().paths, vec![second]);
        assert!(app.session().languages.is_empty());

        // Back on the first note, the tab still holds what was chosen there.
        let request = app.tab(id).unwrap().next_open;
        drop(app.request_file(id, "Untitled".into()));
        drop(app.update(Message::FileResolved(id, request, Ok(first))));
        load_selected(&mut app, id);
        assert_eq!(
            app.session().languages,
            vec![Some(DocumentLanguage::Markdown)]
        );
    }

    #[test]
    fn save_as_keeps_a_chosen_language_its_new_name_does_not_decide() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        // Markdown by its content, but the reader said plain text.
        paste(&mut app, id, "## Plan\n\n- **ship** it\n");
        choose_language(&mut app, id, Some(DocumentLanguage::PlainText));
        drop(app.save_as(id));
        let destination = directory.path().join("notes");
        let task = app.finish_save_as(id, Ok(Some(destination)));
        run_tasks(&mut app, task);
        let saved = app.active.unwrap();
        assert_eq!(app.tab(saved).unwrap().title, "notes");
        assert_eq!(
            shown_language(&app, saved),
            Some(DocumentLanguage::PlainText)
        );
    }

    #[test]
    fn save_as_writes_after_the_untitled_tab_is_closed() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("still save me\n".into()),
                )),
            })),
        );
        drop(app.save_as(id));
        drop(app.update(Message::CloseTab(id)));
        drop(app.update(Message::DiscardClose));
        assert!(app.tabs.is_empty());
        let destination = directory.path().join("survived.txt");
        drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "still save me\n"
        );
    }

    #[test]
    fn save_as_during_exit_continues_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        app.settings_writable = true;
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("exiting\n".into()),
                )),
            })),
        );
        drop(app.update(Message::CloseWindow));
        assert_eq!(app.closing, Some(id));
        drop(app.save_as(id));
        let destination = directory.path().join("exited.txt");
        drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "exiting\n");
        assert!(app.tabs.is_empty());
        assert!(app.exiting);
        assert_eq!(app.session().paths, Vec::<PathBuf>::new());
    }

    fn changed_path(
        path: &str,
        old: Option<&str>,
        area: cagents::repository::ChangeArea,
        kind: cagents::repository::ChangeKind,
    ) -> cagents::repository::ChangedPath {
        use cagents::repository::{ChangedPath, RepoPath};
        ChangedPath {
            path: RepoPath::parse(path).unwrap(),
            old_path: old.map(|path| RepoPath::parse(path).unwrap()),
            area,
            kind,
            conflict: None,
            submodule: false,
            added_lines: Some(1),
            removed_lines: Some(0),
            index_oid: None,
            link: None,
        }
    }

    fn changes_snapshot(
        entries: Vec<cagents::repository::ChangedPath>,
    ) -> cagents::repository::RepositorySnapshot {
        use cagents::repository::{RepositorySnapshot, StatusSnapshot, WorkingFiles};
        RepositorySnapshot {
            status: StatusSnapshot {
                entries,
                ..StatusSnapshot::default()
            },
            files: WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: Vec::new(),
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
        }
    }

    fn open_git(
        app: &mut Editor,
        root: &Path,
        file: Option<&str>,
        entries: Vec<cagents::repository::ChangedPath>,
    ) -> CardId {
        drop(app.add(
            Opened {
                root: root.to_path_buf(),
                file: file.map(PathBuf::from),
                snapshot: Some(Arc::new(changes_snapshot(entries))),
                language: None,
            },
            true,
        ));
        app.sidebar_panel = WorktreePanel::Changes;
        app.active.unwrap()
    }

    fn open_change(
        app: &mut Editor,
        id: CardId,
        path: &str,
        area: cagents::repository::ChangeArea,
    ) {
        let key = app
            .tab(id)
            .unwrap()
            .navigation
            .active_worktree()
            .cloned()
            .unwrap();
        drop(app.update(Message::Sidebar(SidebarAction::OpenChange {
            key,
            path: RepoPath::parse(path).unwrap(),
            area,
        })));
    }

    /// Custom widget ids that name more than one node. A repeated custom id
    /// aborts the process on the next draw.
    fn duplicate_custom_ids(element: &mut Element<'_, Message>) -> Vec<String> {
        use cosmic::iced::advanced::widget::Tree;
        use cosmic::iced::core::id::Internal;
        use std::collections::HashMap;

        fn tally(tree: &Tree, out: &mut HashMap<String, usize>) {
            if let Some(cosmic::iced::core::id::Id(Internal::Custom(_, name))) = &tree.id {
                *out.entry(name.to_string()).or_default() += 1;
            }
            for child in &tree.children {
                tally(child, out);
            }
        }

        let mut counts = HashMap::new();
        tally(&Tree::new(element.as_widget_mut()), &mut counts);
        let mut repeated = counts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        repeated.sort();
        repeated
    }

    #[test]
    fn clicking_a_deleted_change_opens_its_diff() {
        use cagents::repository::{ChangeArea, ChangeKind};
        let directory = tempfile::tempdir().unwrap();
        let mut app = editor();
        let id = open_git(
            &mut app,
            directory.path(),
            None,
            vec![changed_path(
                "gone.txt",
                None,
                ChangeArea::Unstaged,
                ChangeKind::Deleted,
            )],
        );
        open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
        let runtime = &app.tab(id).unwrap().runtime;
        let context = runtime.inspector_context();
        assert_eq!(context.surface, "Diff");
        assert_eq!(
            context.selected_path.as_deref(),
            Some(Path::new("gone.txt"))
        );
        assert_eq!(context.diff_basis, Some("Unstaged"));
        assert_eq!(context.diff_state, Some("Loading"));
        assert!(runtime.comparison_old_path().is_none());
        assert!(app.tab(id).unwrap().pending_file.is_none());
        assert!(app.notice.is_none());
        let repeated = duplicate_custom_ids(&mut app.view());
        assert!(
            repeated.is_empty(),
            "the changes-to-diff frame mounts {repeated:?} more than once"
        );
    }

    #[test]
    fn open_tabs_mount_once_in_the_header_center() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
        let mut app = editor();
        let id = open_git(&mut app, root, Some("notes.txt"), Vec::new());
        file_loaded(&mut app, id, root, "notes.txt");
        assert_eq!(app.tab(id).unwrap().title, "notes.txt");
        assert_eq!(
            app.header_center().len(),
            1,
            "the open tab strip lives in the header center"
        );
        let repeated = duplicate_custom_ids(&mut app.view());
        assert!(
            repeated.is_empty(),
            "the header tab strip mounts {repeated:?} more than once"
        );
    }

    #[test]
    fn line_height_setting_applies_to_open_buffers_within_range() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
        let mut app = editor();
        let id = open_git(&mut app, root, Some("notes.txt"), Vec::new());
        file_loaded(&mut app, id, root, "notes.txt");
        drop(app.update(Message::LineHeightChanged("1.8".into())));
        assert_eq!(app.settings.terminal_line_height, 1.8);
        assert_eq!(app.line_height_draft, "1.8");
        drop(app.update(Message::LineHeightChanged("wide".into())));
        drop(app.update(Message::LineHeightChanged("5.0".into())));
        assert_eq!(app.settings.terminal_line_height, 1.8);
        assert_eq!(app.line_height_draft, "5.0");
    }

    #[test]
    fn clicking_a_renamed_change_opens_the_diff_against_its_old_path() {
        use cagents::repository::{ChangeArea, ChangeKind};
        let directory = tempfile::tempdir().unwrap();
        let mut app = editor();
        let id = open_git(
            &mut app,
            directory.path(),
            None,
            vec![changed_path(
                "renamed.txt",
                Some("original.txt"),
                ChangeArea::Staged,
                ChangeKind::Renamed,
            )],
        );
        open_change(&mut app, id, "renamed.txt", ChangeArea::Staged);
        let runtime = &app.tab(id).unwrap().runtime;
        let context = runtime.inspector_context();
        assert_eq!(context.surface, "Diff");
        assert_eq!(
            context.selected_path.as_deref(),
            Some(Path::new("renamed.txt"))
        );
        assert_eq!(context.diff_basis, Some("Staged"));
        assert_eq!(
            runtime.comparison_old_path().as_deref(),
            Some(Path::new("original.txt"))
        );
        assert!(app.notice.is_none());
    }

    #[test]
    fn a_change_row_waits_for_autosave_or_opens_beside_unsaved_edits() {
        use cagents::repository::{ChangeArea, ChangeKind};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
        let mut app = editor();
        app.settings.editor_auto_save = false;
        let id = open_git(
            &mut app,
            root,
            Some("notes.txt"),
            vec![changed_path(
                "gone.txt",
                None,
                ChangeArea::Unstaged,
                ChangeKind::Deleted,
            )],
        );
        file_loaded(&mut app, id, root, "notes.txt");
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("typed".into()),
                )),
            })),
        );
        assert!(app.tab(id).unwrap().runtime.blocks_navigation());
        open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
        let runtime = &app.tab(id).unwrap().runtime;
        assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
        assert_eq!(runtime.inspector_context().surface, "Editor");
        // The change opens in a tab beside these edits, once its folder is
        // read, saying why.
        assert_eq!(
            app.notice.take().as_deref(),
            Some("Opened gone.txt in a new tab; notes.txt has unsaved edits.")
        );
        assert!(app.tab(id).unwrap().pending_file.is_none());

        // With autosave, the change waits on the save it starts.
        let tab = app.tab_mut(id).unwrap();
        tab.runtime.set_auto_save(true);
        open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
        let pending = app.tab(id).unwrap().pending_file.as_ref().unwrap();
        assert_eq!(pending.change, Some(ChangeArea::Unstaged));
        assert!(pending.awaits_save);
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("notes.txt"))
        );
        assert!(app.notice.is_none(), "{:?}", app.notice);
    }

    #[test]
    fn opening_a_change_tracks_that_file_instead_of_the_one_already_open() {
        use cagents::repository::{ChangeArea, ChangeKind};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
        let mut app = editor();
        let id = open_git(
            &mut app,
            root,
            Some("notes.txt"),
            vec![changed_path(
                "gone.txt",
                None,
                ChangeArea::Unstaged,
                ChangeKind::Deleted,
            )],
        );
        file_loaded(&mut app, id, root, "notes.txt");
        assert_eq!(app.tab(id).unwrap().title, "notes.txt");
        let epoch = app.selection_epoch;
        open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
        let tab = app.tab(id).unwrap();
        assert!(app.selection_epoch != epoch);
        assert_eq!(tab.title, "gone.txt");
        assert_eq!(
            tab.owned_file.as_deref(),
            Some(root.join("gone.txt").as_path())
        );
        assert_eq!(
            app.session().paths,
            vec![root.join("gone.txt")],
            "a restart would otherwise reopen the file that was open before the click"
        );
        drop(app.update(Message::Navigate(Direction::Back)));
        assert_eq!(
            app.tab(id)
                .unwrap()
                .pending_file
                .as_ref()
                .map(|pending| pending.path.as_path()),
            Some(Path::new("notes.txt")),
            "the previous file is no longer considered the one this tab has open"
        );
        let request = app.tab(id).unwrap().pending_file.as_ref().unwrap().request;
        drop(app.update(Message::FileResolved(
            id,
            request,
            Ok(root.join("notes.txt")),
        )));
        drop(app.update(Message::Navigate(Direction::Forward)));
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.title, "gone.txt");
        assert!(tab.runtime.shows_diff());
        assert_eq!(
            tab.runtime.selected_diff_basis(),
            &DiffBasis::IndexToWorktree
        );
    }

    /// A plain folder with `a.txt` and `b.txt`, nested in a private parent
    /// as a real checkout is, and a tab open on `a.txt` with an unsaved
    /// edit.
    fn dirty_tab(auto_save: bool) -> (tempfile::TempDir, PathBuf, Editor, CardId) {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("folder");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("b.txt"), "beta").unwrap();
        let mut app = editor();
        app.settings.editor_auto_save = auto_save;
        // A real read: a save writes only over the file it attested.
        let task = app.add(
            Opened {
                root: root.clone(),
                file: Some("a.txt".into()),
                snapshot: None,
                language: None,
            },
            true,
        );
        run_tasks(&mut app, task);
        let id = app.active.unwrap();
        assert_eq!(
            app.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some("alpha")
        );
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("typed ".into()),
                )),
            })),
        );
        assert!(app.tab(id).unwrap().runtime.blocks_navigation());
        (parent, root, app, id)
    }

    #[test]
    fn autosave_saves_the_file_being_left_and_then_opens_the_one_asked_for() {
        let (_parent, root, mut app, id) = dirty_tab(true);
        let task = app.request_file(id, "b.txt".into());
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert!(
            app.tab(id)
                .unwrap()
                .pending_file
                .as_ref()
                .unwrap()
                .awaits_save
        );
        run_tasks(&mut app, task);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "typed alpha"
        );
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("b.txt")));
        assert_eq!(tab.title, "b.txt");
        assert_eq!(app.tabs.len(), 1);
        assert!(app.notice.is_none(), "{:?}", app.notice);
        // Back returns to the file that was saved on the way out.
        let task = app.update(Message::Navigate(Direction::Back));
        run_tasks(&mut app, task);
        assert_eq!(
            app.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some("typed alpha")
        );
    }

    #[test]
    fn a_save_that_fails_on_the_way_out_keeps_the_file_and_says_why() {
        use std::os::unix::fs::PermissionsExt;
        let (_parent, root, mut app, id) = dirty_tab(true);
        let task = app.request_file(id, "b.txt".into());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        run_tasks(&mut app, task);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if std::fs::read_to_string(root.join("a.txt")).unwrap() != "alpha" {
            // Running as a user permissions do not stop; nothing to observe.
            return;
        }
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
        assert!(tab.runtime.is_dirty());
        assert!(tab.pending_file.is_none());
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|notice| notice.contains("b.txt wasn't opened")),
            "{:?}",
            app.notice
        );
    }

    #[test]
    fn without_autosave_another_file_opens_beside_the_unsaved_one() {
        let (_parent, root, mut app, id) = dirty_tab(false);
        add(&mut app, root.to_str().unwrap(), None);
        app.activate(id);
        let task = app.request_file(id, "b.txt".into());
        assert_eq!(
            app.notice.as_deref(),
            Some("Opened b.txt in a new tab; a.txt has unsaved edits.")
        );
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.tabs[0].id, id);
        let beside = &app.tabs[1];
        assert_eq!(app.active, Some(beside.id));
        assert_eq!(beside.runtime.selected_path(), Some(Path::new("b.txt")));
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
        assert!(tab.runtime.is_dirty());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "alpha"
        );
    }

    #[test]
    fn a_line_opened_over_unsaved_edits_lands_after_the_save_or_beside_them() {
        let target = LineTarget {
            line: 3,
            column: Some(2),
        };
        for auto_save in [true, false] {
            let (_parent, root, mut app, id) = dirty_tab(auto_save);
            std::fs::write(root.join("b.txt"), "one\ntwo\nthree\n").unwrap();
            let task = app.request_file_at(id, "b.txt".into(), Some(target));
            run_tasks(&mut app, task);
            let opened = app.active.unwrap();
            assert_eq!(opened == id, auto_save, "autosave {auto_save}");
            assert_eq!(
                app.tab(opened).unwrap().runtime.selected_path(),
                Some(Path::new("b.txt"))
            );
            assert_eq!(caret(&app, opened), Some((3, 2)), "autosave {auto_save}");
        }
    }

    #[test]
    fn closing_with_autosave_saves_and_closes_without_asking() {
        let (_parent, root, mut app, id) = dirty_tab(true);
        let task = app.update(Message::CloseTab(id));
        assert_eq!(app.closing, None, "no Save or Discard prompt");
        run_tasks(&mut app, task);
        assert!(app.tabs.is_empty());
        assert_eq!(app.closing, None);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "typed alpha"
        );
        assert!(!app.closed_tabs.is_empty());
    }

    /// Runs `task` as [`run_tasks`] does, pasting `typed` into `id` once,
    /// right after the first autosave starts: typing while it runs.
    fn run_tasks_typing_during_save(
        app: &mut Editor,
        task: Task<Message>,
        id: CardId,
        typed: &str,
    ) {
        use cosmic::iced::futures::StreamExt;
        let mut typing = Some(typed);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut pending = vec![task];
                while let Some(task) = pending.pop() {
                    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                        continue;
                    };
                    while let Some(action) = stream.next().await {
                        let iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                        else {
                            continue;
                        };
                        let due = matches!(
                            message,
                            Message::Repository(RepositoryAction::AutoSaveDue { .. })
                        );
                        pending.push(app.update(message));
                        if due
                            && app.tab(id).is_some_and(|tab| tab.runtime.is_saving())
                            && let Some(typed) = typing.take()
                        {
                            paste(app, id, typed);
                        }
                    }
                }
            });
        assert!(typing.is_none(), "no save started");
    }

    /// Makes `id`'s next save be refused, as when ceditor cannot place file
    /// recovery for it: the tab already answers to another recovery window.
    fn refuse_saves(app: &mut Editor, id: CardId) {
        let elsewhere: cagents_ui_kit::operation_recovery::Shared = Default::default();
        if !app
            .tab_mut(id)
            .unwrap()
            .runtime
            .configure_save_recovery(elsewhere, Vec::new())
        {
            // Bound to the window's by an earlier save: the window moves on.
            app.operation_recovery = Default::default();
        }
    }

    #[test]
    fn typing_while_leaving_saves_again_and_then_opens() {
        let (_parent, root, mut app, id) = dirty_tab(true);
        let task = app.request_file(id, "b.txt".into());
        run_tasks_typing_during_save(&mut app, task, id, "more ");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "typed more alpha"
        );
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("b.txt")));
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn a_refused_save_opens_the_file_beside_the_edits() {
        let (_parent, root, mut app, id) = dirty_tab(true);
        refuse_saves(&mut app, id);
        let task = app.request_file(id, "b.txt".into());
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 2);
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
        assert!(tab.runtime.is_dirty());
        assert!(tab.pending_file.is_none());
        assert_eq!(
            app.tabs[1].runtime.selected_path(),
            Some(Path::new("b.txt"))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "alpha"
        );
    }

    #[test]
    fn back_over_a_refused_save_refuses_rather_than_opening_beside() {
        let (_parent, _root, mut app, id) = dirty_tab(true);
        // Visit b.txt and come back, saving on the way.
        let task = app.request_file(id, "b.txt".into());
        run_tasks(&mut app, task);
        let task = app.update(Message::Navigate(Direction::Back));
        run_tasks(&mut app, task);
        assert_eq!(
            app.tab(id).unwrap().runtime.selected_path(),
            Some(Path::new("a.txt"))
        );
        paste(&mut app, id, "again ");
        refuse_saves(&mut app, id);
        app.notice = None;
        let task = app.update(Message::Navigate(Direction::Forward));
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 1, "history opens nothing beside");
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
        assert!(tab.runtime.is_dirty());
        assert_eq!(
            app.notice.as_deref(),
            Some("Save or discard changes in a.txt before navigating.")
        );
    }

    #[test]
    fn closing_over_a_refused_save_asks_instead() {
        let (_parent, _root, mut app, id) = dirty_tab(true);
        refuse_saves(&mut app, id);
        let task = app.update(Message::CloseTab(id));
        run_tasks(&mut app, task);
        assert_eq!(app.closing, Some(id));
        let tab = app.tab(id).unwrap();
        assert!(!tab.close_when_saved, "a later save must not close the tab");
        assert!(tab.runtime.is_dirty());
    }

    #[test]
    fn closing_over_a_failed_save_asks_with_its_error() {
        use std::os::unix::fs::PermissionsExt;
        let (_parent, root, mut app, id) = dirty_tab(true);
        let task = app.update(Message::CloseTab(id));
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        run_tasks(&mut app, task);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if std::fs::read_to_string(root.join("a.txt")).unwrap() != "alpha" {
            // Running as a user permissions do not stop; nothing to observe.
            return;
        }
        assert_eq!(app.closing, Some(id));
        let tab = app.tab(id).unwrap();
        assert!(!tab.close_when_saved);
        assert!(tab.runtime.save_error().is_some());
    }

    #[test]
    fn closing_while_an_open_waits_on_the_save_just_closes() {
        let (_parent, root, mut app, id) = dirty_tab(true);
        let open = app.request_file(id, "b.txt".into());
        let close = app.update(Message::CloseTab(id));
        run_tasks(&mut app, Task::batch([open, close]));
        assert!(app.tabs.is_empty());
        assert_eq!(app.closing, None);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "typed alpha"
        );
    }

    #[test]
    fn closing_the_window_saves_autosaved_tabs_rather_than_asking() {
        let (_parent, root, mut app, first) = dirty_tab(true);
        let task = app.add(
            Opened {
                root: root.clone(),
                file: Some("b.txt".into()),
                snapshot: None,
                language: None,
            },
            true,
        );
        run_tasks(&mut app, task);
        let second = app.active.unwrap();
        assert_ne!(first, second);
        paste(&mut app, second, "typed ");
        let task = app.update(Message::CloseWindow);
        assert_eq!(app.closing, None, "no Save or Discard prompt");
        run_tasks(&mut app, task);
        assert!(app.tabs.is_empty());
        assert_eq!(app.closing, None);
        for (name, text) in [("a.txt", "typed alpha"), ("b.txt", "typed beta")] {
            assert_eq!(std::fs::read_to_string(root.join(name)).unwrap(), text);
        }
    }

    #[test]
    fn closing_without_autosave_still_asks() {
        let (_parent, _root, mut app, id) = dirty_tab(false);
        drop(app.update(Message::CloseTab(id)));
        assert_eq!(app.closing, Some(id));
    }

    #[test]
    fn reopening_a_closed_tab_puts_it_back_where_it_was_on_its_file() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("folder");
        std::fs::create_dir_all(root.join("src")).unwrap();
        for name in ["a.txt", "src/b.txt", "c.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let root = root.canonicalize().unwrap();
        let mut app = editor();
        let folder = root.to_str().unwrap();
        let ids: Vec<_> = ["a.txt", "src/b.txt", "c.txt"]
            .into_iter()
            .map(|file| add(&mut app, folder, Some(file)))
            .collect();
        drop(app.update(Message::CloseTab(ids[1])));
        assert_eq!(app.tabs.len(), 2);
        let task = app.update(Message::ReopenClosedTab);
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 3);
        let reopened = &app.tabs[1];
        assert_eq!(app.active, Some(reopened.id));
        // The folder the tab had, not the file's own directory.
        assert_eq!(reopened.runtime.descriptor.worktree, root);
        assert_eq!(
            reopened.runtime.selected_path(),
            Some(Path::new("src/b.txt"))
        );
        assert!(app.closed_tabs.is_empty());
        // Nothing left to reopen does nothing.
        let task = app.update(Message::ReopenClosedTab);
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 3);
    }

    #[test]
    fn a_closed_tab_whose_file_is_gone_reopens_on_its_folder() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("folder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        let root = root.canonicalize().unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some("a.txt"));
        drop(app.update(Message::CloseTab(id)));
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let task = app.update(Message::ReopenClosedTab);
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 1);
        let reopened = &app.tabs[0];
        assert_eq!(reopened.runtime.descriptor.worktree, root);
        assert_eq!(reopened.runtime.selected_path(), None);
        assert!(app.notice.is_none(), "{:?}", app.notice);
    }

    #[test]
    fn untitled_notes_are_not_remembered_for_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        drop(app.update(Message::CloseTab(id)));
        assert!(app.tabs.iter().all(|tab| tab.id != id));
        assert!(app.closed_tabs.is_empty());
    }

    #[test]
    fn page_keys_step_through_the_strip_and_alt_digits_jump_to_a_place() {
        use keyboard::Modifiers;
        let mut app = editor();
        let ids: Vec<_> = (0..4)
            .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
            .collect();
        let press = |app: &mut Editor, event: keyboard::Event| {
            drop(app.update(Message::Key(event, false)));
            app.active.unwrap()
        };
        let next = named_key(keyboard::key::Named::PageDown, Modifiers::CTRL);
        let previous = named_key(keyboard::key::Named::PageUp, Modifiers::CTRL);
        assert_eq!(press(&mut app, next.clone()), ids[0], "wraps to the first");
        assert_eq!(
            press(&mut app, previous.clone()),
            ids[3],
            "wraps to the last"
        );
        assert_eq!(press(&mut app, previous.clone()), ids[2]);
        let digit = |digit: &str, code| {
            let event = character_key(digit, code);
            let keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                text,
                repeat,
                ..
            } = event
            else {
                unreachable!()
            };
            keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                modifiers: Modifiers::ALT,
                text,
                repeat,
            }
        };
        assert_eq!(
            press(&mut app, digit("1", keyboard::key::Code::Digit1)),
            ids[0]
        );
        assert_eq!(
            press(&mut app, digit("9", keyboard::key::Code::Digit9)),
            ids[3],
            "Alt+9 is the last tab"
        );
        assert_eq!(
            press(&mut app, digit("2", keyboard::key::Code::Digit2)),
            ids[1]
        );
        // Strip order, not the order tabs were used in.
        assert_eq!(press(&mut app, next.clone()), ids[2]);
        // A text field typed the digit; the tab stays.
        drop(app.update(Message::Key(digit("1", keyboard::key::Code::Digit1), true)));
        assert_eq!(app.active, Some(ids[2]));
        // With Shift the chord is the buffer's.
        let mut shifted = digit("1", keyboard::key::Code::Digit1);
        if let keyboard::Event::KeyPressed { modifiers, .. } = &mut shifted {
            *modifiers |= Modifiers::SHIFT;
        }
        assert_eq!(press(&mut app, shifted), ids[2]);
        // The digit row counts where its unshifted keys type symbols.
        let azerty = keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("&".into()),
            modified_key: keyboard::Key::Character("&".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Digit1),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::ALT,
            text: None,
            repeat: false,
        };
        assert_eq!(press(&mut app, azerty), ids[0]);
        drop(app.update(Message::GoToTab(2)));
        // A dialog keeps the keyboard.
        app.settings_open = true;
        assert_eq!(press(&mut app, next), ids[2]);
        assert_eq!(
            press(&mut app, digit("1", keyboard::key::Code::Digit1)),
            ids[2]
        );
    }

    #[test]
    fn every_failed_session_entry_is_reported() {
        let mut app = editor();
        drop(app.update(Message::SessionOpened(
            0,
            vec![
                (false, Err("/gone/one: missing".into())),
                (false, Err("/gone/two: missing".into())),
            ],
        )));
        let notice = app.notice.as_deref().unwrap();
        assert!(notice.starts_with("2 files or folders couldn't be opened"));
        assert!(notice.contains("/gone/one: missing"));
        assert!(notice.contains("/gone/two: missing"));
    }
}
