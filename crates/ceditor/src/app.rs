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
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.attachment
                .reconcile_runtime_completion(&mut self.lsp, &tab.runtime);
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
                        tab.attachment.synchronize_runtime_change(
                            &mut self.lsp,
                            &mut tab.runtime,
                            version,
                            &edits,
                            text,
                        );
                        // Undo, Replace and an accepted completion change the
                        // text without a caret action: the information described
                        // the text before them.
                        tab.runtime.set_editor_hover(None, None);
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
                        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                            let _ = tab
                                .attachment
                                .request_completion_for(&mut self.lsp, doc, at);
                        }
                        return Task::none();
                    }
                    let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else {
                        return Task::none();
                    };
                    let _ = tab.attachment.request_hover_for(&mut self.lsp, doc, at);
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
mod tests;
