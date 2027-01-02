use std::collections::BTreeMap;

use cagents::{
    agent, notifications,
    settings::{
        self, AppSettings, AppTheme, KeyboardShortcuts, LinkOpenDestination, LinkOpenGesture,
        PullRequestOpenTarget, TerminalCursorStyle,
    },
    terminal, work,
};
use cagents_ui_kit::{
    design, ui_controls::sentence, workspace, workspace_widget::GlobalShortcut as Command,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SettingsCategory {
    Notifications,
    /// "Closing & restarting". Saved windows and recent commands know the page
    /// by the name it had when it held more.
    General,
    Appearance,
    Terminal,
    Editor,
    NativeChat,
    Inspector,
    Links,
    Projects,
    Keyboard,
    Accounts,
    Experimental,
    About,
}

impl SettingsCategory {
    /// In the order people come to change them, most often first.
    pub(crate) const ALL: [Self; 13] = [
        Self::Appearance,
        Self::NativeChat,
        Self::Accounts,
        Self::Notifications,
        Self::Keyboard,
        Self::Projects,
        Self::Terminal,
        Self::Editor,
        Self::Links,
        Self::Inspector,
        Self::General,
        Self::Experimental,
        Self::About,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Notifications => "Notifications",
            Self::General => "Closing & restarting",
            Self::Appearance => "Appearance",
            Self::Terminal => "Terminal",
            Self::Editor => "Editor",
            Self::NativeChat => "Chats",
            Self::Inspector => "Inspector",
            Self::Links => "Browser & links",
            Self::Projects => "Projects",
            Self::Keyboard => "Keyboard",
            Self::Accounts => "Accounts",
            Self::Experimental => "Experimental",
            Self::About => "About",
        }
    }

    /// What the page used to be called, which the search still finds.
    pub(crate) const fn former_label(self) -> Option<&'static str> {
        match self {
            Self::NativeChat => Some("Native chat"),
            _ => None,
        }
    }

    /// Whether the category has a page. Experimental has none while this
    /// build offers no experiment.
    pub fn shown(self) -> bool {
        self != Self::Experimental || !settings::Experiment::ALL.is_empty()
    }

    /// The categories with a page, in the order the pane lists them.
    pub fn listed() -> impl Iterator<Item = Self> {
        Self::ALL.into_iter().filter(|category| category.shown())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsField {
    Notifications(notifications::Field),
    AppTheme,
    UiScale,
    TerminalLineHeight,
    TerminalPadding,
    TerminalScrollSpeed,
    TerminalScrollOnInput,
    TerminalClipboardWrite,
    TerminalCursorStyle,
    TerminalTheme,
    TerminalMinimumContrast,
    WorkStaleAfterDays,
    /// Whether a focused terminal keeps the keys shells use, as
    /// `AppSettings::terminal_keeps_shell_keys` reads it.
    TerminalKeepsShellKeys,
    TerminalFontSize,
    TerminalFontFamily,
    ConfirmMultilinePaste,
    BrowserSearchEngine,
    BrowserSearchUrl,
    EditorFontFamily,
    EditorFontSize,
    InterfaceFontFamily,
    InterfaceFontSize,
    ChatFontFamily,
    ChatFontSize,
    TerminalScrollbackMib,
    ManagedWorktreeDirectory,
    NotifyMergedWorktrees,
    DeleteFinishedWorktrees,
    DeleteFinishedWorktreesAfterHours,
    WorktreeSort,
    SidebarWorktrees,
    DefaultWorktreePane,
    DefaultChannelPane,
    DefaultColumnFraction,
    LinkOpenDestination,
    EditorAutoSave,
    EditorAutoClose,
    EditorWrapLines,
    EditorWrapProse,
    DiffHideUnchanged,
    DiffIgnoreWhitespace,
    ChatEnterSends,
    ChatExpandToolGroups,
    ChatContentFraction,
    ComposerStatusBar(settings::ComposerStatusBarItem),
    ResetComposerStatusBar,
    DictationModel,
    DictationSends,
    PanesSideBySide,
    PaneGap,
    PaneCornerRadius,
    PaneOutlineWidth,
    PaneHighlightActive,
    ShowStatusBar,
    AccountUsageDisplay,
    ShowResetCountdown,
    ContextUsageDisplay,
    ShowWorktreeChangesIcons,
    ShowMentionedPullRequests,
    PullRequestCopyFormat,
    InspectorOpenByDefault,
    InspectorShowWork,
    InspectorWidth,
    RelaunchAgentsOnUpgrade,
    ResumeSessionsAfterReboot,
    CreditCagentsInCommits,
    SendProblemsBack,
    TrustProjectsInChats,
    CheckForUpdates,
    EarlyUpdates,
    EditorSyntaxTheme,
    Confirm(settings::Confirmation),
    /// Whether a provider is in use, as `AppSettings::uses_provider` reads it.
    UseProvider(agent::Provider),
    /// Whether an experiment is on, as `AppSettings::experiment` reads it.
    Experiment(settings::Experiment),
    FocusFollowsMouse,
    LinkOpenGesture,
    PullRequestOpenTarget,
    ShortcutNewTerminal,
    ShortcutNewChannel,
    ShortcutClonePane,
    ShortcutCloseFocusedColumn,
    ShortcutSearchProjects,
    ShortcutFindInPane,
    ShortcutPreviousColumn,
    ShortcutNextColumn,
    ShortcutCyclePaneWidth,
    ShortcutFitPanes,
    ShortcutPreviousWorkspace,
    ShortcutNextWorkspace,
    ShortcutReviewToggleViewed,
    ShortcutReviewNextFile,
    ShortcutReviewPreviousFile,
    ShortcutReviewNextUnviewed,
    ShortcutReviewNextChange,
    ShortcutReviewPreviousChange,
    ShortcutCommandPalette,
    ShortcutNewThread,
    ShortcutChatPermissions,
    ShortcutChatModel,
    ShortcutChatAccount,
    ShortcutToggleInspector,
    ShortcutOpenSettings,
    ShortcutMovePaneLeft,
    ShortcutMovePaneRight,
    ShortcutReopenPane,
    ShortcutFocusPane1,
    ShortcutFocusPane2,
    ShortcutFocusPane3,
    ShortcutFocusPane4,
    ShortcutFocusPane5,
    ShortcutFocusPane6,
    ShortcutFocusPane7,
    ShortcutFocusPane8,
    ShortcutFocusPane9,
    ShortcutToggleProjects,
    ShortcutRenamePane,
    ShortcutOpenWorktrees,
    ShortcutDictate,
    ShortcutFilterAttention,
    ShortcutOpenProject,
    ShortcutToggleCheckouts,
    ShortcutRunCommand,
    ShortcutToggleAllInspectors,
    ShortcutToggleWorkspace,
    ShortcutAssignSlot1,
    ShortcutAssignSlot2,
    ShortcutAssignSlot3,
    ShortcutAssignSlot4,
    ShortcutAssignSlot5,
    ShortcutAssignSlot6,
    ShortcutAssignSlot7,
    ShortcutAssignSlot8,
    ShortcutAssignSlot9,
    ShortcutOpenCandidates,
    ShortcutNewEditor,
    ShortcutToggleTabFocus,
    ShortcutNextDecision,
    ShortcutEndChat,
    ShortcutPreviousDecision,
    ShortcutQuickChat,
    ShortcutGoBack,
    ShortcutGoForward,
    ShortcutGoToLine,
    ShortcutSearchFiles,
    ShortcutReviewNextPullRequest,
    ShortcutReviewPreviousPullRequest,
}

impl SettingsField {
    /// What the background service goes by, so a window that works with a
    /// device shows and changes the device's. Trusted projects and deleting
    /// finished worktrees are the device's too, and have pages of their own.
    pub const OF_THE_DAEMON: [Self; 6] = [
        Self::NotifyMergedWorktrees,
        Self::ManagedWorktreeDirectory,
        Self::WorkStaleAfterDays,
        Self::CreditCagentsInCommits,
        Self::SendProblemsBack,
        Self::ResumeSessionsAfterReboot,
    ];

    /// The shortcut table in `KeyboardShortcuts::actions` order.
    pub const SHORTCUTS: [Self; 69] = [
        Self::ShortcutNewTerminal,
        Self::ShortcutNewChannel,
        Self::ShortcutClonePane,
        Self::ShortcutCloseFocusedColumn,
        Self::ShortcutSearchProjects,
        Self::ShortcutFindInPane,
        Self::ShortcutPreviousColumn,
        Self::ShortcutNextColumn,
        Self::ShortcutCyclePaneWidth,
        Self::ShortcutPreviousWorkspace,
        Self::ShortcutNextWorkspace,
        Self::ShortcutReviewToggleViewed,
        Self::ShortcutReviewNextFile,
        Self::ShortcutReviewPreviousFile,
        Self::ShortcutReviewNextUnviewed,
        Self::ShortcutReviewNextChange,
        Self::ShortcutReviewPreviousChange,
        Self::ShortcutCommandPalette,
        Self::ShortcutNewThread,
        Self::ShortcutChatPermissions,
        Self::ShortcutChatModel,
        Self::ShortcutChatAccount,
        Self::ShortcutToggleInspector,
        Self::ShortcutOpenSettings,
        Self::ShortcutMovePaneLeft,
        Self::ShortcutMovePaneRight,
        Self::ShortcutReopenPane,
        Self::ShortcutFocusPane1,
        Self::ShortcutFocusPane2,
        Self::ShortcutFocusPane3,
        Self::ShortcutFocusPane4,
        Self::ShortcutFocusPane5,
        Self::ShortcutFocusPane6,
        Self::ShortcutFocusPane7,
        Self::ShortcutFocusPane8,
        Self::ShortcutFocusPane9,
        Self::ShortcutToggleProjects,
        Self::ShortcutRenamePane,
        Self::ShortcutOpenWorktrees,
        Self::ShortcutDictate,
        Self::ShortcutFilterAttention,
        Self::ShortcutOpenProject,
        Self::ShortcutToggleCheckouts,
        Self::ShortcutRunCommand,
        Self::ShortcutFitPanes,
        Self::ShortcutToggleAllInspectors,
        Self::ShortcutToggleWorkspace,
        Self::ShortcutAssignSlot1,
        Self::ShortcutAssignSlot2,
        Self::ShortcutAssignSlot3,
        Self::ShortcutAssignSlot4,
        Self::ShortcutAssignSlot5,
        Self::ShortcutAssignSlot6,
        Self::ShortcutAssignSlot7,
        Self::ShortcutAssignSlot8,
        Self::ShortcutAssignSlot9,
        Self::ShortcutOpenCandidates,
        Self::ShortcutNewEditor,
        Self::ShortcutToggleTabFocus,
        Self::ShortcutNextDecision,
        Self::ShortcutEndChat,
        Self::ShortcutPreviousDecision,
        Self::ShortcutQuickChat,
        Self::ShortcutGoBack,
        Self::ShortcutGoForward,
        Self::ShortcutGoToLine,
        Self::ShortcutSearchFiles,
        Self::ShortcutReviewNextPullRequest,
        Self::ShortcutReviewPreviousPullRequest,
    ];

    /// The shortcut table in the order the settings pane lists it: as
    /// [`Self::SHORTCUTS`], with each action placed beside the one it
    /// belongs with. [`Self::SHORTCUTS`] keeps the stored order, which a
    /// newer action joins at the end.
    pub fn shortcuts_in_display_order() -> impl Iterator<Item = Self> {
        Self::SHORTCUTS
            .into_iter()
            .filter(|field| {
                !Self::SHORTCUTS_LISTED_BESIDE
                    .iter()
                    .any(|(_, placed)| placed == field)
            })
            .flat_map(|field| {
                let follows = Self::SHORTCUTS_LISTED_BESIDE
                    .iter()
                    .filter(move |(beside, _)| *beside == field)
                    .map(|(_, placed)| *placed);
                std::iter::once(field).chain(follows)
            })
    }

    /// Actions listed right after the one they belong with, rather than where
    /// the stored order has them.
    const SHORTCUTS_LISTED_BESIDE: [(Self, Self); 10] = [
        (
            Self::ShortcutReviewPreviousChange,
            Self::ShortcutReviewNextPullRequest,
        ),
        (
            Self::ShortcutReviewPreviousChange,
            Self::ShortcutReviewPreviousPullRequest,
        ),
        (Self::ShortcutSearchProjects, Self::ShortcutSearchFiles),
        (Self::ShortcutCloseFocusedColumn, Self::ShortcutEndChat),
        (Self::ShortcutFilterAttention, Self::ShortcutNextDecision),
        (
            Self::ShortcutFilterAttention,
            Self::ShortcutPreviousDecision,
        ),
        (Self::ShortcutNewThread, Self::ShortcutQuickChat),
        (Self::ShortcutCyclePaneWidth, Self::ShortcutFitPanes),
        (Self::ShortcutNewTerminal, Self::ShortcutNewEditor),
        (
            Self::ShortcutToggleInspector,
            Self::ShortcutToggleAllInspectors,
        ),
    ];

    /// The label the settings pane shows for this setting, which is also
    /// the name its messages use for it.
    pub fn label(self) -> &'static str {
        use notifications::Field;
        match self {
            Self::Notifications(Field::Enabled) => "Notifications",
            Self::Notifications(Field::Success) => "An agent finishes",
            Self::Notifications(Field::Failure) => "An agent fails or is stopped",
            Self::Notifications(Field::Waiting) => "An agent needs an answer",
            Self::Notifications(Field::ReviewRequests) => "Someone asks for my review",
            Self::Notifications(Field::WhileFocused) => "Also for the chat I’m looking at",
            Self::Notifications(Field::MessagePreviews) => "Show what was said",
            Self::AppTheme => "Theme",
            Self::UiScale => "Interface size",
            Self::TerminalLineHeight => "Line height",
            Self::TerminalPadding => "Space around the text",
            Self::TerminalScrollSpeed => "Scroll speed",
            Self::TerminalCursorStyle => "Cursor shape",
            Self::TerminalTheme => "Color theme",
            Self::TerminalMinimumContrast => "Make faint text readable",
            Self::WorkStaleAfterDays => "Call work stale after",
            Self::TerminalKeepsShellKeys => "Terminals keep the keys shells use",
            Self::TerminalFontSize => "Font size",
            Self::TerminalFontFamily => "Font",
            Self::TerminalScrollbackMib => "Output to keep",
            Self::ManagedWorktreeDirectory => "Put worktrees in",
            Self::WorktreeSort => "Order worktrees by",
            Self::SidebarWorktrees => "Show worktrees",
            Self::DefaultWorktreePane => "A new worktree opens with",
            Self::DefaultChannelPane => "A new channel opens with",
            Self::DefaultColumnFraction => "New panes take",
            Self::LinkOpenDestination => "Open links in",
            Self::EditorAutoSave => "Save files automatically",
            Self::EditorAutoClose => "Close brackets and quotes",
            Self::EditorWrapLines => "Wrap long lines",
            Self::EditorWrapProse => "Wrap Markdown and text",
            Self::DiffHideUnchanged => "Hide unchanged lines in diffs",
            Self::DiffIgnoreWhitespace => "Ignore whitespace in diffs",
            Self::EditorFontFamily => "Font",
            Self::EditorFontSize => "Font size",
            Self::InterfaceFontFamily => "Font",
            Self::InterfaceFontSize => "Font size",
            Self::ChatFontFamily => "Font",
            Self::ChatFontSize => "Font size",
            Self::BrowserSearchEngine => "Search with",
            Self::BrowserSearchUrl => "Search address",
            Self::ConfirmMultilinePaste => "Ask before pasting several lines",
            Self::TerminalScrollOnInput => "Return to the prompt when you type",
            Self::TerminalClipboardWrite => "Let programs copy to the clipboard",
            Self::ShortcutToggleProjects => "Toggle Projects sidebar",
            Self::ShortcutRenamePane => "Rename focused pane",
            Self::ShortcutCommandPalette => "Command palette",
            Self::ShortcutNewThread => "New chat",
            Self::ShortcutChatPermissions => "Choose chat permissions",
            Self::ShortcutChatModel => "Choose chat model",
            Self::ShortcutChatAccount => "Choose chat account",
            Self::ShortcutDictate => "Dictate",
            Self::ShortcutFilterAttention => "Show projects needing attention",
            Self::ShortcutOpenProject => "Open project folder",
            Self::ShortcutToggleCheckouts => "Show or hide worktrees",
            Self::ShortcutRunCommand => "Run a command",
            Self::ShortcutToggleInspector => "Toggle inspector",
            Self::ShortcutToggleAllInspectors => "Show or hide all inspectors",
            Self::ShortcutToggleWorkspace => "Enter or leave the workspace",
            Self::ShortcutAssignSlot1 => "Put in workspace slot 1",
            Self::ShortcutAssignSlot2 => "Put in workspace slot 2",
            Self::ShortcutAssignSlot3 => "Put in workspace slot 3",
            Self::ShortcutAssignSlot4 => "Put in workspace slot 4",
            Self::ShortcutAssignSlot5 => "Put in workspace slot 5",
            Self::ShortcutAssignSlot6 => "Put in workspace slot 6",
            Self::ShortcutAssignSlot7 => "Put in workspace slot 7",
            Self::ShortcutAssignSlot8 => "Put in workspace slot 8",
            Self::ShortcutAssignSlot9 => "Put in workspace slot 9",
            Self::ShortcutOpenSettings => "Open settings",
            Self::ShortcutOpenWorktrees | Self::ShortcutOpenCandidates => "Candidates",
            Self::ShortcutEndChat => "End chat",
            Self::ShortcutNextDecision => "Next agent to look at",
            Self::ShortcutPreviousDecision => "Previous agent to look at",
            Self::ShortcutQuickChat => "Quick chat",
            Self::ShortcutNewEditor => "New editor",
            Self::ShortcutToggleTabFocus => "Toggle Tab moves focus",
            Self::ShortcutGoBack => "Go back",
            Self::ShortcutGoForward => "Go forward",
            Self::ShortcutGoToLine => "Go to line",
            Self::ShortcutSearchFiles => "Search the text of files",
            Self::ShortcutReviewNextPullRequest => "Next pull request",
            Self::ShortcutReviewPreviousPullRequest => "Previous pull request",
            Self::ShortcutMovePaneLeft => "Move pane left",
            Self::ShortcutMovePaneRight => "Move pane right",
            Self::ShortcutReopenPane => "Reopen closed pane",
            Self::ShortcutFocusPane1 => "Focus pane 1",
            Self::ShortcutFocusPane2 => "Focus pane 2",
            Self::ShortcutFocusPane3 => "Focus pane 3",
            Self::ShortcutFocusPane4 => "Focus pane 4",
            Self::ShortcutFocusPane5 => "Focus pane 5",
            Self::ShortcutFocusPane6 => "Focus pane 6",
            Self::ShortcutFocusPane7 => "Focus pane 7",
            Self::ShortcutFocusPane8 => "Focus pane 8",
            Self::ShortcutFocusPane9 => "Focus pane 9",
            Self::ChatExpandToolGroups => "Show every tool call",
            Self::ChatContentFraction => "Chat content width",
            Self::ComposerStatusBar(item) => item.label(),
            Self::ResetComposerStatusBar => "What shows under the message box",
            Self::PanesSideBySide => "Most panes side by side",
            Self::PaneGap => "Space between panes",
            Self::PaneCornerRadius => "Pane corner radius",
            Self::PaneOutlineWidth => "Pane outline",
            Self::PaneHighlightActive => "Highlight the active pane",
            Self::ChatEnterSends => "Enter sends the message",
            Self::DictationModel => "Speech model",
            Self::DictationSends => "Send when dictation stops",
            Self::ShowStatusBar => "Bar at the bottom of the window",
            Self::AccountUsageDisplay => "Usage limits show",
            Self::ShowResetCountdown => "Show time until the weekly reset",
            Self::ContextUsageDisplay => "The context meter shows",
            Self::ShowWorktreeChangesIcons => "Mark worktrees with uncommitted changes",
            Self::ShowMentionedPullRequests => "Mentioned pull requests",
            Self::PullRequestCopyFormat => "Copy pull requests as",
            Self::InspectorOpenByDefault => "Show it with each pane",
            Self::InspectorShowWork => "Work",
            Self::InspectorWidth => "Width",
            Self::NotifyMergedWorktrees => "Tell me when a merged worktree still has my files",
            Self::DeleteFinishedWorktrees => "Delete finished worktrees",
            Self::DeleteFinishedWorktreesAfterHours => "Wait before deleting",
            Self::RelaunchAgentsOnUpgrade => "Update even if an agent has to be reopened by hand",
            Self::ResumeSessionsAfterReboot => "Reopen chats and agents",
            Self::CreditCagentsInCommits => "Credit cagents in agents’ commits",
            Self::SendProblemsBack => "Send problems back to the agent",
            Self::TrustProjectsInChats => "Trust your projects in chats",
            Self::CheckForUpdates => "Check for updates automatically",
            Self::EarlyUpdates => "Get nightly versions",
            Self::EditorSyntaxTheme => "Code colors",
            Self::Confirm(settings::Confirmation::StopWorkingChat) => {
                "Ending a chat that is working or waiting for you"
            }
            Self::Confirm(settings::Confirmation::CloseActiveTerminal) => {
                "Closing a terminal that is running something"
            }
            Self::Confirm(settings::Confirmation::RemoveProject) => "Removing a project",
            Self::UseProvider(provider) => provider.label(),
            Self::Experiment(experiment) => experiment.title(),
            Self::FocusFollowsMouse => "Pointing at a pane selects it",
            Self::LinkOpenGesture => "Open in the system browser with",
            Self::PullRequestOpenTarget => "Open pull requests in",
            Self::ShortcutNewTerminal => "New terminal",
            Self::ShortcutNewChannel => "New channel",
            Self::ShortcutClonePane => "Clone focused pane",
            Self::ShortcutCloseFocusedColumn => "Close focused pane",
            Self::ShortcutSearchProjects => "Search projects",
            Self::ShortcutFindInPane => "Find in pane",
            Self::ShortcutPreviousColumn => "Previous pane",
            Self::ShortcutNextColumn => "Next pane",
            Self::ShortcutCyclePaneWidth => "Cycle pane width",
            Self::ShortcutFitPanes => "Fit panes to window",
            Self::ShortcutPreviousWorkspace => "Previous channel or worktree",
            Self::ShortcutNextWorkspace => "Next channel or worktree",
            Self::ShortcutReviewToggleViewed => "Mark reviewed file viewed",
            Self::ShortcutReviewNextFile => "Next reviewed file",
            Self::ShortcutReviewPreviousFile => "Previous reviewed file",
            Self::ShortcutReviewNextUnviewed => "Next unviewed file",
            Self::ShortcutReviewNextChange => "Next change, then next file",
            Self::ShortcutReviewPreviousChange => "Previous change, then previous file",
        }
    }

    /// The category whose page holds this setting.
    pub(crate) const fn category(self) -> SettingsCategory {
        match self {
            Self::Notifications(_) | Self::NotifyMergedWorktrees => SettingsCategory::Notifications,
            Self::AccountUsageDisplay | Self::ShowResetCountdown | Self::UseProvider(_) => {
                SettingsCategory::Accounts
            }
            Self::AppTheme
            | Self::UiScale
            | Self::InterfaceFontFamily
            | Self::InterfaceFontSize
            | Self::ShowStatusBar
            | Self::DefaultColumnFraction
            | Self::PanesSideBySide
            | Self::PaneGap
            | Self::PaneCornerRadius
            | Self::PaneOutlineWidth
            | Self::PaneHighlightActive
            | Self::FocusFollowsMouse => SettingsCategory::Appearance,
            Self::TerminalLineHeight
            | Self::TerminalPadding
            | Self::TerminalScrollSpeed
            | Self::TerminalScrollOnInput
            | Self::TerminalClipboardWrite
            | Self::TerminalCursorStyle
            | Self::TerminalTheme
            | Self::TerminalMinimumContrast
            | Self::TerminalFontSize
            | Self::TerminalFontFamily
            | Self::TerminalScrollbackMib
            | Self::ConfirmMultilinePaste => SettingsCategory::Terminal,
            Self::ResumeSessionsAfterReboot | Self::Confirm(_) => SettingsCategory::General,
            Self::WorkStaleAfterDays
            | Self::ManagedWorktreeDirectory
            | Self::DeleteFinishedWorktrees
            | Self::DeleteFinishedWorktreesAfterHours
            | Self::WorktreeSort
            | Self::SidebarWorktrees
            | Self::ShowWorktreeChangesIcons
            | Self::DefaultWorktreePane
            | Self::DefaultChannelPane
            | Self::CreditCagentsInCommits
            | Self::SendProblemsBack
            | Self::TrustProjectsInChats => SettingsCategory::Projects,
            Self::ChatEnterSends
            | Self::ChatExpandToolGroups
            | Self::ChatContentFraction
            | Self::ChatFontFamily
            | Self::ChatFontSize
            | Self::ContextUsageDisplay
            | Self::ComposerStatusBar(_)
            | Self::ResetComposerStatusBar
            | Self::DictationModel
            | Self::DictationSends => SettingsCategory::NativeChat,
            Self::InspectorOpenByDefault
            | Self::InspectorShowWork
            | Self::InspectorWidth
            | Self::ShowMentionedPullRequests
            | Self::PullRequestCopyFormat => SettingsCategory::Inspector,
            Self::EditorAutoSave
            | Self::EditorAutoClose
            | Self::EditorWrapLines
            | Self::EditorWrapProse
            | Self::EditorSyntaxTheme
            | Self::EditorFontFamily
            | Self::EditorFontSize
            | Self::DiffHideUnchanged
            | Self::DiffIgnoreWhitespace => SettingsCategory::Editor,
            Self::CheckForUpdates | Self::EarlyUpdates | Self::RelaunchAgentsOnUpgrade => {
                SettingsCategory::About
            }
            Self::Experiment(_) => SettingsCategory::Experimental,
            Self::LinkOpenDestination
            | Self::LinkOpenGesture
            | Self::PullRequestOpenTarget
            | Self::BrowserSearchEngine
            | Self::BrowserSearchUrl => SettingsCategory::Links,
            Self::ShortcutNewTerminal
            | Self::ShortcutToggleProjects
            | Self::ShortcutRenamePane
            | Self::ShortcutCommandPalette
            | Self::ShortcutNewThread
            | Self::ShortcutChatPermissions
            | Self::ShortcutChatModel
            | Self::ShortcutChatAccount
            | Self::ShortcutDictate
            | Self::ShortcutFilterAttention
            | Self::ShortcutOpenProject
            | Self::ShortcutToggleCheckouts
            | Self::ShortcutRunCommand
            | Self::ShortcutToggleInspector
            | Self::ShortcutToggleAllInspectors
            | Self::ShortcutToggleWorkspace
            | Self::ShortcutAssignSlot1
            | Self::ShortcutAssignSlot2
            | Self::ShortcutAssignSlot3
            | Self::ShortcutAssignSlot4
            | Self::ShortcutAssignSlot5
            | Self::ShortcutAssignSlot6
            | Self::ShortcutAssignSlot7
            | Self::ShortcutAssignSlot8
            | Self::ShortcutAssignSlot9
            | Self::ShortcutOpenSettings
            | Self::ShortcutOpenWorktrees
            | Self::ShortcutOpenCandidates
            | Self::ShortcutNextDecision
            | Self::ShortcutEndChat
            | Self::ShortcutPreviousDecision
            | Self::ShortcutQuickChat
            | Self::ShortcutNewEditor
            | Self::ShortcutToggleTabFocus
            | Self::ShortcutGoBack
            | Self::ShortcutGoForward
            | Self::ShortcutGoToLine
            | Self::ShortcutSearchFiles
            | Self::ShortcutReviewNextPullRequest
            | Self::ShortcutReviewPreviousPullRequest
            | Self::ShortcutMovePaneLeft
            | Self::ShortcutMovePaneRight
            | Self::ShortcutReopenPane
            | Self::ShortcutFocusPane1
            | Self::ShortcutFocusPane2
            | Self::ShortcutFocusPane3
            | Self::ShortcutFocusPane4
            | Self::ShortcutFocusPane5
            | Self::ShortcutFocusPane6
            | Self::ShortcutFocusPane7
            | Self::ShortcutFocusPane8
            | Self::ShortcutFocusPane9
            | Self::ShortcutNewChannel
            | Self::ShortcutClonePane
            | Self::ShortcutCloseFocusedColumn
            | Self::ShortcutSearchProjects
            | Self::ShortcutFindInPane
            | Self::ShortcutPreviousColumn
            | Self::ShortcutNextColumn
            | Self::ShortcutCyclePaneWidth
            | Self::ShortcutFitPanes
            | Self::ShortcutPreviousWorkspace
            | Self::ShortcutNextWorkspace
            | Self::ShortcutReviewToggleViewed
            | Self::ShortcutReviewNextFile
            | Self::ShortcutReviewPreviousFile
            | Self::ShortcutReviewNextUnviewed
            | Self::ShortcutReviewNextChange
            | Self::ShortcutReviewPreviousChange
            | Self::TerminalKeepsShellKeys => SettingsCategory::Keyboard,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsFeedback {
    Saved,
    Pending,
    /// At least one entered value was refused; each is reported under its
    /// own field, from `settings_invalid`.
    Invalid,
    Error(String),
}

/// The shortcut rows exactly as typed.
///
/// A chord list edits as one comma-separated line, and reformatting it from the
/// parsed list on every keystroke would delete a separator the moment the user
/// typed it. The parsed form lives in `AppSettings`; this is only the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShortcutDraft {
    toggle_projects: String,
    rename_pane: String,
    command_palette: String,
    new_native_thread: String,
    chat_permissions: String,
    chat_model: String,
    chat_account: String,
    dictate: String,
    filter_attention: String,
    open_project: String,
    toggle_checkouts: String,
    run_command: String,
    toggle_inspector: String,
    toggle_all_inspectors: String,
    toggle_workspace: String,
    assign_slot_1: String,
    assign_slot_2: String,
    assign_slot_3: String,
    assign_slot_4: String,
    assign_slot_5: String,
    assign_slot_6: String,
    assign_slot_7: String,
    assign_slot_8: String,
    assign_slot_9: String,
    open_settings: String,
    open_worktrees: String,
    open_candidates: String,
    next_decision: String,
    end_chat: String,
    previous_decision: String,
    quick_chat: String,
    new_editor: String,
    toggle_tab_focus: String,
    go_back: String,
    go_forward: String,
    go_to_line: String,
    search_files: String,
    review_next_pull_request: String,
    review_previous_pull_request: String,
    move_pane_left: String,
    move_pane_right: String,
    reopen_pane: String,
    focus_pane_1: String,
    focus_pane_2: String,
    focus_pane_3: String,
    focus_pane_4: String,
    focus_pane_5: String,
    focus_pane_6: String,
    focus_pane_7: String,
    focus_pane_8: String,
    focus_pane_9: String,
    new_terminal: String,
    new_channel: String,
    clone_pane: String,
    close_focused_column: String,
    search_projects: String,
    find_in_pane: String,
    previous_column: String,
    next_column: String,
    cycle_pane_width: String,
    fit_panes: String,
    previous_workspace: String,
    next_workspace: String,
    review_toggle_viewed: String,
    review_next_file: String,
    review_previous_file: String,
    review_next_unviewed: String,
    review_next_change: String,
    review_previous_change: String,
}

impl ShortcutDraft {
    fn from_shortcuts(shortcuts: &KeyboardShortcuts) -> Self {
        Self {
            toggle_projects: settings::format_chords(&shortcuts.toggle_projects),
            rename_pane: settings::format_chords(&shortcuts.rename_pane),
            command_palette: settings::format_chords(&shortcuts.command_palette),
            new_native_thread: settings::format_chords(&shortcuts.new_native_thread),
            chat_permissions: settings::format_chords(&shortcuts.chat_permissions),
            chat_model: settings::format_chords(&shortcuts.chat_model),
            chat_account: settings::format_chords(&shortcuts.chat_account),
            dictate: settings::format_chords(&shortcuts.dictate),
            filter_attention: settings::format_chords(&shortcuts.filter_attention),
            open_project: settings::format_chords(&shortcuts.open_project),
            toggle_checkouts: settings::format_chords(&shortcuts.toggle_checkouts),
            run_command: settings::format_chords(&shortcuts.run_command),
            toggle_inspector: settings::format_chords(&shortcuts.toggle_inspector),
            toggle_all_inspectors: settings::format_chords(&shortcuts.toggle_all_inspectors),
            toggle_workspace: settings::format_chords(&shortcuts.toggle_workspace),
            assign_slot_1: settings::format_chords(&shortcuts.assign_slot_1),
            assign_slot_2: settings::format_chords(&shortcuts.assign_slot_2),
            assign_slot_3: settings::format_chords(&shortcuts.assign_slot_3),
            assign_slot_4: settings::format_chords(&shortcuts.assign_slot_4),
            assign_slot_5: settings::format_chords(&shortcuts.assign_slot_5),
            assign_slot_6: settings::format_chords(&shortcuts.assign_slot_6),
            assign_slot_7: settings::format_chords(&shortcuts.assign_slot_7),
            assign_slot_8: settings::format_chords(&shortcuts.assign_slot_8),
            assign_slot_9: settings::format_chords(&shortcuts.assign_slot_9),
            open_settings: settings::format_chords(&shortcuts.open_settings),
            open_worktrees: settings::format_chords(&shortcuts.open_worktrees),
            open_candidates: settings::format_chords(&shortcuts.open_candidates),
            next_decision: settings::format_chords(&shortcuts.next_decision),
            end_chat: settings::format_chords(&shortcuts.end_chat),
            previous_decision: settings::format_chords(&shortcuts.previous_decision),
            quick_chat: settings::format_chords(&shortcuts.quick_chat),
            new_editor: settings::format_chords(&shortcuts.new_editor),
            toggle_tab_focus: settings::format_chords(&shortcuts.toggle_tab_focus),
            go_back: settings::format_chords(&shortcuts.go_back),
            go_forward: settings::format_chords(&shortcuts.go_forward),
            go_to_line: settings::format_chords(&shortcuts.go_to_line),
            search_files: settings::format_chords(&shortcuts.search_files),
            review_next_pull_request: settings::format_chords(&shortcuts.review_next_pull_request),
            review_previous_pull_request: settings::format_chords(
                &shortcuts.review_previous_pull_request,
            ),
            move_pane_left: settings::format_chords(&shortcuts.move_pane_left),
            move_pane_right: settings::format_chords(&shortcuts.move_pane_right),
            reopen_pane: settings::format_chords(&shortcuts.reopen_pane),
            focus_pane_1: settings::format_chords(&shortcuts.focus_pane_1),
            focus_pane_2: settings::format_chords(&shortcuts.focus_pane_2),
            focus_pane_3: settings::format_chords(&shortcuts.focus_pane_3),
            focus_pane_4: settings::format_chords(&shortcuts.focus_pane_4),
            focus_pane_5: settings::format_chords(&shortcuts.focus_pane_5),
            focus_pane_6: settings::format_chords(&shortcuts.focus_pane_6),
            focus_pane_7: settings::format_chords(&shortcuts.focus_pane_7),
            focus_pane_8: settings::format_chords(&shortcuts.focus_pane_8),
            focus_pane_9: settings::format_chords(&shortcuts.focus_pane_9),
            new_terminal: settings::format_chords(&shortcuts.new_terminal),
            new_channel: settings::format_chords(&shortcuts.new_channel),
            clone_pane: settings::format_chords(&shortcuts.clone_pane),
            close_focused_column: settings::format_chords(&shortcuts.close_focused_column),
            search_projects: settings::format_chords(&shortcuts.search_projects),
            find_in_pane: settings::format_chords(&shortcuts.find_in_pane),
            previous_column: settings::format_chords(&shortcuts.previous_column),
            next_column: settings::format_chords(&shortcuts.next_column),
            cycle_pane_width: settings::format_chords(&shortcuts.cycle_pane_width),
            fit_panes: settings::format_chords(&shortcuts.fit_panes),
            previous_workspace: settings::format_chords(&shortcuts.previous_workspace),
            next_workspace: settings::format_chords(&shortcuts.next_workspace),
            review_toggle_viewed: settings::format_chords(&shortcuts.review_toggle_viewed),
            review_next_file: settings::format_chords(&shortcuts.review_next_file),
            review_previous_file: settings::format_chords(&shortcuts.review_previous_file),
            review_next_unviewed: settings::format_chords(&shortcuts.review_next_unviewed),
            review_next_change: settings::format_chords(&shortcuts.review_next_change),
            review_previous_change: settings::format_chords(&shortcuts.review_previous_change),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDraft {
    pub(crate) notifications: notifications::Preferences,
    pub(crate) app_theme: String,
    pub(crate) ui_scale: String,
    pub(crate) terminal_line_height: String,
    pub(crate) terminal_padding: String,
    pub(crate) terminal_scroll_speed: String,
    pub(crate) terminal_scroll_on_input: bool,
    pub(crate) terminal_clipboard_write: bool,
    pub(crate) terminal_cursor_style: String,
    pub(crate) terminal_theme: String,
    pub(crate) terminal_minimum_contrast: String,
    pub(crate) has_custom_terminal_theme: bool,
    pub(crate) work_stale_after_days: String,
    pub(crate) terminal_font_size: String,
    pub(crate) terminal_font_family: String,
    pub(crate) editor_font_family: String,
    pub(crate) editor_font_size: String,
    pub(crate) interface_font_family: String,
    pub(crate) interface_font_size: String,
    pub(crate) chat_font_family: String,
    pub(crate) chat_font_size: String,
    pub(crate) confirm_multiline_paste: bool,
    pub(crate) browser_search_url: String,
    /// The person writes the search address themselves, which stays so while
    /// what they have written is the address of an engine with a name.
    pub(crate) browser_search_custom: bool,
    pub(crate) terminal_scrollback_mib: String,
    pub(crate) managed_worktree_directory: String,
    pub(crate) notify_merged_worktrees: bool,
    pub(crate) delete_finished_worktrees: bool,
    pub(crate) delete_finished_worktrees_after_hours: u16,
    pub(crate) worktree_sort: String,
    pub(crate) sidebar_worktrees: settings::SidebarWorktrees,
    pub(crate) default_worktree_pane: settings::DefaultPane,
    pub(crate) default_channel_pane: settings::DefaultPane,
    pub(crate) default_column_fraction: String,
    pub(crate) editor_auto_save: bool,
    pub(crate) editor_auto_close: bool,
    pub(crate) editor_wrap_lines: bool,
    pub(crate) editor_wrap_prose: bool,
    pub(crate) diff_hide_unchanged: bool,
    pub(crate) diff_ignore_whitespace: bool,
    pub(crate) editor_syntax_theme: settings::EditorSyntaxTheme,
    /// Whether each routine question is asked, as `AppSettings::asks` reads it.
    pub(crate) confirmations: BTreeMap<settings::Confirmation, bool>,
    /// Whether each provider is in use, as `AppSettings::uses_provider` reads it.
    pub(crate) providers: BTreeMap<agent::Provider, bool>,
    /// Whether each experiment is on, as `AppSettings::experiment` reads it.
    pub(crate) experiments: BTreeMap<settings::Experiment, bool>,
    pub(crate) chat_enter_sends: bool,
    pub(crate) chat_expand_tool_groups: bool,
    pub(crate) chat_content_fraction: String,
    pub(crate) composer_status_bar: settings::ComposerStatusBar,
    pub(crate) dictation_model: String,
    pub(crate) dictation_sends: bool,
    pub(crate) panes_side_by_side: String,
    pub(crate) pane_gap: String,
    pub(crate) pane_corner_radius: String,
    pub(crate) pane_outline_width: String,
    pub(crate) pane_highlight_active: bool,
    pub(crate) show_status_bar: bool,
    pub(crate) account_usage_display: settings::AccountUsageDisplay,
    pub(crate) show_reset_countdown: bool,
    pub(crate) context_usage_display: settings::AccountUsageDisplay,
    pub(crate) show_worktree_changes_icons: bool,
    pub(crate) show_mentioned_pull_requests: bool,
    pub(crate) pull_request_copy_format: settings::PullRequestCopyFormat,
    pub(crate) inspector_open_by_default: bool,
    pub(crate) inspector_show_work: bool,
    pub(crate) inspector_width: String,
    pub(crate) relaunch_agents_on_upgrade: bool,
    pub(crate) resume_sessions_after_reboot: bool,
    pub(crate) credit_cagents_in_commits: bool,
    pub(crate) send_problems_back: bool,
    pub(crate) trust_projects_in_chats: bool,
    pub(crate) check_for_updates: bool,
    pub(crate) early_updates: bool,
    pub(crate) terminal_keeps_shell_keys: bool,
    pub(crate) focus_follows_mouse: bool,
    pub(crate) link_open_destination: LinkOpenDestination,
    pub(crate) link_open_gesture: LinkOpenGesture,
    pub(crate) pull_request_open_target: PullRequestOpenTarget,
    pub(crate) keyboard_shortcuts: ShortcutDraft,
}

/// A search engine Settings offers by name. The settings file holds its
/// address, as it does one the person writes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SearchEngine {
    pub(crate) name: &'static str,
    pub(crate) address: &'static str,
}

impl SearchEngine {
    /// The choice to write the address instead.
    pub(crate) const CUSTOM: &'static str = "Custom";

    pub(crate) const ALL: [Self; 7] = [
        Self::new("DuckDuckGo", "https://duckduckgo.com/?q={query}"),
        Self::new("Google", "https://www.google.com/search?q={query}"),
        Self::new("Bing", "https://www.bing.com/search?q={query}"),
        Self::new("Brave Search", "https://search.brave.com/search?q={query}"),
        Self::new("Ecosia", "https://www.ecosia.org/search?q={query}"),
        Self::new("Kagi", "https://kagi.com/search?q={query}"),
        Self::new(
            "Startpage",
            "https://www.startpage.com/sp/search?query={query}",
        ),
    ];

    const fn new(name: &'static str, address: &'static str) -> Self {
        Self { name, address }
    }

    pub(crate) fn named(name: &str) -> Option<&'static Self> {
        const { &Self::ALL }
            .iter()
            .find(|engine| engine.name == name)
    }

    pub(crate) fn at(address: &str) -> Option<&'static Self> {
        const { &Self::ALL }
            .iter()
            .find(|engine| engine.address == address)
    }
}

impl SettingsDraft {
    /// Keeps the search address open to be written, as `shown` has it, when
    /// the settings are read again and hold the same one.
    pub fn keep_writing_search_address(&mut self, shown: &Self) {
        self.browser_search_custom |=
            shown.browser_search_custom && shown.browser_search_url == self.browser_search_url;
    }

    /// Takes over the text typed for `field` in `typed`, which the settings
    /// do not hold: it waits to be saved, or was refused. A choice is never
    /// either, so it always shows the setting.
    pub fn keep_typed(&mut self, field: SettingsField, typed: &Self) {
        let text = match field {
            SettingsField::UiScale => &typed.ui_scale,
            SettingsField::TerminalLineHeight => &typed.terminal_line_height,
            SettingsField::TerminalPadding => &typed.terminal_padding,
            SettingsField::TerminalScrollSpeed => &typed.terminal_scroll_speed,
            SettingsField::WorkStaleAfterDays => &typed.work_stale_after_days,
            SettingsField::TerminalFontSize => &typed.terminal_font_size,
            SettingsField::TerminalFontFamily => &typed.terminal_font_family,
            SettingsField::BrowserSearchUrl => &typed.browser_search_url,
            SettingsField::EditorFontFamily => &typed.editor_font_family,
            SettingsField::EditorFontSize => &typed.editor_font_size,
            SettingsField::InterfaceFontFamily => &typed.interface_font_family,
            SettingsField::InterfaceFontSize => &typed.interface_font_size,
            SettingsField::ChatFontFamily => &typed.chat_font_family,
            SettingsField::ChatFontSize => &typed.chat_font_size,
            SettingsField::TerminalScrollbackMib => &typed.terminal_scrollback_mib,
            SettingsField::ManagedWorktreeDirectory => &typed.managed_worktree_directory,
            SettingsField::DefaultColumnFraction => &typed.default_column_fraction,
            SettingsField::ChatContentFraction => &typed.chat_content_fraction,
            SettingsField::PanesSideBySide => &typed.panes_side_by_side,
            SettingsField::PaneGap => &typed.pane_gap,
            SettingsField::PaneCornerRadius => &typed.pane_corner_radius,
            SettingsField::PaneOutlineWidth => &typed.pane_outline_width,
            SettingsField::InspectorWidth => &typed.inspector_width,
            field => {
                let Some(chords) = field
                    .shortcut_action()
                    .and_then(|action| typed.shortcut_value(action))
                else {
                    return;
                };
                self.set(field, chords.to_owned());
                return;
            }
        };
        self.set(field, text.clone());
    }

    pub fn shortcut_values(&self) -> Vec<(Command, &str)> {
        self.keyboard_shortcuts.shortcut_values()
    }

    /// Whether `field` can change anything on this computer, with what else is
    /// chosen. The pages and the search leave out a setting that isn't
    /// offered, so a page needs no check of its own. Two kinds are decided
    /// elsewhere: a group missing as a whole, as dictation is without its
    /// helper, and the editor's own, which `ceditor` shares.
    pub fn offers(&self, field: SettingsField) -> bool {
        match field {
            SettingsField::SidebarWorktrees | SettingsField::ShowWorktreeChangesIcons => {
                self.shows_experiment(settings::Experiment::SidebarCheckouts)
            }
            // Only Linux has the browser in cagents.
            SettingsField::LinkOpenDestination | SettingsField::BrowserSearchEngine => {
                cfg!(target_os = "linux")
            }
            SettingsField::BrowserSearchUrl => {
                cfg!(target_os = "linux") && self.browser_search_custom
            }
            SettingsField::PaneHighlightActive => self.pane_outline_width.trim() != "0",
            SettingsField::DeleteFinishedWorktreesAfterHours => self.delete_finished_worktrees,
            // Candidates' own row has its keys.
            SettingsField::ShortcutOpenWorktrees => false,
            // A shortcut the window does not offer either.
            field => SettingsField::SHORTCUTS
                .iter()
                .position(|shortcut| *shortcut == field)
                .is_none_or(|index| {
                    settings::offers_shortcut_action(index, |experiment| {
                        self.experiment(experiment)
                    })
                }),
        }
    }

    /// Whether `experiment` is on in the draft.
    pub(crate) fn experiment(&self, experiment: settings::Experiment) -> bool {
        self.experiments.get(&experiment).copied().unwrap_or(false)
    }

    /// Whether what `experiment` adds shows, which is what its switch says.
    /// The sidebar's worktrees can also be hidden from the sidebar itself.
    pub(crate) fn shows_experiment(&self, experiment: settings::Experiment) -> bool {
        self.experiment(experiment)
            && (experiment != settings::Experiment::SidebarCheckouts
                || self.sidebar_worktrees.shows_checkouts())
    }

    pub fn shortcut_value(&self, action: Command) -> Option<&str> {
        self.shortcut_values()
            .into_iter()
            .find_map(|(candidate, value)| (candidate == action).then_some(value))
    }

    pub fn sidebar_worktrees(&self) -> settings::SidebarWorktrees {
        self.sidebar_worktrees
    }

    pub fn account_usage_display(&self) -> settings::AccountUsageDisplay {
        self.account_usage_display
    }

    pub fn composer_status_bar(&self) -> settings::ComposerStatusBar {
        self.composer_status_bar
    }

    pub fn confirmation(&self, kind: settings::Confirmation) -> Option<bool> {
        self.confirmations.get(&kind).copied()
    }

    pub fn terminal_scrollback_mib(&self) -> &str {
        &self.terminal_scrollback_mib
    }

    pub fn from_settings(settings: &AppSettings) -> Self {
        Self {
            notifications: settings.notifications,
            app_theme: settings.app_theme.key().into(),
            ui_scale: settings.ui_scale.to_string(),
            terminal_line_height: settings.terminal_line_height.to_string(),
            terminal_padding: settings.terminal_padding.to_string(),
            terminal_scroll_speed: settings.terminal_scroll_speed.to_string(),
            terminal_scroll_on_input: settings.terminal_scroll_on_input,
            terminal_clipboard_write: settings.terminal_clipboard_write,
            terminal_cursor_style: match settings.terminal_cursor_style {
                TerminalCursorStyle::Application => "application",
                TerminalCursorStyle::Block => "block",
                TerminalCursorStyle::Beam => "beam",
                TerminalCursorStyle::Underline => "underline",
            }
            .into(),
            terminal_theme: settings.terminal_theme.id().into(),
            terminal_minimum_contrast: settings.terminal_minimum_contrast.key().into(),
            has_custom_terminal_theme: settings.custom_terminal_theme.is_some(),
            work_stale_after_days: settings.work_stale_after_days.to_string(),
            terminal_font_size: settings.terminal_font_size.to_string(),
            terminal_font_family: settings.terminal_font_family.clone(),
            editor_font_family: settings.editor_font_family.clone().unwrap_or_default(),
            editor_font_size: settings
                .editor_font_size
                .map(|size| size.to_string())
                .unwrap_or_default(),
            interface_font_family: settings.interface_font_family.clone(),
            interface_font_size: settings.interface_font_size.to_string(),
            chat_font_family: settings.chat_font_family.clone().unwrap_or_default(),
            chat_font_size: settings
                .chat_font_size
                .map(|size| size.to_string())
                .unwrap_or_default(),
            terminal_scrollback_mib: settings.terminal_scrollback_mib.to_string(),
            managed_worktree_directory: settings.managed_worktree_directory.clone(),
            notify_merged_worktrees: settings.notify_merged_worktrees,
            delete_finished_worktrees: settings.delete_finished_worktrees,
            delete_finished_worktrees_after_hours: settings.delete_finished_worktrees_after_hours,
            worktree_sort: match settings.worktree_sort {
                settings::WorktreeSort::Newest => "newest",
                settings::WorktreeSort::Oldest => "oldest",
                settings::WorktreeSort::Alphabetical => "alphabetical",
            }
            .into(),
            sidebar_worktrees: settings.sidebar_worktrees,
            default_column_fraction: settings.default_column_fraction.to_string(),
            default_worktree_pane: settings.default_worktree_pane,
            default_channel_pane: settings.default_channel_pane,
            editor_auto_save: settings.editor_auto_save,
            editor_auto_close: settings.editor_auto_close,
            editor_wrap_lines: settings.editor_wrap_lines,
            editor_wrap_prose: settings.editor_wrap_prose,
            diff_hide_unchanged: settings.diff_hide_unchanged,
            diff_ignore_whitespace: settings.diff_ignore_whitespace,
            confirmations: settings::Confirmation::ALL
                .into_iter()
                .map(|kind| (kind, settings.asks(kind)))
                .collect(),
            providers: agent::Provider::ALL
                .into_iter()
                .map(|provider| (provider, settings.uses_provider(provider)))
                .collect(),
            experiments: experiments(settings),
            confirm_multiline_paste: settings.confirm_multiline_paste,
            browser_search_url: settings.browser_search_url.clone(),
            browser_search_custom: SearchEngine::at(&settings.browser_search_url).is_none(),
            chat_enter_sends: settings.chat_enter_sends,
            chat_expand_tool_groups: settings.chat_expand_tool_groups,
            chat_content_fraction: settings.chat_content_fraction.to_string(),
            composer_status_bar: settings.composer_status_bar,
            dictation_model: settings.dictation_model.clone().unwrap_or_default(),
            dictation_sends: settings.dictation_sends,
            panes_side_by_side: settings.panes_side_by_side.to_string(),
            pane_gap: settings.pane_gap.to_string(),
            pane_corner_radius: settings.pane_corner_radius.to_string(),
            pane_outline_width: settings.pane_outline_width.to_string(),
            pane_highlight_active: settings.pane_highlight_active,
            show_status_bar: settings.show_status_bar,
            account_usage_display: settings.account_usage_display,
            show_reset_countdown: settings.show_reset_countdown,
            context_usage_display: settings.context_usage_display,
            show_worktree_changes_icons: settings.show_worktree_changes_icons,
            show_mentioned_pull_requests: settings.show_mentioned_pull_requests,
            pull_request_copy_format: settings.pull_request_copy_format,
            inspector_open_by_default: settings.inspector_open_by_default,
            inspector_show_work: settings.inspector_show_work,
            inspector_width: settings.inspector_width.to_string(),
            relaunch_agents_on_upgrade: settings.relaunch_agents_on_upgrade,
            resume_sessions_after_reboot: settings.resume_sessions_after_reboot,
            credit_cagents_in_commits: settings.credit_cagents_in_commits,
            send_problems_back: settings.send_problems_back,
            trust_projects_in_chats: settings.trust_projects_in_chats,
            check_for_updates: settings.check_for_updates,
            early_updates: settings.early_updates,
            terminal_keeps_shell_keys: settings.terminal_keeps_shell_keys,
            editor_syntax_theme: settings.editor_syntax_theme,
            focus_follows_mouse: settings.focus_follows_mouse,
            link_open_destination: settings.link_open_destination,
            link_open_gesture: settings.link_open_gesture,
            pull_request_open_target: settings.pull_request_open_target,
            keyboard_shortcuts: ShortcutDraft::from_shortcuts(
                &settings.keyboard_shortcuts.as_listed(),
            ),
        }
    }

    pub fn set(&mut self, field: SettingsField, value: String) {
        match field {
            SettingsField::Notifications(field) => self.notifications.set(field, value == "true"),
            SettingsField::AppTheme => self.app_theme = value,
            SettingsField::UiScale => self.ui_scale = value,
            SettingsField::TerminalLineHeight => self.terminal_line_height = value,
            SettingsField::TerminalPadding => self.terminal_padding = value,
            SettingsField::TerminalScrollSpeed => self.terminal_scroll_speed = value,
            SettingsField::TerminalScrollOnInput => {
                self.terminal_scroll_on_input = value == "true";
            }
            SettingsField::TerminalClipboardWrite => {
                self.terminal_clipboard_write = value == "true";
            }
            SettingsField::TerminalTheme => self.terminal_theme = value,
            SettingsField::TerminalMinimumContrast => self.terminal_minimum_contrast = value,
            SettingsField::TerminalCursorStyle => self.terminal_cursor_style = value,
            SettingsField::WorkStaleAfterDays => self.work_stale_after_days = value,
            SettingsField::TerminalFontSize => self.terminal_font_size = value,
            SettingsField::TerminalFontFamily => self.terminal_font_family = value,
            SettingsField::ConfirmMultilinePaste => self.confirm_multiline_paste = value == "true",
            SettingsField::BrowserSearchEngine => match SearchEngine::named(&value) {
                Some(engine) => {
                    self.browser_search_url = engine.address.to_owned();
                    self.browser_search_custom = false;
                }
                None => self.browser_search_custom = true,
            },
            SettingsField::BrowserSearchUrl => {
                self.browser_search_custom |= SearchEngine::at(&value).is_none();
                self.browser_search_url = value;
            }
            SettingsField::EditorFontFamily => self.editor_font_family = value,
            SettingsField::EditorFontSize => self.editor_font_size = value,
            SettingsField::InterfaceFontFamily => self.interface_font_family = value,
            SettingsField::InterfaceFontSize => self.interface_font_size = value,
            SettingsField::ChatFontFamily => self.chat_font_family = value,
            SettingsField::ChatFontSize => self.chat_font_size = value,
            SettingsField::TerminalScrollbackMib => self.terminal_scrollback_mib = value,
            SettingsField::ManagedWorktreeDirectory => self.managed_worktree_directory = value,
            SettingsField::NotifyMergedWorktrees => self.notify_merged_worktrees = value == "true",
            SettingsField::DeleteFinishedWorktrees => {
                self.delete_finished_worktrees = value == "true"
            }
            SettingsField::DeleteFinishedWorktreesAfterHours => {
                if let Ok(hours) = value.trim().parse::<u16>() {
                    self.delete_finished_worktrees_after_hours = hours;
                }
            }
            SettingsField::WorktreeSort => self.worktree_sort = value,
            SettingsField::SidebarWorktrees => {
                if let Some(mode) = settings::SidebarWorktrees::from_key(&value) {
                    self.sidebar_worktrees = mode;
                }
            }
            SettingsField::DefaultWorktreePane => {
                if let Some(pane) = settings::DefaultPane::from_key(&value) {
                    self.default_worktree_pane = pane;
                }
            }
            SettingsField::DefaultChannelPane => {
                if let Some(pane) = settings::DefaultPane::from_key(&value) {
                    self.default_channel_pane = pane;
                }
            }
            SettingsField::DefaultColumnFraction => self.default_column_fraction = value,
            SettingsField::EditorAutoSave => self.editor_auto_save = value == "true",
            SettingsField::EditorAutoClose => self.editor_auto_close = value == "true",
            SettingsField::EditorWrapLines => self.editor_wrap_lines = value == "true",
            SettingsField::EditorWrapProse => self.editor_wrap_prose = value == "true",
            SettingsField::DiffHideUnchanged => self.diff_hide_unchanged = value == "true",
            SettingsField::DiffIgnoreWhitespace => self.diff_ignore_whitespace = value == "true",
            SettingsField::Confirm(kind) => {
                self.confirmations.insert(kind, value == "true");
            }
            SettingsField::UseProvider(provider) => {
                self.providers.insert(provider, value == "true");
            }
            SettingsField::Experiment(experiment) => {
                self.experiments.insert(experiment, value == "true");
            }
            SettingsField::ChatEnterSends => self.chat_enter_sends = value == "true",
            SettingsField::ChatExpandToolGroups => self.chat_expand_tool_groups = value == "true",
            SettingsField::ChatContentFraction => self.chat_content_fraction = value,
            SettingsField::ComposerStatusBar(item) => {
                self.composer_status_bar.set(item, value == "true");
            }
            SettingsField::ResetComposerStatusBar => {
                self.composer_status_bar = settings::ComposerStatusBar::default();
            }
            SettingsField::DictationModel => self.dictation_model = value,
            SettingsField::DictationSends => self.dictation_sends = value == "true",
            SettingsField::PanesSideBySide => self.panes_side_by_side = value,
            SettingsField::PaneGap => self.pane_gap = value,
            SettingsField::PaneCornerRadius => self.pane_corner_radius = value,
            SettingsField::PaneOutlineWidth => self.pane_outline_width = value,
            SettingsField::PaneHighlightActive => self.pane_highlight_active = value == "true",
            SettingsField::ShowStatusBar => self.show_status_bar = value == "true",
            SettingsField::AccountUsageDisplay => {
                if let Some(display) = settings::AccountUsageDisplay::from_key(&value) {
                    self.account_usage_display = display;
                }
            }
            SettingsField::ShowResetCountdown => self.show_reset_countdown = value == "true",
            SettingsField::ContextUsageDisplay => {
                if let Some(display) = settings::AccountUsageDisplay::from_key(&value) {
                    self.context_usage_display = display;
                }
            }
            SettingsField::ShowWorktreeChangesIcons => {
                self.show_worktree_changes_icons = value == "true"
            }
            SettingsField::ShowMentionedPullRequests => {
                self.show_mentioned_pull_requests = value == "true"
            }
            SettingsField::PullRequestCopyFormat => {
                if let Some(format) = settings::PullRequestCopyFormat::from_key(&value) {
                    self.pull_request_copy_format = format;
                }
            }
            SettingsField::InspectorOpenByDefault => {
                self.inspector_open_by_default = value == "true"
            }
            SettingsField::InspectorShowWork => self.inspector_show_work = value == "true",
            SettingsField::InspectorWidth => self.inspector_width = value,
            SettingsField::RelaunchAgentsOnUpgrade => {
                self.relaunch_agents_on_upgrade = value == "true"
            }
            SettingsField::ResumeSessionsAfterReboot => {
                self.resume_sessions_after_reboot = value == "true"
            }
            SettingsField::SendProblemsBack => self.send_problems_back = value == "true",
            SettingsField::TrustProjectsInChats => self.trust_projects_in_chats = value == "true",
            SettingsField::CreditCagentsInCommits => {
                self.credit_cagents_in_commits = value == "true"
            }
            SettingsField::CheckForUpdates => self.check_for_updates = value == "true",
            SettingsField::EarlyUpdates => self.early_updates = value == "true",
            SettingsField::TerminalKeepsShellKeys => {
                self.terminal_keeps_shell_keys = value == "true"
            }
            SettingsField::EditorSyntaxTheme => {
                if let Some(theme) = settings::EditorSyntaxTheme::from_key(&value) {
                    self.editor_syntax_theme = theme;
                }
            }
            SettingsField::FocusFollowsMouse => self.focus_follows_mouse = value == "true",
            SettingsField::LinkOpenDestination => {
                self.link_open_destination = if value == LinkOpenDestination::SystemDefault.as_str()
                {
                    LinkOpenDestination::SystemDefault
                } else {
                    LinkOpenDestination::IntegratedBrowser
                };
            }
            SettingsField::LinkOpenGesture => {
                self.link_open_gesture = if value == LinkOpenGesture::ControlShiftClick.as_str() {
                    LinkOpenGesture::ControlShiftClick
                } else {
                    LinkOpenGesture::ControlClick
                };
            }
            SettingsField::ShortcutNewTerminal => self.keyboard_shortcuts.new_terminal = value,
            SettingsField::ShortcutToggleProjects => {
                self.keyboard_shortcuts.toggle_projects = value
            }
            SettingsField::ShortcutRenamePane => self.keyboard_shortcuts.rename_pane = value,
            SettingsField::ShortcutCommandPalette => {
                self.keyboard_shortcuts.command_palette = value
            }
            SettingsField::ShortcutNewThread => self.keyboard_shortcuts.new_native_thread = value,
            SettingsField::ShortcutChatPermissions => {
                self.keyboard_shortcuts.chat_permissions = value
            }
            SettingsField::ShortcutChatModel => self.keyboard_shortcuts.chat_model = value,
            SettingsField::ShortcutChatAccount => self.keyboard_shortcuts.chat_account = value,
            SettingsField::ShortcutDictate => self.keyboard_shortcuts.dictate = value,
            SettingsField::ShortcutFilterAttention => {
                self.keyboard_shortcuts.filter_attention = value
            }
            SettingsField::ShortcutOpenProject => self.keyboard_shortcuts.open_project = value,
            SettingsField::ShortcutToggleCheckouts => {
                self.keyboard_shortcuts.toggle_checkouts = value
            }
            SettingsField::ShortcutRunCommand => self.keyboard_shortcuts.run_command = value,
            SettingsField::ShortcutToggleInspector => {
                self.keyboard_shortcuts.toggle_inspector = value
            }
            SettingsField::ShortcutToggleAllInspectors => {
                self.keyboard_shortcuts.toggle_all_inspectors = value
            }
            SettingsField::ShortcutToggleWorkspace => {
                self.keyboard_shortcuts.toggle_workspace = value
            }
            SettingsField::ShortcutAssignSlot1 => self.keyboard_shortcuts.assign_slot_1 = value,
            SettingsField::ShortcutAssignSlot2 => self.keyboard_shortcuts.assign_slot_2 = value,
            SettingsField::ShortcutAssignSlot3 => self.keyboard_shortcuts.assign_slot_3 = value,
            SettingsField::ShortcutAssignSlot4 => self.keyboard_shortcuts.assign_slot_4 = value,
            SettingsField::ShortcutAssignSlot5 => self.keyboard_shortcuts.assign_slot_5 = value,
            SettingsField::ShortcutAssignSlot6 => self.keyboard_shortcuts.assign_slot_6 = value,
            SettingsField::ShortcutAssignSlot7 => self.keyboard_shortcuts.assign_slot_7 = value,
            SettingsField::ShortcutAssignSlot8 => self.keyboard_shortcuts.assign_slot_8 = value,
            SettingsField::ShortcutAssignSlot9 => self.keyboard_shortcuts.assign_slot_9 = value,
            SettingsField::ShortcutOpenSettings => self.keyboard_shortcuts.open_settings = value,
            SettingsField::ShortcutOpenWorktrees => self.keyboard_shortcuts.open_worktrees = value,
            SettingsField::ShortcutOpenCandidates => {
                self.keyboard_shortcuts.open_candidates = value
            }
            SettingsField::ShortcutNextDecision => self.keyboard_shortcuts.next_decision = value,
            SettingsField::ShortcutEndChat => self.keyboard_shortcuts.end_chat = value,
            SettingsField::ShortcutPreviousDecision => {
                self.keyboard_shortcuts.previous_decision = value
            }
            SettingsField::ShortcutQuickChat => self.keyboard_shortcuts.quick_chat = value,
            SettingsField::ShortcutNewEditor => self.keyboard_shortcuts.new_editor = value,
            SettingsField::ShortcutToggleTabFocus => {
                self.keyboard_shortcuts.toggle_tab_focus = value;
            }
            SettingsField::ShortcutGoBack => self.keyboard_shortcuts.go_back = value,
            SettingsField::ShortcutGoForward => self.keyboard_shortcuts.go_forward = value,
            SettingsField::ShortcutGoToLine => self.keyboard_shortcuts.go_to_line = value,
            SettingsField::ShortcutSearchFiles => self.keyboard_shortcuts.search_files = value,
            SettingsField::ShortcutReviewNextPullRequest => {
                self.keyboard_shortcuts.review_next_pull_request = value
            }
            SettingsField::ShortcutReviewPreviousPullRequest => {
                self.keyboard_shortcuts.review_previous_pull_request = value
            }
            SettingsField::ShortcutMovePaneLeft => self.keyboard_shortcuts.move_pane_left = value,
            SettingsField::ShortcutMovePaneRight => self.keyboard_shortcuts.move_pane_right = value,
            SettingsField::ShortcutReopenPane => self.keyboard_shortcuts.reopen_pane = value,
            SettingsField::ShortcutFocusPane1 => self.keyboard_shortcuts.focus_pane_1 = value,
            SettingsField::ShortcutFocusPane2 => self.keyboard_shortcuts.focus_pane_2 = value,
            SettingsField::ShortcutFocusPane3 => self.keyboard_shortcuts.focus_pane_3 = value,
            SettingsField::ShortcutFocusPane4 => self.keyboard_shortcuts.focus_pane_4 = value,
            SettingsField::ShortcutFocusPane5 => self.keyboard_shortcuts.focus_pane_5 = value,
            SettingsField::ShortcutFocusPane6 => self.keyboard_shortcuts.focus_pane_6 = value,
            SettingsField::ShortcutFocusPane7 => self.keyboard_shortcuts.focus_pane_7 = value,
            SettingsField::ShortcutFocusPane8 => self.keyboard_shortcuts.focus_pane_8 = value,
            SettingsField::ShortcutFocusPane9 => self.keyboard_shortcuts.focus_pane_9 = value,
            SettingsField::ShortcutNewChannel => self.keyboard_shortcuts.new_channel = value,
            SettingsField::ShortcutClonePane => self.keyboard_shortcuts.clone_pane = value,
            SettingsField::ShortcutCloseFocusedColumn => {
                self.keyboard_shortcuts.close_focused_column = value;
            }
            SettingsField::ShortcutFindInPane => {
                self.keyboard_shortcuts.find_in_pane = value;
            }
            SettingsField::ShortcutSearchProjects => {
                self.keyboard_shortcuts.search_projects = value;
            }
            SettingsField::ShortcutPreviousColumn => {
                self.keyboard_shortcuts.previous_column = value;
            }
            SettingsField::ShortcutNextColumn => self.keyboard_shortcuts.next_column = value,
            SettingsField::ShortcutCyclePaneWidth => {
                self.keyboard_shortcuts.cycle_pane_width = value;
            }
            SettingsField::ShortcutFitPanes => self.keyboard_shortcuts.fit_panes = value,
            SettingsField::ShortcutPreviousWorkspace => {
                self.keyboard_shortcuts.previous_workspace = value;
            }
            SettingsField::ShortcutNextWorkspace => {
                self.keyboard_shortcuts.next_workspace = value;
            }
            SettingsField::PullRequestOpenTarget => {
                self.pull_request_open_target = if value == PullRequestOpenTarget::Link.as_str() {
                    PullRequestOpenTarget::Link
                } else {
                    PullRequestOpenTarget::Review
                };
            }
            SettingsField::ShortcutReviewToggleViewed => {
                self.keyboard_shortcuts.review_toggle_viewed = value;
            }
            SettingsField::ShortcutReviewNextFile => {
                self.keyboard_shortcuts.review_next_file = value;
            }
            SettingsField::ShortcutReviewPreviousFile => {
                self.keyboard_shortcuts.review_previous_file = value;
            }
            SettingsField::ShortcutReviewNextUnviewed => {
                self.keyboard_shortcuts.review_next_unviewed = value;
            }
            SettingsField::ShortcutReviewNextChange => {
                self.keyboard_shortcuts.review_next_change = value;
            }
            SettingsField::ShortcutReviewPreviousChange => {
                self.keyboard_shortcuts.review_previous_change = value;
            }
        }
    }
}

fn experiments(settings: &AppSettings) -> BTreeMap<settings::Experiment, bool> {
    settings::Experiment::ALL
        .iter()
        .map(|&experiment| (experiment, settings.experiment(experiment)))
        .collect()
}

// A return value its caller consumes at once, so boxing would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsDecision {
    Invalid(String),
    Unchanged,
    Persist(AppSettings),
}

pub fn settings_update(
    current: &AppSettings,
    field: SettingsField,
    raw_value: &str,
) -> SettingsDecision {
    let value = raw_value.trim();
    let mut next = current.clone();
    let parsed = match field {
        SettingsField::ShortcutToggleProjects => {
            next.keyboard_shortcuts.toggle_projects = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutRenamePane => {
            next.keyboard_shortcuts.rename_pane = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutCommandPalette => {
            next.keyboard_shortcuts.command_palette = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutChatAccount => {
            next.keyboard_shortcuts.chat_account = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutDictate => {
            next.keyboard_shortcuts.dictate = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFilterAttention => {
            next.keyboard_shortcuts.filter_attention = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutOpenProject => {
            next.keyboard_shortcuts.open_project = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutToggleCheckouts => {
            next.keyboard_shortcuts.toggle_checkouts = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutRunCommand => {
            next.keyboard_shortcuts.run_command = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutChatModel => {
            next.keyboard_shortcuts.chat_model = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutChatPermissions => {
            next.keyboard_shortcuts.chat_permissions = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutNewThread => {
            next.keyboard_shortcuts.new_native_thread = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutToggleInspector => {
            next.keyboard_shortcuts.toggle_inspector = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutToggleAllInspectors => {
            next.keyboard_shortcuts.toggle_all_inspectors = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutToggleWorkspace => {
            next.keyboard_shortcuts.toggle_workspace = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot1 => {
            next.keyboard_shortcuts.assign_slot_1 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot2 => {
            next.keyboard_shortcuts.assign_slot_2 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot3 => {
            next.keyboard_shortcuts.assign_slot_3 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot4 => {
            next.keyboard_shortcuts.assign_slot_4 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot5 => {
            next.keyboard_shortcuts.assign_slot_5 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot6 => {
            next.keyboard_shortcuts.assign_slot_6 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot7 => {
            next.keyboard_shortcuts.assign_slot_7 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot8 => {
            next.keyboard_shortcuts.assign_slot_8 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutAssignSlot9 => {
            next.keyboard_shortcuts.assign_slot_9 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutOpenSettings => {
            next.keyboard_shortcuts.open_settings = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutOpenWorktrees => {
            next.keyboard_shortcuts.open_worktrees = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutOpenCandidates => {
            next.keyboard_shortcuts
                .set_listed(shortcut_index(field), settings::parse_chords(value));
            Ok(())
        }
        SettingsField::ShortcutNextDecision => {
            next.keyboard_shortcuts.next_decision = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutEndChat => {
            next.keyboard_shortcuts.end_chat = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutPreviousDecision => {
            next.keyboard_shortcuts.previous_decision = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutQuickChat => {
            next.keyboard_shortcuts.quick_chat = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutNewEditor => {
            next.keyboard_shortcuts.new_editor = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutToggleTabFocus => {
            next.keyboard_shortcuts.toggle_tab_focus = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutGoBack => {
            next.keyboard_shortcuts.go_back = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutGoForward => {
            next.keyboard_shortcuts.go_forward = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutGoToLine => {
            next.keyboard_shortcuts.go_to_line = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutSearchFiles => {
            next.keyboard_shortcuts.search_files = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewNextPullRequest => {
            next.keyboard_shortcuts.review_next_pull_request = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewPreviousPullRequest => {
            next.keyboard_shortcuts.review_previous_pull_request = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutMovePaneLeft => {
            next.keyboard_shortcuts.move_pane_left = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutMovePaneRight => {
            next.keyboard_shortcuts.move_pane_right = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReopenPane => {
            next.keyboard_shortcuts.reopen_pane = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane1 => {
            next.keyboard_shortcuts.focus_pane_1 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane2 => {
            next.keyboard_shortcuts.focus_pane_2 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane3 => {
            next.keyboard_shortcuts.focus_pane_3 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane4 => {
            next.keyboard_shortcuts.focus_pane_4 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane5 => {
            next.keyboard_shortcuts.focus_pane_5 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane6 => {
            next.keyboard_shortcuts.focus_pane_6 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane7 => {
            next.keyboard_shortcuts.focus_pane_7 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane8 => {
            next.keyboard_shortcuts.focus_pane_8 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFocusPane9 => {
            next.keyboard_shortcuts.focus_pane_9 = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::Notifications(field) => value
            .parse::<bool>()
            .map(|enabled| next.notifications.set(field, enabled))
            .map_err(|_| "Choose whether this notification is enabled.".to_owned()),
        SettingsField::FocusFollowsMouse => value
            .parse::<bool>()
            .map(|enabled| next.focus_follows_mouse = enabled)
            .map_err(|_| "Choose whether hovering activates panes.".to_owned()),
        SettingsField::Confirm(kind) => value
            .parse::<bool>()
            .map(|ask| next.set_asks(kind, ask))
            .map_err(|_| "Choose whether to ask first.".to_owned()),
        SettingsField::UseProvider(provider) => value
            .parse::<bool>()
            .map(|used| next.set_uses_provider(provider, used))
            .map_err(|_| "Choose whether this agent is used.".to_owned()),
        SettingsField::Experiment(experiment) => value
            .parse::<bool>()
            .map(|enabled| next.set_experiment(experiment, enabled))
            .map_err(|_| "Choose whether this experiment is on.".to_owned()),
        SettingsField::TerminalScrollOnInput => value
            .parse::<bool>()
            .map(|value| next.terminal_scroll_on_input = value)
            .map_err(|_| "Choose whether typing returns to the prompt.".to_owned()),
        SettingsField::TerminalClipboardWrite => value
            .parse::<bool>()
            .map(|value| next.terminal_clipboard_write = value)
            .map_err(|_| "Choose whether programs may copy to the clipboard.".to_owned()),
        SettingsField::ConfirmMultilinePaste => value
            .parse::<bool>()
            .map(|value| next.confirm_multiline_paste = value)
            .map_err(|_| "Choose whether multiline pastes require confirmation.".to_owned()),
        SettingsField::BrowserSearchEngine => match SearchEngine::named(value) {
            Some(engine) => {
                next.browser_search_url = engine.address.to_owned();
                Ok(())
            }
            // The address in use is where writing one starts.
            None if value == SearchEngine::CUSTOM => Ok(()),
            None => Err("Choose a search engine.".to_owned()),
        },
        SettingsField::BrowserSearchUrl => {
            next.browser_search_url = value.to_owned();
            Ok(())
        }
        SettingsField::ChatExpandToolGroups => value
            .parse::<bool>()
            .map(|enabled| next.chat_expand_tool_groups = enabled)
            .map_err(|_| "Choose whether tool groups start expanded.".to_owned()),
        SettingsField::ChatContentFraction => value
            .parse::<f32>()
            .map(|fraction| next.chat_content_fraction = fraction)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::ComposerStatusBar(item) => value
            .parse::<bool>()
            .map(|shown| next.composer_status_bar.set(item, shown))
            .map_err(|_| "Choose whether this item appears in the composer status bar.".to_owned()),
        SettingsField::ResetComposerStatusBar => {
            next.composer_status_bar = settings::ComposerStatusBar::default();
            Ok(())
        }
        // The stepper writes a decimal; anything but a whole count is refused.
        SettingsField::PanesSideBySide => {
            whole_number(field, value).map(|count| next.panes_side_by_side = count)
        }
        SettingsField::PaneGap => whole_pixels(field, value).map(|gap| next.pane_gap = gap),
        SettingsField::PaneCornerRadius => {
            whole_pixels(field, value).map(|radius| next.pane_corner_radius = radius)
        }
        SettingsField::PaneOutlineWidth => {
            whole_pixels(field, value).map(|width| next.pane_outline_width = width)
        }
        SettingsField::PaneHighlightActive => value
            .parse::<bool>()
            .map(|enabled| next.pane_highlight_active = enabled)
            .map_err(|_| "Choose whether the active pane stands out.".to_owned()),
        SettingsField::ChatEnterSends => value
            .parse::<bool>()
            .map(|enabled| next.chat_enter_sends = enabled)
            .map_err(|_| "Choose which key sends a chat message.".to_owned()),
        SettingsField::DictationModel => cagents_dictate::catalog::find(value)
            .map(|model| {
                next.dictation_model =
                    (model.id != cagents_dictate::catalog::DEFAULT).then(|| model.id.to_owned());
            })
            .ok_or_else(|| "Choose one of the speech models.".to_owned()),
        SettingsField::DictationSends => value
            .parse::<bool>()
            .map(|enabled| next.dictation_sends = enabled)
            .map_err(|_| "Choose whether dictation sends the message.".to_owned()),
        SettingsField::ShowStatusBar => value
            .parse::<bool>()
            .map(|enabled| next.show_status_bar = enabled)
            .map_err(|_| "Choose whether the status bar is shown.".to_owned()),
        SettingsField::AccountUsageDisplay => settings::AccountUsageDisplay::from_key(value)
            .map(|display| next.account_usage_display = display)
            .ok_or_else(|| "Choose Left or Used.".to_owned()),
        SettingsField::ShowResetCountdown => value
            .parse::<bool>()
            .map(|enabled| next.show_reset_countdown = enabled)
            .map_err(|_| "Choose whether accounts show when they reset.".to_owned()),
        SettingsField::ContextUsageDisplay => settings::AccountUsageDisplay::from_key(value)
            .map(|display| next.context_usage_display = display)
            .ok_or_else(|| "Choose Left or Used.".to_owned()),
        SettingsField::ShowWorktreeChangesIcons => value
            .parse::<bool>()
            .map(|enabled| next.show_worktree_changes_icons = enabled)
            .map_err(|_| "Choose whether worktree changes icons are shown.".to_owned()),
        SettingsField::ShowMentionedPullRequests => value
            .parse::<bool>()
            .map(|enabled| next.show_mentioned_pull_requests = enabled)
            .map_err(|_| "Choose whether mentioned pull requests are listed.".to_owned()),
        SettingsField::PullRequestCopyFormat => settings::PullRequestCopyFormat::from_key(value)
            .map(|format| next.pull_request_copy_format = format)
            .ok_or_else(|| "Choose numbers, links or Markdown links.".to_owned()),
        SettingsField::InspectorOpenByDefault => value
            .parse::<bool>()
            .map(|enabled| next.inspector_open_by_default = enabled)
            .map_err(|_| "Choose whether inspectors open with each pane.".to_owned()),
        SettingsField::InspectorShowWork => value
            .parse::<bool>()
            .map(|enabled| next.inspector_show_work = enabled)
            .map_err(|_| "Choose whether the inspector lists work.".to_owned()),
        SettingsField::InspectorWidth => value
            .parse::<f32>()
            .map(|width| {
                let before = next.inspector_width;
                next.inspector_width =
                    width.clamp(design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_MAX_WIDTH);
                // Lowered here, it also narrows an inspector dragged wider in
                // a narrower pane.
                if next.inspector_width < before {
                    next.inspector_fit = next.inspector_fit.at_most(next.inspector_width);
                }
            })
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::NotifyMergedWorktrees => value
            .parse::<bool>()
            .map(|enabled| next.notify_merged_worktrees = enabled)
            .map_err(|_| "Choose whether to be notified about merged worktrees.".to_owned()),
        SettingsField::DeleteFinishedWorktrees => value
            .parse::<bool>()
            .map(|enabled| next.delete_finished_worktrees = enabled)
            .map_err(|_| "Choose whether finished worktrees are deleted.".to_owned()),
        SettingsField::DeleteFinishedWorktreesAfterHours => value
            .trim()
            .parse::<u16>()
            .map(|hours| next.delete_finished_worktrees_after_hours = hours)
            .map_err(|_| format!("{} must be a number of hours.", field.label())),
        SettingsField::RelaunchAgentsOnUpgrade => value
            .parse::<bool>()
            .map(|enabled| next.relaunch_agents_on_upgrade = enabled)
            .map_err(|_| "Choose whether upgrades relaunch unresumable agents.".to_owned()),
        SettingsField::ResumeSessionsAfterReboot => value
            .parse::<bool>()
            .map(|enabled| next.resume_sessions_after_reboot = enabled)
            .map_err(|_| {
                "Choose whether chats and agents reopen when this computer starts.".to_owned()
            }),
        SettingsField::TrustProjectsInChats => value
            .parse::<bool>()
            .map(|enabled| next.trust_projects_in_chats = enabled)
            .map_err(|_| "Choose whether chats trust your projects.".to_owned()),
        SettingsField::SendProblemsBack => value
            .parse::<bool>()
            .map(|enabled| next.send_problems_back = enabled)
            .map_err(|_| "Choose whether problems go back to the agent.".to_owned()),
        SettingsField::CreditCagentsInCommits => value
            .parse::<bool>()
            .map(|enabled| next.credit_cagents_in_commits = enabled)
            .map_err(|_| "Choose whether agents' commits credit cagents.".to_owned()),
        SettingsField::CheckForUpdates => value
            .parse::<bool>()
            .map(|enabled| next.check_for_updates = enabled)
            .map_err(|_| "Choose whether to check for updates automatically.".to_owned()),
        SettingsField::EarlyUpdates => value
            .parse::<bool>()
            .map(|enabled| next.early_updates = enabled)
            .map_err(|_| "Choose whether to get nightly versions.".to_owned()),
        SettingsField::TerminalKeepsShellKeys => value
            .parse::<bool>()
            .map(|keeps| next.terminal_keeps_shell_keys = keeps)
            .map_err(|_| "Choose whether terminals keep these keys.".to_owned()),
        SettingsField::SidebarWorktrees => settings::SidebarWorktrees::from_key(value)
            .map(|mode| next.set_sidebar_worktrees(mode))
            .ok_or_else(|| "Choose Grouped, Expanded, or Hidden.".to_owned()),
        SettingsField::WorktreeSort => match value {
            "newest" => {
                next.worktree_sort = settings::WorktreeSort::Newest;
                Ok(())
            }
            "oldest" => {
                next.worktree_sort = settings::WorktreeSort::Oldest;
                Ok(())
            }
            "alphabetical" => {
                next.worktree_sort = settings::WorktreeSort::Alphabetical;
                Ok(())
            }
            _ => Err("Choose Newest, Oldest, or Alphabetical.".into()),
        },
        SettingsField::DefaultWorktreePane => settings::DefaultPane::from_key(value)
            .map(|pane| next.default_worktree_pane = pane)
            .ok_or_else(|| "Choose Chat or Terminal.".to_owned()),
        SettingsField::DefaultChannelPane => settings::DefaultPane::from_key(value)
            .map(|pane| next.default_channel_pane = pane)
            .ok_or_else(|| "Choose Chat or Terminal.".to_owned()),
        SettingsField::EditorAutoSave => value
            .parse::<bool>()
            .map(|enabled| next.editor_auto_save = enabled)
            .map_err(|_| "Choose whether editor auto-save is enabled.".to_owned()),
        SettingsField::EditorAutoClose => value
            .parse::<bool>()
            .map(|enabled| next.editor_auto_close = enabled)
            .map_err(|_| "Choose whether brackets and quotes are closed.".to_owned()),
        SettingsField::EditorSyntaxTheme => settings::EditorSyntaxTheme::from_key(value)
            .map(|theme| next.editor_syntax_theme = theme)
            .ok_or_else(|| "Choose one of the listed syntax themes.".to_owned()),
        SettingsField::EditorWrapLines => value
            .parse::<bool>()
            .map(|enabled| next.editor_wrap_lines = enabled)
            .map_err(|_| "Choose whether long editor lines wrap.".to_owned()),
        SettingsField::EditorWrapProse => value
            .parse::<bool>()
            .map(|enabled| next.editor_wrap_prose = enabled)
            .map_err(|_| "Choose whether Markdown and text files wrap.".to_owned()),
        SettingsField::EditorFontFamily => {
            next.editor_font_family = (!value.trim().is_empty()).then(|| value.trim().to_owned());
            Ok(())
        }
        SettingsField::EditorFontSize => {
            if value.trim().is_empty() {
                next.editor_font_size = None;
                Ok(())
            } else {
                value.parse::<f32>().map(|size| next.editor_font_size = Some(size)).map_err(|_| "Enter an editor font size from 8 to 40, or leave it blank to follow the terminal.".to_owned())
            }
        }
        SettingsField::InterfaceFontFamily => {
            next.interface_font_family = value.trim().to_owned();
            Ok(())
        }
        SettingsField::InterfaceFontSize => value
            .parse::<f32>()
            .map(|size| next.interface_font_size = size)
            .map_err(|_| "Enter an interface font size from 10 to 16.".to_owned()),
        SettingsField::ChatFontFamily => {
            next.chat_font_family = (!value.trim().is_empty()).then(|| value.trim().to_owned());
            Ok(())
        }
        SettingsField::ChatFontSize => {
            if value.trim().is_empty() {
                next.chat_font_size = None;
                Ok(())
            } else {
                value
                    .parse::<f32>()
                    .map(|size| next.chat_font_size = Some(size))
                    .map_err(|_| {
                        "Enter a chat font size from 8 to 40, or leave it blank to follow the interface."
                            .to_owned()
                    })
            }
        }
        SettingsField::DiffHideUnchanged => value
            .parse::<bool>()
            .map(|enabled| next.diff_hide_unchanged = enabled)
            .map_err(|_| "Choose whether unchanged diff lines are folded.".to_owned()),
        SettingsField::DiffIgnoreWhitespace => value
            .parse::<bool>()
            .map(|enabled| next.diff_ignore_whitespace = enabled)
            .map_err(|_| "Choose whether diffs ignore whitespace.".to_owned()),
        SettingsField::AppTheme => AppTheme::from_key(value)
            .map(|theme| next.app_theme = theme)
            .ok_or_else(|| "Choose one of the listed app themes.".to_owned()),
        SettingsField::TerminalCursorStyle => match value {
            "application" => {
                next.terminal_cursor_style = TerminalCursorStyle::Application;
                Ok(())
            }
            "block" => {
                next.terminal_cursor_style = TerminalCursorStyle::Block;
                Ok(())
            }
            "beam" => {
                next.terminal_cursor_style = TerminalCursorStyle::Beam;
                Ok(())
            }
            "underline" => {
                next.terminal_cursor_style = TerminalCursorStyle::Underline;
                Ok(())
            }
            _ => Err("Choose an application, block, beam, or underline cursor.".into()),
        },
        SettingsField::TerminalTheme => {
            let theme = if value == "custom" {
                next.custom_terminal_theme
                    .map(terminal::TerminalTheme::Custom)
            } else {
                terminal::TerminalTheme::PRESETS
                    .iter()
                    .find(|(_, _, id)| *id == value)
                    .map(|(theme, _, _)| *theme)
            };
            match theme {
                Some(theme) => {
                    next.terminal_theme = theme;
                    Ok(())
                }
                None => Err(
                    "Choose one of the listed color themes, or define a custom theme in settings.toml."
                        .into(),
                ),
            }
        }
        SettingsField::TerminalMinimumContrast => {
            match terminal::TerminalMinimumContrast::from_key(value) {
                Some(contrast) => {
                    next.terminal_minimum_contrast = contrast;
                    Ok(())
                }
                None => Err("Choose Off, 3:1, or 4.5:1 for minimum text contrast.".into()),
            }
        }
        SettingsField::UiScale => value
            .parse::<f32>()
            .map(|value| next.ui_scale = value)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::TerminalLineHeight => value
            .parse::<f32>()
            .map(|value| next.terminal_line_height = value)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::TerminalPadding => value
            .parse::<f32>()
            .map(|value| next.terminal_padding = value)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::TerminalScrollSpeed => value
            .parse::<f32>()
            .map(|value| next.terminal_scroll_speed = value)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::WorkStaleAfterDays => value
            .parse::<u16>()
            .map(|value| next.work_stale_after_days = value)
            .map_err(|_| format!("{} must be a whole number of days.", field.label())),
        SettingsField::TerminalFontSize => value
            .parse::<f32>()
            .map(|value| next.terminal_font_size = value)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::TerminalFontFamily => {
            next.terminal_font_family = value.to_owned();
            Ok(())
        }
        SettingsField::TerminalScrollbackMib => value
            .parse::<usize>()
            .map(|value| next.terminal_scrollback_mib = value)
            .map_err(|_| format!("{} must be a whole number.", field.label())),
        SettingsField::ManagedWorktreeDirectory => {
            next.managed_worktree_directory = value.to_owned();
            Ok(())
        }
        SettingsField::DefaultColumnFraction => value
            .parse::<f32>()
            .map(|value| next.default_column_fraction = value)
            .map_err(|_| format!("{} must be a number.", field.label())),
        SettingsField::LinkOpenDestination => match value {
            "integrated_browser" => {
                next.link_open_destination = LinkOpenDestination::IntegratedBrowser;
                Ok(())
            }
            "system_default" => {
                next.link_open_destination = LinkOpenDestination::SystemDefault;
                Ok(())
            }
            _ => Err("Choose where links should open.".to_owned()),
        },
        SettingsField::LinkOpenGesture => match value {
            "control_click" => {
                next.link_open_gesture = LinkOpenGesture::ControlClick;
                Ok(())
            }
            "control_shift_click" => {
                next.link_open_gesture = LinkOpenGesture::ControlShiftClick;
                Ok(())
            }
            _ => Err("Choose a link-opening gesture.".to_owned()),
        },
        SettingsField::ShortcutNewTerminal => {
            next.keyboard_shortcuts.command_palette =
                next.keyboard_shortcuts.command_palette.clone();
            next.keyboard_shortcuts.toggle_inspector =
                next.keyboard_shortcuts.toggle_inspector.clone();
            next.keyboard_shortcuts.move_pane_right =
                next.keyboard_shortcuts.move_pane_right.clone();
            next.keyboard_shortcuts.new_terminal = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutNewChannel => {
            next.keyboard_shortcuts.new_channel = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutClonePane => {
            next.keyboard_shortcuts.clone_pane = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutCloseFocusedColumn => {
            next.keyboard_shortcuts.close_focused_column = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFindInPane => {
            next.keyboard_shortcuts.find_in_pane = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutSearchProjects => {
            next.keyboard_shortcuts.search_projects = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutPreviousColumn => {
            next.keyboard_shortcuts.previous_column = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutNextColumn => {
            next.keyboard_shortcuts.next_column = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutCyclePaneWidth => {
            next.keyboard_shortcuts.cycle_pane_width = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutFitPanes => {
            next.keyboard_shortcuts.fit_panes = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutPreviousWorkspace => {
            next.keyboard_shortcuts.previous_workspace = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutNextWorkspace => {
            next.keyboard_shortcuts.next_workspace = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::PullRequestOpenTarget => match value {
            "review" => {
                next.pull_request_open_target = PullRequestOpenTarget::Review;
                Ok(())
            }
            "link" => {
                next.pull_request_open_target = PullRequestOpenTarget::Link;
                Ok(())
            }
            _ => Err("Choose how pull requests should open.".to_owned()),
        },
        SettingsField::ShortcutReviewToggleViewed => {
            next.keyboard_shortcuts.review_toggle_viewed = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewNextFile => {
            next.keyboard_shortcuts.review_next_file = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewPreviousFile => {
            next.keyboard_shortcuts.review_previous_file = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewNextUnviewed => {
            next.keyboard_shortcuts.review_next_unviewed = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewNextChange => {
            next.keyboard_shortcuts.review_next_change = settings::parse_chords(value);
            Ok(())
        }
        SettingsField::ShortcutReviewPreviousChange => {
            next.keyboard_shortcuts.review_previous_change = settings::parse_chords(value);
            Ok(())
        }
    };
    if let Err(message) = parsed {
        return SettingsDecision::Invalid(refusal(field, &next).unwrap_or(message));
    }
    let attempted = next.clone();
    let next = match next.validate() {
        Ok(next) => next,
        Err(error) => {
            return SettingsDecision::Invalid(
                refusal(field, &attempted).unwrap_or_else(|| error.to_string()),
            );
        }
    };
    if next == *current {
        SettingsDecision::Unchanged
    } else {
        SettingsDecision::Persist(next)
    }
}

/// Plain-language copy for a value the settings pane refused.
///
/// It names the setting as the pane labels it and says what it accepts,
/// rather than quoting the settings file's key, and a shortcut clash names
/// the action that already holds the chord. `None` leaves the parser's own
/// message, which for a field without copy here is already worded for the
/// pane.
pub fn refusal(field: SettingsField, attempted: &AppSettings) -> Option<String> {
    let label = field.label();
    Some(match field {
        SettingsField::UiScale => format!("{label} must be 80%–150%."),
        SettingsField::TerminalFontSize => format!("{label} must be 8–40 px."),
        SettingsField::TerminalLineHeight => format!("{label} must be 100%–200%."),
        SettingsField::TerminalPadding => format!("{label} must be 0–24 px."),
        SettingsField::TerminalScrollSpeed => format!("{label} must be 25%–400%."),
        SettingsField::TerminalScrollbackMib => format!(
            "{label} must be 0–{} MB.",
            grouped_digits(settings::MAX_TERMINAL_SCROLLBACK_MIB)
        ),
        SettingsField::DefaultColumnFraction => {
            "New panes must take 25%–100% of the window.".to_owned()
        }
        SettingsField::ChatContentFraction => format!("{label} must be 25%–100%."),
        SettingsField::InspectorWidth => format!(
            "{label} must be {:.0}–{:.0} px.",
            design::INSPECTOR_MIN_WIDTH,
            design::INSPECTOR_MAX_WIDTH
        ),
        SettingsField::PanesSideBySide => format!(
            "{label} must be {}–{}.",
            settings::PANES_SIDE_BY_SIDE.start(),
            settings::PANES_SIDE_BY_SIDE.end()
        ),
        SettingsField::PaneGap => pixel_range(label, settings::PANE_GAP),
        SettingsField::PaneCornerRadius => pixel_range(label, settings::PANE_CORNER_RADIUS),
        SettingsField::PaneOutlineWidth => pixel_range(label, settings::PANE_OUTLINE_WIDTH),
        SettingsField::WorkStaleAfterDays => {
            format!("{label} must be 1–{} days.", work::MAX_STALE_AFTER_DAYS)
        }
        SettingsField::DeleteFinishedWorktreesAfterHours => {
            format!(
                "{label} must be {}–{} hours.",
                settings::MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS,
                settings::MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS,
            )
        }
        SettingsField::TerminalFontFamily
            if attempted.terminal_font_family.len() > settings::MAX_TERMINAL_FONT_FAMILY_BYTES =>
        {
            format!(
                "{label} must be at most {} bytes.",
                settings::MAX_TERMINAL_FONT_FAMILY_BYTES
            )
        }
        SettingsField::TerminalFontFamily => {
            format!("{label} must be the name of a font, or empty for the system monospace font.")
        }
        SettingsField::EditorFontSize => {
            format!("{label} must be 8–40, or empty to follow the terminal.")
        }
        SettingsField::EditorFontFamily => format!("{label} must be at most 128 bytes."),
        SettingsField::InterfaceFontFamily
            if attempted.interface_font_family.len() > settings::MAX_FONT_FAMILY_BYTES =>
        {
            format!(
                "{label} must be at most {} bytes.",
                settings::MAX_FONT_FAMILY_BYTES
            )
        }
        SettingsField::InterfaceFontFamily => {
            format!("{label} must be the name of a font, or empty for the system interface font.")
        }
        SettingsField::InterfaceFontSize => format!("{label} must be 10–16 px."),
        SettingsField::ChatFontFamily => format!(
            "{label} must be at most {} bytes.",
            settings::MAX_FONT_FAMILY_BYTES
        ),
        SettingsField::ChatFontSize => {
            format!("{label} must be 8–40 px, or empty to follow the interface.")
        }
        SettingsField::BrowserSearchUrl => {
            "Enter an address that starts with https:// or http:// and has {query} where the search words go."
                .to_owned()
        }
        SettingsField::ManagedWorktreeDirectory
            if attempted.managed_worktree_directory.trim().is_empty() =>
        {
            "Enter a folder for worktrees.".to_owned()
        }
        SettingsField::ManagedWorktreeDirectory => {
            "That folder’s name has characters a path can’t use.".to_owned()
        }
        field => {
            // Their keys are one list.
            let listed = match field {
                SettingsField::ShortcutOpenWorktrees => SettingsField::ShortcutOpenCandidates,
                field => field,
            };
            let action = SettingsField::SHORTCUTS
                .iter()
                .position(|shortcut| *shortcut == listed)?;
            shortcut_refusal(action, &attempted.keyboard_shortcuts.as_listed())?
        }
    })
}

/// Where the shortcut `field` is in the table.
fn shortcut_index(field: SettingsField) -> usize {
    SettingsField::SHORTCUTS
        .iter()
        .position(|shortcut| *shortcut == field)
        .expect("shortcut field")
}

/// Why the shortcut table cannot take the edit to `action`.
fn shortcut_refusal(action: usize, shortcuts: &KeyboardShortcuts) -> Option<String> {
    let fault = shortcuts.fault()?;
    let Some(owner) = fault.conflicts_with else {
        if fault.action != action {
            return None;
        }
        let settings::SettingsError::InvalidShortcut(reason) = fault.error else {
            return None;
        };
        return Some(sentence(reason));
    };
    // The table reports the later of two clashing actions, which is not
    // necessarily the one just edited.
    let other = match (fault.action == action, owner == action) {
        (true, _) => owner,
        (false, true) => fault.action,
        (false, false) => return None,
    };
    let actions = shortcuts.actions();
    let bindings = |index: usize| {
        actions[index]
            .iter()
            .filter_map(|chord| Some((chord, settings::parse_shortcut(chord).ok()?)))
            .collect::<Vec<_>>()
    };
    let mine = bindings(action);
    let chord = if other == action {
        // The chord that repeats one before it in the same row.
        mine.iter()
            .enumerate()
            .find(|(index, (_, binding))| {
                mine[..*index].iter().any(|(_, earlier)| earlier == binding)
            })
            .map(|(_, (chord, _))| chord.as_str())
    } else {
        let theirs = bindings(other);
        mine.iter()
            .find(|(_, binding)| theirs.iter().any(|(_, held)| held == binding))
            .map(|(chord, _)| chord.as_str())
    };
    let chord = chord.map_or_else(|| "This shortcut".to_owned(), str::to_owned);
    Some(if other == action {
        format!("{chord} is listed twice.")
    } else {
        format!(
            "{chord} is already the shortcut for “{}”.",
            SettingsField::SHORTCUTS[other].label()
        )
    })
}

/// `value` with its thousands separated by commas.
fn grouped_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

impl SettingsField {
    pub fn shortcut_action(self) -> Option<Command> {
        match self {
            Self::ShortcutToggleProjects => Some(Command::ToggleProjects),
            Self::ShortcutRenamePane => Some(Command::RenamePane),
            Self::ShortcutNewTerminal => Some(Command::NewTerminal),
            Self::ShortcutNewChannel => Some(Command::NewChannel),
            Self::ShortcutClonePane => Some(Command::ClonePane),
            Self::ShortcutCloseFocusedColumn => Some(Command::CloseFocusedCard),
            Self::ShortcutSearchProjects => Some(Command::FocusProjectSearch),
            Self::ShortcutFindInPane => Some(Command::FindInPane),
            Self::ShortcutPreviousColumn => {
                Some(Command::FocusAdjacent(workspace::FocusDirection::Left))
            }
            Self::ShortcutNextColumn => {
                Some(Command::FocusAdjacent(workspace::FocusDirection::Right))
            }
            Self::ShortcutCyclePaneWidth => Some(Command::CyclePaneWidth),
            Self::ShortcutFitPanes => Some(Command::FitPanes),
            Self::ShortcutPreviousWorkspace => {
                Some(Command::CycleWorkspace(workspace::FocusDirection::Left))
            }
            Self::ShortcutNextWorkspace => {
                Some(Command::CycleWorkspace(workspace::FocusDirection::Right))
            }
            Self::ShortcutReviewToggleViewed => Some(Command::ReviewToggleViewed),
            Self::ShortcutReviewNextFile => Some(Command::ReviewNextFile),
            Self::ShortcutReviewPreviousFile => Some(Command::ReviewPreviousFile),
            Self::ShortcutReviewNextUnviewed => Some(Command::ReviewNextUnviewed),
            Self::ShortcutReviewNextChange => Some(Command::ReviewNextChange),
            Self::ShortcutReviewPreviousChange => Some(Command::ReviewPreviousChange),
            Self::ShortcutCommandPalette => Some(Command::CommandPalette),
            Self::ShortcutNewThread => Some(Command::NewThread),
            Self::ShortcutChatPermissions => Some(Command::ChatPermissions),
            Self::ShortcutChatModel => Some(Command::ChatModel),
            Self::ShortcutChatAccount => Some(Command::ChatAccount),
            Self::ShortcutDictate => Some(Command::Dictate),
            Self::ShortcutFilterAttention => Some(Command::FilterAttention),
            Self::ShortcutOpenProject => Some(Command::OpenProject),
            Self::ShortcutToggleCheckouts => Some(Command::ToggleCheckouts),
            Self::ShortcutRunCommand => Some(Command::RunSavedCommand),
            Self::ShortcutToggleInspector => Some(Command::ToggleInspector),
            Self::ShortcutToggleAllInspectors => Some(Command::ToggleAllInspectors),
            Self::ShortcutToggleWorkspace => Some(Command::ToggleWorkspace),
            Self::ShortcutAssignSlot1 => Some(Command::AssignSlot1),
            Self::ShortcutAssignSlot2 => Some(Command::AssignSlot2),
            Self::ShortcutAssignSlot3 => Some(Command::AssignSlot3),
            Self::ShortcutAssignSlot4 => Some(Command::AssignSlot4),
            Self::ShortcutAssignSlot5 => Some(Command::AssignSlot5),
            Self::ShortcutAssignSlot6 => Some(Command::AssignSlot6),
            Self::ShortcutAssignSlot7 => Some(Command::AssignSlot7),
            Self::ShortcutAssignSlot8 => Some(Command::AssignSlot8),
            Self::ShortcutAssignSlot9 => Some(Command::AssignSlot9),
            Self::ShortcutOpenSettings => Some(Command::OpenSettings),
            Self::ShortcutOpenWorktrees => Some(Command::OpenWorktrees),
            Self::ShortcutOpenCandidates => Some(Command::OpenCandidates),
            Self::ShortcutNextDecision => Some(Command::NextDecision),
            Self::ShortcutEndChat => Some(Command::EndChat),
            Self::ShortcutPreviousDecision => Some(Command::PreviousDecision),
            Self::ShortcutQuickChat => Some(Command::QuickChat),
            Self::ShortcutNewEditor => Some(Command::NewEditor),
            Self::ShortcutToggleTabFocus => Some(Command::ToggleTabFocus),
            Self::ShortcutGoBack => Some(Command::GoBack),
            Self::ShortcutGoForward => Some(Command::GoForward),
            Self::ShortcutGoToLine => Some(Command::GoToLine),
            Self::ShortcutSearchFiles => Some(Command::SearchFiles),
            Self::ShortcutReviewNextPullRequest => Some(Command::ReviewNextPullRequest),
            Self::ShortcutReviewPreviousPullRequest => Some(Command::ReviewPreviousPullRequest),
            Self::ShortcutMovePaneLeft => Some(Command::MovePaneLeft),
            Self::ShortcutMovePaneRight => Some(Command::MovePaneRight),
            Self::ShortcutReopenPane => Some(Command::ReopenPane),
            Self::ShortcutFocusPane1 => Some(Command::FocusPane1),
            Self::ShortcutFocusPane2 => Some(Command::FocusPane2),
            Self::ShortcutFocusPane3 => Some(Command::FocusPane3),
            Self::ShortcutFocusPane4 => Some(Command::FocusPane4),
            Self::ShortcutFocusPane5 => Some(Command::FocusPane5),
            Self::ShortcutFocusPane6 => Some(Command::FocusPane6),
            Self::ShortcutFocusPane7 => Some(Command::FocusPane7),
            Self::ShortcutFocusPane8 => Some(Command::FocusPane8),
            Self::ShortcutFocusPane9 => Some(Command::FocusPane9),
            _ => None,
        }
    }
}
impl ShortcutDraft {
    pub(crate) fn shortcut_values(&self) -> Vec<(Command, &str)> {
        vec![
            (Command::ToggleProjects, self.toggle_projects.as_str()),
            (Command::RenamePane, self.rename_pane.as_str()),
            (Command::NewTerminal, self.new_terminal.as_str()),
            (Command::NewChannel, self.new_channel.as_str()),
            (Command::ClonePane, self.clone_pane.as_str()),
            (
                Command::CloseFocusedCard,
                self.close_focused_column.as_str(),
            ),
            (Command::FocusProjectSearch, self.search_projects.as_str()),
            (Command::FindInPane, self.find_in_pane.as_str()),
            (
                Command::FocusAdjacent(workspace::FocusDirection::Left),
                self.previous_column.as_str(),
            ),
            (
                Command::FocusAdjacent(workspace::FocusDirection::Right),
                self.next_column.as_str(),
            ),
            (Command::CyclePaneWidth, self.cycle_pane_width.as_str()),
            (Command::FitPanes, self.fit_panes.as_str()),
            (
                Command::CycleWorkspace(workspace::FocusDirection::Left),
                self.previous_workspace.as_str(),
            ),
            (
                Command::CycleWorkspace(workspace::FocusDirection::Right),
                self.next_workspace.as_str(),
            ),
            (
                Command::ReviewToggleViewed,
                self.review_toggle_viewed.as_str(),
            ),
            (Command::ReviewNextFile, self.review_next_file.as_str()),
            (
                Command::ReviewPreviousFile,
                self.review_previous_file.as_str(),
            ),
            (
                Command::ReviewNextUnviewed,
                self.review_next_unviewed.as_str(),
            ),
            (Command::ReviewNextChange, self.review_next_change.as_str()),
            (
                Command::ReviewPreviousChange,
                self.review_previous_change.as_str(),
            ),
            (Command::CommandPalette, self.command_palette.as_str()),
            (Command::NewThread, self.new_native_thread.as_str()),
            (Command::ChatPermissions, self.chat_permissions.as_str()),
            (Command::ChatModel, self.chat_model.as_str()),
            (Command::ChatAccount, self.chat_account.as_str()),
            (Command::Dictate, self.dictate.as_str()),
            (Command::FilterAttention, self.filter_attention.as_str()),
            (Command::OpenProject, self.open_project.as_str()),
            (Command::ToggleCheckouts, self.toggle_checkouts.as_str()),
            (Command::RunSavedCommand, self.run_command.as_str()),
            (Command::ToggleInspector, self.toggle_inspector.as_str()),
            (
                Command::ToggleAllInspectors,
                self.toggle_all_inspectors.as_str(),
            ),
            (Command::ToggleWorkspace, self.toggle_workspace.as_str()),
            (Command::AssignSlot1, self.assign_slot_1.as_str()),
            (Command::AssignSlot2, self.assign_slot_2.as_str()),
            (Command::AssignSlot3, self.assign_slot_3.as_str()),
            (Command::AssignSlot4, self.assign_slot_4.as_str()),
            (Command::AssignSlot5, self.assign_slot_5.as_str()),
            (Command::AssignSlot6, self.assign_slot_6.as_str()),
            (Command::AssignSlot7, self.assign_slot_7.as_str()),
            (Command::AssignSlot8, self.assign_slot_8.as_str()),
            (Command::AssignSlot9, self.assign_slot_9.as_str()),
            (Command::OpenSettings, self.open_settings.as_str()),
            (Command::OpenWorktrees, self.open_worktrees.as_str()),
            (Command::OpenCandidates, self.open_candidates.as_str()),
            (Command::NextDecision, self.next_decision.as_str()),
            (Command::EndChat, self.end_chat.as_str()),
            (Command::PreviousDecision, self.previous_decision.as_str()),
            (Command::QuickChat, self.quick_chat.as_str()),
            (Command::NewEditor, self.new_editor.as_str()),
            (Command::ToggleTabFocus, self.toggle_tab_focus.as_str()),
            (Command::GoBack, self.go_back.as_str()),
            (Command::GoForward, self.go_forward.as_str()),
            (Command::GoToLine, self.go_to_line.as_str()),
            (Command::SearchFiles, self.search_files.as_str()),
            (
                Command::ReviewNextPullRequest,
                self.review_next_pull_request.as_str(),
            ),
            (
                Command::ReviewPreviousPullRequest,
                self.review_previous_pull_request.as_str(),
            ),
            (Command::MovePaneLeft, self.move_pane_left.as_str()),
            (Command::MovePaneRight, self.move_pane_right.as_str()),
            (Command::ReopenPane, self.reopen_pane.as_str()),
            (Command::FocusPane1, self.focus_pane_1.as_str()),
            (Command::FocusPane2, self.focus_pane_2.as_str()),
            (Command::FocusPane3, self.focus_pane_3.as_str()),
            (Command::FocusPane4, self.focus_pane_4.as_str()),
            (Command::FocusPane5, self.focus_pane_5.as_str()),
            (Command::FocusPane6, self.focus_pane_6.as_str()),
            (Command::FocusPane7, self.focus_pane_7.as_str()),
            (Command::FocusPane8, self.focus_pane_8.as_str()),
            (Command::FocusPane9, self.focus_pane_9.as_str()),
        ]
    }
}

/// The whole number a stepper wrote as a decimal.
fn whole_number(field: SettingsField, value: &str) -> Result<u32, String> {
    value
        .parse::<f32>()
        .ok()
        .filter(|number| number.fract() == 0.0 && *number >= 0.0)
        .map(|number| number as u32)
        .ok_or_else(|| format!("{} must be a whole number.", field.label()))
}

fn whole_pixels(field: SettingsField, value: &str) -> Result<u16, String> {
    whole_number(field, value).map(|pixels| u16::try_from(pixels).unwrap_or(u16::MAX))
}

fn pixel_range(label: &str, range: std::ops::RangeInclusive<u16>) -> String {
    format!("{label} must be {}–{} px.", range.start(), range.end())
}

#[cfg(test)]
pub(crate) mod tests;
