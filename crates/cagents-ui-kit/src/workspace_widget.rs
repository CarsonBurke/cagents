use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    mem,
    rc::Rc,
    sync::{Arc, LazyLock},
    time::Duration,
};

use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, clipboard, input_method, layout, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::clipboard::dnd::DndDestinationRectangle;
use cosmic::iced::widget;
use cosmic::iced::{
    Event, Length, Point, Rectangle, Size, Subscription, Vector, keyboard, mouse, time::Instant,
    window,
};
use cosmic::{Element, Renderer, Task, Theme};

use crate::{
    input_trace::{InputTrace, KeyboardPlace, Press},
    interaction::latin_key,
    model::CardId,
    settings::{KeyboardShortcuts, ShortcutBinding, ShortcutKey, format_chords, parse_shortcut},
    workspace::{
        FocusDirection, FocusHandoff, FocusTarget, ViewportProjection, VisibilityClass, Workspace,
    },
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportSample {
    pub offset: f32,
    pub width: f32,
    /// Pointer input moves the camera; native layout feedback only acknowledges it.
    pub user_input: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WorkspaceViewportEvent {
    Scrolled(ViewportSample),
    Resized(f32),
    /// A button was pressed in this pane; `primary` when it was the left one,
    /// which is the press that places a caret or picks a control.
    PointerFocused {
        card: CardId,
        primary: bool,
    },
    /// The pointer moved into this pane, and was still over it when the next
    /// frame was drawn.
    PointerEntered(CardId),
    /// The pointer has stayed over this focused pane for [`HOVER_REST`] since
    /// it crossed in: someone stopped there to read it, rather than passing
    /// over it on the way somewhere else.
    PointerRested(CardId),
    /// The wheel turned over this pane's content: someone is reading it.
    /// Published only for a pane [`Events::reads_on_scroll`] names.
    PointerScrolled(CardId),
    /// Tab or Shift+Tab put the keyboard on a control of this pane, which
    /// spans `from..to` across it, counted from the pane's leading edge.
    KeyboardStepped {
        card: CardId,
        from: f32,
        to: f32,
    },
    Reordered {
        card: CardId,
        before: Option<CardId>,
    },
    DragScrolled(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlobalShortcut {
    ToggleProjects,
    /// Narrows the Projects sidebar to the projects needing attention, or
    /// back to all of them.
    FilterAttention,
    /// Shows or hides every project's checkouts in the sidebar.
    ToggleCheckouts,
    /// Opens a folder as a new project.
    OpenProject,
    RenamePane,
    CommandPalette,
    /// Opens the palette on the saved commands, to run one.
    RunSavedCommand,
    NewThread,
    /// Opens a new chat's message box over whatever the window shows.
    QuickChat,
    ChatAccount,
    ChatModel,
    ChatPermissions,
    Dictate,
    ToggleInspector,
    /// Opens or closes the inspector of every pane in the strip at once.
    ToggleAllInspectors,
    /// Enters the workspace of slots, or leaves it.
    ToggleWorkspace,
    AssignSlot1,
    AssignSlot2,
    AssignSlot3,
    AssignSlot4,
    AssignSlot5,
    AssignSlot6,
    AssignSlot7,
    AssignSlot8,
    AssignSlot9,
    OpenSettings,
    /// Opens Candidates too, by the second chord it has.
    OpenWorktrees,
    /// Opens Candidates, the work to go through.
    OpenCandidates,
    /// Opens the next agent to look at: waiting, failed, out of usage,
    /// unknown outcome, then unread.
    NextDecision,
    EndChat,
    PreviousDecision,
    MovePaneLeft,
    MovePaneRight,
    ReopenPane,
    FocusPane1,
    FocusPane2,
    FocusPane3,
    FocusPane4,
    FocusPane5,
    FocusPane6,
    FocusPane7,
    FocusPane8,
    FocusPane9,
    NewTerminal,
    /// Opens an editor pane on the worktree the sidebar shows.
    NewEditor,
    NewChannel,
    ClonePane,
    CloseFocusedCard,
    FocusProjectSearch,
    FindInPane,
    FocusAdjacent(FocusDirection),
    CyclePaneWidth,
    /// Gives the panes equal widths, as many side by side as fit.
    FitPanes,
    /// Moves between the top-level workspaces: every project's worktrees and
    /// channels, most recently used first, then in the order the sidebar
    /// lists them.
    CycleWorkspace(FocusDirection),
    /// Flips the viewed mark on the file the focused review pane shows.
    ReviewToggleViewed,
    ReviewNextFile,
    ReviewPreviousFile,
    ReviewNextUnviewed,
    ReviewNextChange,
    ReviewPreviousChange,
    /// Makes Tab move focus out of a file editor rather than indent, or
    /// indent again.
    ToggleTabFocus,
    /// Returns the focused editor to the place before its last jump.
    GoBack,
    /// Takes back [`Self::GoBack`].
    GoForward,
    /// Asks for a line of the focused editor's file to go to.
    GoToLine,
    /// Searches the text of the worktree's files.
    SearchFiles,
    /// Opens the pull request after the open one in the focused review
    /// pane's list.
    ReviewNextPullRequest,
    ReviewPreviousPullRequest,
}

/// Where a shortcut applies, which decides when its chord is withheld from
/// the process inside a card.
///
/// This is the workspace's answer to VS Code's "commands to skip shell": a
/// focused terminal receives every chord except those of the actions whose
/// scope reaches over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutScope {
    /// Anywhere in the workspace, a focused terminal included.
    Workspace,
    /// Anywhere but a focused terminal, which receives the chord as input.
    /// For an action whose chord means something to a shell and the same kind
    /// of thing in every other pane, such as `Ctrl+F`.
    OutsideTerminal,
    /// Only while a pull request pane has focus; a terminal or editor with
    /// focus receives the chord as ordinary input.
    Review,
    /// Only in a native chat pane; other panes retain the configured keys.
    Chat,
    /// Only in a pane with an inspector: not on an application page such as
    /// Settings, nor a browser outside a worktree's workspace, nor with no
    /// pane focused.
    Inspector,
    /// Only in a pane that shows a file to edit: an editor, or a pull
    /// request review, whose files open in one.
    Editor,
}

impl ShortcutScope {
    /// Whether an action of this scope acts, and so withholds its chord from
    /// the card, while `focused` has focus.
    pub fn applies_to(self, focused: FocusedPane) -> bool {
        match self {
            Self::Workspace => true,
            Self::OutsideTerminal => !matches!(focused, FocusedPane::Terminal { .. }),
            Self::Review => focused == FocusedPane::Review,
            Self::Chat => focused == FocusedPane::Chat,
            Self::Editor => matches!(focused, FocusedPane::Editor { .. } | FocusedPane::Review),
            Self::Inspector => !matches!(
                focused,
                FocusedPane::NoInspector
                    | FocusedPane::None
                    | FocusedPane::Browser { inspector: false }
                    | FocusedPane::Editor { inspector: false }
            ),
        }
    }

    /// Whether the actions can run with the same pane focused.
    pub fn overlaps(self, other: Self) -> bool {
        match (self, other) {
            (Self::Workspace | Self::OutsideTerminal | Self::Inspector, _)
            | (_, Self::Workspace | Self::OutsideTerminal | Self::Inspector) => true,
            (Self::Chat, Self::Chat)
            | (Self::Review, Self::Review)
            | (Self::Editor, Self::Editor | Self::Review)
            | (Self::Review, Self::Editor) => true,
            (Self::Chat, Self::Review | Self::Editor)
            | (Self::Review | Self::Editor, Self::Chat) => false,
        }
    }
}

/// The default chords shells and terminal programs use too, which a terminal
/// may keep: on macOS, `F2` alone is a default there.
const SHELL_CHORDS: [&str; 14] = [
    "Ctrl+W", "Ctrl+F", "Ctrl+T", "F2", "Alt+R", "Alt+1", "Alt+2", "Alt+3", "Alt+4", "Alt+5",
    "Alt+6", "Alt+7", "Alt+8", "Alt+9",
];

/// What finds in a terminal that keeps `Ctrl+F`, as in other terminals. It
/// searches projects from every other pane.
const FIND_IN_TERMINAL: &str = "Ctrl+Shift+F";

/// The kind of the focused pane, as far as shortcut scopes care.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FocusedPane {
    /// A terminal, which forwards the keys it is given to its process;
    /// `keeps_shell_keys` is whether those include the default chords in
    /// [`SHELL_CHORDS`].
    Terminal { keeps_shell_keys: bool },
    /// A pull request review pane.
    Review,
    /// A native chat composer and transcript.
    Chat,
    /// A pane with no inspector here: an application page such as Settings,
    /// which belongs to no worktree, or a browser outside a worktree's
    /// workspace, which has no worktree to show.
    NoInspector,
    /// An embedded browser page, which takes every key it is given for the
    /// page; `inspector` is whether the pane offers one, as a browser outside
    /// a worktree's workspace does not.
    Browser { inspector: bool },
    /// A file editor; `inspector` is whether the pane offers one, as a
    /// standalone editor does not.
    Editor { inspector: bool },
    /// Any other pane.
    Other,
    /// No pane has focus.
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutDescriptor {
    pub action: GlobalShortcut,
    pub label: &'static str,
    pub repeatable: bool,
    pub scope: ShortcutScope,
}

impl GlobalShortcut {
    /// The shortcuts that put a pane in a slot of the workspace, by slot.
    pub const ASSIGN_SLOTS: [Self; 9] = [
        Self::AssignSlot1,
        Self::AssignSlot2,
        Self::AssignSlot3,
        Self::AssignSlot4,
        Self::AssignSlot5,
        Self::AssignSlot6,
        Self::AssignSlot7,
        Self::AssignSlot8,
        Self::AssignSlot9,
    ];

    /// The slot, from zero, this shortcut puts a pane in.
    pub fn assigned_slot(self) -> Option<usize> {
        Self::ASSIGN_SLOTS
            .iter()
            .position(|shortcut| *shortcut == self)
    }
}

pub const GLOBAL_SHORTCUT_DESCRIPTORS: &[ShortcutDescriptor] = &[
    ShortcutDescriptor {
        action: GlobalShortcut::ChatPermissions,
        label: "Choose chat permissions",
        repeatable: false,
        scope: ShortcutScope::Chat,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ChatModel,
        label: "Choose chat model",
        repeatable: false,
        scope: ShortcutScope::Chat,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ChatAccount,
        label: "Choose chat account",
        repeatable: false,
        scope: ShortcutScope::Chat,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::Dictate,
        label: "Dictate",
        repeatable: false,
        scope: ShortcutScope::Chat,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ToggleProjects,
        label: "Toggle Projects sidebar",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FilterAttention,
        label: "Show projects needing attention",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ToggleCheckouts,
        label: "Show or hide worktrees",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::OpenProject,
        label: "Open project folder",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::RenamePane,
        label: "Rename focused pane",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::CommandPalette,
        label: "Open command palette",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::RunSavedCommand,
        label: "Run a command",
        repeatable: false,
        // A shell keeps Ctrl+P as previous-history.
        scope: ShortcutScope::OutsideTerminal,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::NewThread,
        label: "New chat",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::QuickChat,
        label: "Quick chat",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ToggleInspector,
        label: "Toggle inspector",
        repeatable: false,
        scope: ShortcutScope::Inspector,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ToggleAllInspectors,
        label: "Show or hide all inspectors",
        repeatable: false,
        // It acts on the whole strip, whatever pane has focus.
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ToggleWorkspace,
        label: "Enter or leave the workspace",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot1,
        label: "Put in workspace slot 1",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot2,
        label: "Put in workspace slot 2",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot3,
        label: "Put in workspace slot 3",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot4,
        label: "Put in workspace slot 4",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot5,
        label: "Put in workspace slot 5",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot6,
        label: "Put in workspace slot 6",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot7,
        label: "Put in workspace slot 7",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot8,
        label: "Put in workspace slot 8",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::AssignSlot9,
        label: "Put in workspace slot 9",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::OpenSettings,
        label: "Open settings",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::OpenWorktrees,
        label: "Candidates, second shortcut",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::OpenCandidates,
        label: "Candidates",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::NextDecision,
        label: "Next agent to look at",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::PreviousDecision,
        label: "Previous agent to look at",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::EndChat,
        label: "End chat",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::MovePaneLeft,
        label: "Move pane left",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::MovePaneRight,
        label: "Move pane right",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReopenPane,
        label: "Reopen closed pane",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane1,
        label: "Focus pane 1",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane2,
        label: "Focus pane 2",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane3,
        label: "Focus pane 3",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane4,
        label: "Focus pane 4",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane5,
        label: "Focus pane 5",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane6,
        label: "Focus pane 6",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane7,
        label: "Focus pane 7",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane8,
        label: "Focus pane 8",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusPane9,
        label: "Focus pane 9",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::NewTerminal,
        label: "New terminal",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::NewEditor,
        label: "New editor",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::NewChannel,
        label: "New channel",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ClonePane,
        label: "Clone focused pane",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::CloseFocusedCard,
        label: "Close focused pane",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusProjectSearch,
        label: "Search projects",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FindInPane,
        label: "Find in pane",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusAdjacent(FocusDirection::Left),
        label: "Previous pane",
        repeatable: true,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FocusAdjacent(FocusDirection::Right),
        label: "Next pane",
        repeatable: true,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::CyclePaneWidth,
        label: "Cycle pane width",
        repeatable: true,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::FitPanes,
        label: "Fit panes to window",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::CycleWorkspace(FocusDirection::Left),
        label: "Previous channel or worktree",
        repeatable: true,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::CycleWorkspace(FocusDirection::Right),
        label: "Next channel or worktree",
        repeatable: true,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewToggleViewed,
        label: "Mark reviewed file viewed",
        repeatable: false,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewNextFile,
        label: "Next reviewed file",
        repeatable: true,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewPreviousFile,
        label: "Previous reviewed file",
        repeatable: true,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewNextUnviewed,
        label: "Next unviewed file",
        repeatable: true,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewNextChange,
        label: "Next change, then next file",
        repeatable: true,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewPreviousChange,
        label: "Previous change, then previous file",
        repeatable: true,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ToggleTabFocus,
        label: "Toggle Tab moves focus",
        repeatable: false,
        scope: ShortcutScope::Editor,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::GoBack,
        label: "Go back",
        repeatable: true,
        scope: ShortcutScope::Editor,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::GoForward,
        label: "Go forward",
        repeatable: true,
        scope: ShortcutScope::Editor,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::GoToLine,
        label: "Go to line",
        repeatable: false,
        scope: ShortcutScope::Editor,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::SearchFiles,
        label: "Search the text of files",
        repeatable: false,
        scope: ShortcutScope::Workspace,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewNextPullRequest,
        label: "Next pull request",
        repeatable: false,
        scope: ShortcutScope::Review,
    },
    ShortcutDescriptor {
        action: GlobalShortcut::ReviewPreviousPullRequest,
        label: "Previous pull request",
        repeatable: false,
        scope: ShortcutScope::Review,
    },
];

/// A set of global shortcuts, such as those the owner does not offer now:
/// one bit per entry of [`GLOBAL_SHORTCUT_DESCRIPTORS`], so the set is
/// `Copy` and a view hands it to the strip without borrowing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShortcutSet(u128);

const _: () = assert!(GLOBAL_SHORTCUT_DESCRIPTORS.len() <= u128::BITS as usize);

impl ShortcutSet {
    pub const EMPTY: Self = Self(0);

    /// The bit of `action`, or none for one without a descriptor, which is
    /// never dispatched.
    fn bit(action: GlobalShortcut) -> u128 {
        GLOBAL_SHORTCUT_DESCRIPTORS
            .iter()
            .position(|descriptor| descriptor.action == action)
            .map_or(0, |index| 1 << index)
    }

    pub fn insert(&mut self, action: GlobalShortcut) {
        self.0 |= Self::bit(action);
    }

    pub fn contains(self, action: GlobalShortcut) -> bool {
        self.0 & Self::bit(action) != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The shortcuts in the set, in descriptor order.
    pub fn iter(self) -> impl Iterator<Item = GlobalShortcut> {
        GLOBAL_SHORTCUT_DESCRIPTORS
            .iter()
            .enumerate()
            .filter(move |(index, _)| self.0 & (1 << index) != 0)
            .map(|(_, descriptor)| descriptor.action)
    }
}

impl FromIterator<GlobalShortcut> for ShortcutSet {
    fn from_iter<I: IntoIterator<Item = GlobalShortcut>>(actions: I) -> Self {
        let mut set = Self::EMPTY;
        for action in actions {
            set.insert(action);
        }
        set
    }
}

pub fn shortcut_descriptor(action: GlobalShortcut) -> &'static ShortcutDescriptor {
    GLOBAL_SHORTCUT_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.action == action)
        .expect("every dispatched global shortcut has a descriptor")
}

/// Every configured chord; newer actions may be explicitly unbound.
pub fn shortcut_keys(action: GlobalShortcut, shortcuts: &KeyboardShortcuts) -> &[String] {
    match action {
        GlobalShortcut::ToggleProjects => &shortcuts.toggle_projects,
        GlobalShortcut::FilterAttention => &shortcuts.filter_attention,
        GlobalShortcut::ToggleCheckouts => &shortcuts.toggle_checkouts,
        GlobalShortcut::OpenProject => &shortcuts.open_project,
        GlobalShortcut::RenamePane => &shortcuts.rename_pane,
        GlobalShortcut::CommandPalette => &shortcuts.command_palette,
        GlobalShortcut::RunSavedCommand => &shortcuts.run_command,
        GlobalShortcut::NewThread => &shortcuts.new_native_thread,
        GlobalShortcut::QuickChat => &shortcuts.quick_chat,
        GlobalShortcut::ChatPermissions => &shortcuts.chat_permissions,
        GlobalShortcut::ChatModel => &shortcuts.chat_model,
        GlobalShortcut::ChatAccount => &shortcuts.chat_account,
        GlobalShortcut::Dictate => &shortcuts.dictate,
        GlobalShortcut::ToggleInspector => &shortcuts.toggle_inspector,
        GlobalShortcut::ToggleAllInspectors => &shortcuts.toggle_all_inspectors,
        GlobalShortcut::ToggleWorkspace => &shortcuts.toggle_workspace,
        GlobalShortcut::AssignSlot1 => &shortcuts.assign_slot_1,
        GlobalShortcut::AssignSlot2 => &shortcuts.assign_slot_2,
        GlobalShortcut::AssignSlot3 => &shortcuts.assign_slot_3,
        GlobalShortcut::AssignSlot4 => &shortcuts.assign_slot_4,
        GlobalShortcut::AssignSlot5 => &shortcuts.assign_slot_5,
        GlobalShortcut::AssignSlot6 => &shortcuts.assign_slot_6,
        GlobalShortcut::AssignSlot7 => &shortcuts.assign_slot_7,
        GlobalShortcut::AssignSlot8 => &shortcuts.assign_slot_8,
        GlobalShortcut::AssignSlot9 => &shortcuts.assign_slot_9,
        GlobalShortcut::OpenSettings => &shortcuts.open_settings,
        GlobalShortcut::OpenWorktrees => &shortcuts.open_worktrees,
        GlobalShortcut::OpenCandidates => &shortcuts.open_candidates,
        GlobalShortcut::NextDecision => &shortcuts.next_decision,
        GlobalShortcut::EndChat => &shortcuts.end_chat,
        GlobalShortcut::PreviousDecision => &shortcuts.previous_decision,
        GlobalShortcut::MovePaneLeft => &shortcuts.move_pane_left,
        GlobalShortcut::MovePaneRight => &shortcuts.move_pane_right,
        GlobalShortcut::ReopenPane => &shortcuts.reopen_pane,
        GlobalShortcut::FocusPane1 => &shortcuts.focus_pane_1,
        GlobalShortcut::FocusPane2 => &shortcuts.focus_pane_2,
        GlobalShortcut::FocusPane3 => &shortcuts.focus_pane_3,
        GlobalShortcut::FocusPane4 => &shortcuts.focus_pane_4,
        GlobalShortcut::FocusPane5 => &shortcuts.focus_pane_5,
        GlobalShortcut::FocusPane6 => &shortcuts.focus_pane_6,
        GlobalShortcut::FocusPane7 => &shortcuts.focus_pane_7,
        GlobalShortcut::FocusPane8 => &shortcuts.focus_pane_8,
        GlobalShortcut::FocusPane9 => &shortcuts.focus_pane_9,
        GlobalShortcut::NewTerminal => &shortcuts.new_terminal,
        GlobalShortcut::NewEditor => &shortcuts.new_editor,
        GlobalShortcut::ToggleTabFocus => &shortcuts.toggle_tab_focus,
        GlobalShortcut::GoBack => &shortcuts.go_back,
        GlobalShortcut::GoForward => &shortcuts.go_forward,
        GlobalShortcut::GoToLine => &shortcuts.go_to_line,
        GlobalShortcut::SearchFiles => &shortcuts.search_files,
        GlobalShortcut::ReviewNextPullRequest => &shortcuts.review_next_pull_request,
        GlobalShortcut::ReviewPreviousPullRequest => &shortcuts.review_previous_pull_request,
        GlobalShortcut::NewChannel => &shortcuts.new_channel,
        GlobalShortcut::ClonePane => &shortcuts.clone_pane,
        GlobalShortcut::CloseFocusedCard => &shortcuts.close_focused_column,
        GlobalShortcut::FocusProjectSearch => &shortcuts.search_projects,
        GlobalShortcut::FindInPane => &shortcuts.find_in_pane,
        GlobalShortcut::FocusAdjacent(FocusDirection::Left) => &shortcuts.previous_column,
        GlobalShortcut::FocusAdjacent(FocusDirection::Right) => &shortcuts.next_column,
        GlobalShortcut::CyclePaneWidth => &shortcuts.cycle_pane_width,
        GlobalShortcut::FitPanes => &shortcuts.fit_panes,
        GlobalShortcut::CycleWorkspace(FocusDirection::Left) => &shortcuts.previous_workspace,
        GlobalShortcut::CycleWorkspace(FocusDirection::Right) => &shortcuts.next_workspace,
        GlobalShortcut::ReviewToggleViewed => &shortcuts.review_toggle_viewed,
        GlobalShortcut::ReviewNextFile => &shortcuts.review_next_file,
        GlobalShortcut::ReviewPreviousFile => &shortcuts.review_previous_file,
        GlobalShortcut::ReviewNextUnviewed => &shortcuts.review_next_unviewed,
        GlobalShortcut::ReviewNextChange => &shortcuts.review_next_change,
        GlobalShortcut::ReviewPreviousChange => &shortcuts.review_previous_change,
    }
}

/// Convert the existing validated dispatch grammar to a native menu hint.
pub fn menu_keybind(raw: &str) -> Option<cosmic::widget::menu::KeyBind> {
    use cosmic::widget::menu::{KeyBind, key_bind::Modifier};
    use keyboard::{Key, key::Named};
    let binding = crate::settings::parse_shortcut(raw).ok()?;
    let modifiers = [
        (binding.control, Modifier::Ctrl),
        (binding.alt, Modifier::Alt),
        (binding.logo, Modifier::Super),
        (binding.shift, Modifier::Shift),
    ]
    .into_iter()
    .filter_map(|(held, modifier)| held.then_some(modifier))
    .collect();
    let key = match binding.key {
        ShortcutKey::Character(ch) => Key::Character(ch.to_string().into()),
        ShortcutKey::ArrowLeft => Key::Named(Named::ArrowLeft),
        ShortcutKey::ArrowRight => Key::Named(Named::ArrowRight),
        ShortcutKey::ArrowUp => Key::Named(Named::ArrowUp),
        ShortcutKey::ArrowDown => Key::Named(Named::ArrowDown),
        ShortcutKey::Tab => Key::Named(Named::Tab),
        ShortcutKey::Space => Key::Character(" ".into()),
        ShortcutKey::PageUp => Key::Named(Named::PageUp),
        ShortcutKey::PageDown => Key::Named(Named::PageDown),
        ShortcutKey::Function(number) => Key::Named(match number {
            1 => Named::F1,
            2 => Named::F2,
            3 => Named::F3,
            4 => Named::F4,
            5 => Named::F5,
            6 => Named::F6,
            7 => Named::F7,
            8 => Named::F8,
            9 => Named::F9,
            10 => Named::F10,
            11 => Named::F11,
            12 => Named::F12,
            _ => return None,
        }),
    };
    Some(KeyBind { modifiers, key })
}

impl FocusedPane {
    /// The pane as shortcuts see it with the keyboard at `keyboard`: a
    /// terminal keeps no key while something beside it has them.
    #[must_use]
    pub fn with_keyboard(self, keyboard: KeyboardPlace) -> Self {
        match self {
            Self::Terminal { keeps_shell_keys } => Self::Terminal {
                keeps_shell_keys: keeps_shell_keys && keyboard == KeyboardPlace::Pane,
            },
            other => other,
        }
    }
}

/// The chords that run `action` while `focused` has the keyboard: every
/// configured one, except in a terminal that keeps the keys shells use. There
/// an action still on its default chords gives up those in [`SHELL_CHORDS`];
/// one whose chords someone changed keeps them all.
pub fn shortcut_keys_in(
    action: GlobalShortcut,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
) -> Cow<'_, [String]> {
    let keys = shortcut_keys(action, shortcuts);
    if focused
        != (FocusedPane::Terminal {
            keeps_shell_keys: true,
        })
    {
        return Cow::Borrowed(keys);
    }
    let given_up: &[&str] = match action {
        GlobalShortcut::FindInPane if finds_with_terminal_chord(shortcuts) => {
            return Cow::Owned(vec![FIND_IN_TERMINAL.to_owned()]);
        }
        GlobalShortcut::FocusProjectSearch if finds_with_terminal_chord(shortcuts) => {
            &[FIND_IN_TERMINAL]
        }
        _ => &SHELL_CHORDS,
    };
    if !keys.iter().any(|chord| binds_any(chord, given_up)) || !on_default(action, shortcuts) {
        return Cow::Borrowed(keys);
    }
    keys.iter()
        .filter(|chord| !binds_any(chord, given_up))
        .cloned()
        .collect()
}

fn binds_any(chord: &str, chords: &[&str]) -> bool {
    parse_shortcut(chord).is_ok_and(|binding| {
        chords
            .iter()
            .any(|other| parse_shortcut(other) == Ok(binding))
    })
}

/// Whether `action` is bound to exactly its default chords, in any order or
/// spelling.
fn on_default(action: GlobalShortcut, shortcuts: &KeyboardShortcuts) -> bool {
    static DEFAULTS: LazyLock<KeyboardShortcuts> = LazyLock::new(KeyboardShortcuts::default);
    let parsed = |shortcuts| -> Vec<_> {
        shortcut_keys(action, shortcuts)
            .iter()
            .map(|chord| parse_shortcut(chord))
            .collect()
    };
    let (keys, defaults) = (parsed(shortcuts), parsed(&DEFAULTS));
    keys.len() == defaults.len() && keys.iter().all(|key| defaults.contains(key))
}

/// Whether [`FIND_IN_TERMINAL`] finds in a terminal that keeps the keys
/// shells use: finding is on its default, which such a terminal keeps, and
/// nobody chose that chord for something else.
fn finds_with_terminal_chord(shortcuts: &KeyboardShortcuts) -> bool {
    on_default(GlobalShortcut::FindInPane, shortcuts)
        && shortcut_keys(GlobalShortcut::FindInPane, shortcuts)
            .iter()
            .all(|chord| binds_any(chord, &SHELL_CHORDS))
        && GLOBAL_SHORTCUT_DESCRIPTORS.iter().all(|descriptor| {
            (descriptor.action == GlobalShortcut::FocusProjectSearch
                && on_default(descriptor.action, shortcuts))
                || !shortcut_keys(descriptor.action, shortcuts)
                    .iter()
                    .any(|chord| binds_any(chord, &[FIND_IN_TERMINAL]))
        })
}

/// The chords bound to `action`, in the one-line form the settings pane
/// reads back.
pub fn shortcut_chords(action: GlobalShortcut, shortcuts: &KeyboardShortcuts) -> String {
    format_chords(shortcut_keys(action, shortcuts))
}

/// The tooltip of a control that runs `action`: the action's name, with the
/// first chord bound to it as key caps. An unbound action shows no keys.
pub fn shortcut_tooltip(
    action: GlobalShortcut,
    shortcuts: &KeyboardShortcuts,
) -> crate::interaction::RichTip<'static> {
    shortcut_tooltip_named(action, shortcuts, shortcut_descriptor(action).label)
}

/// [`shortcut_tooltip`] under a name of the control's own, such as "Stop
/// dictating" for the chord that starts and stops dictation.
pub fn shortcut_tooltip_named(
    action: GlobalShortcut,
    shortcuts: &KeyboardShortcuts,
    label: impl Into<std::borrow::Cow<'static, str>>,
) -> crate::interaction::RichTip<'static> {
    crate::interaction::RichTip::new(label).shortcut_maybe(primary_shortcut(action, shortcuts))
}

/// The chord a tooltip shows for `action`: the first one bound to it.
pub fn primary_shortcut(action: GlobalShortcut, shortcuts: &KeyboardShortcuts) -> Option<String> {
    shortcut_keys(bound_action(action, shortcuts), shortcuts)
        .first()
        .cloned()
}

/// The shortcut whose chords to show for `action`. Candidates has two; with
/// the first unbound, the second is the one that opens it.
pub fn bound_action(action: GlobalShortcut, shortcuts: &KeyboardShortcuts) -> GlobalShortcut {
    match action {
        GlobalShortcut::OpenCandidates if shortcut_keys(action, shortcuts).is_empty() => {
            GlobalShortcut::OpenWorktrees
        }
        action => action,
    }
}

#[derive(Debug, Default)]
pub struct FrameClock {
    last: Option<Instant>,
}

impl FrameClock {
    pub fn elapsed(&mut self, frame: Instant) -> Option<Duration> {
        let Some(previous) = self.last else {
            self.last = Some(frame);
            return None;
        };
        let elapsed = frame.checked_duration_since(previous)?;
        self.last = Some(frame);
        // Occluded Wayland windows can receive frames only once per second.
        // Bound catch-up work without starving their animations indefinitely.
        Some(elapsed.min(Duration::from_millis(250)))
    }

    /// The frame this clock last advanced to.
    ///
    /// The shell re-runs the whole update-and-layout pass for one
    /// `RedrawRequested` while any pass publishes a message, rebuilding the
    /// view in between, so a view that read the wall clock would measure a
    /// different animation on every pass and never settle. Animated geometry
    /// reads the frame instead, which makes the view a function of the frame.
    pub fn frame(&self) -> Option<Instant> {
        self.last
    }

    /// Measures the next frame from `now`, the moment an animation began.
    ///
    /// A clock with no frame behind it spends its first one finding out when
    /// it is, so an animation started on an unset clock stood still for a
    /// frame before moving. Started here, that frame advances it by the time
    /// that has really passed since the input that began it.
    pub fn start(&mut self, now: Instant) {
        self.last = Some(now);
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// What a card needs to know about itself to render.
///
/// The card's widget identities are deliberately absent: they are stable per
/// card for the app's whole lifetime, so rebuilding them here would allocate
/// once per mounted card per frame. The owner passes them in instead.
#[derive(Debug, Clone, Copy)]
pub struct CardViewContext {
    pub id: CardId,
    pub focused: bool,
}

/// What the ids of panes begin with; the pane follows.
pub(crate) const CARD_ID: &str = "cagents-workspace-card-";

pub fn card_widget_id(id: CardId) -> widget::Id {
    widget::Id::new(format!("{CARD_ID}{id}"))
}

pub fn card_focus_id(id: CardId) -> widget::Id {
    widget::Id::new(format!("{CARD_ID}{id}-focus"))
}

pub fn animation_frames<Message, F>(app_window: window::Id, map: F) -> Subscription<Message>
where
    Message: Send + 'static,
    F: Fn(Instant) -> Message + Send + Clone + 'static,
{
    fn matching_window(
        (expected, (actual, instant)): (window::Id, (window::Id, Instant)),
    ) -> Option<Instant> {
        (expected == actual).then_some(instant)
    }

    window::frames()
        .with(app_window)
        .filter_map(matching_window)
        .map(map)
}

pub fn scroll_to<Message: 'static>(id: widget::Id, offset: f32) -> Task<Message> {
    widget::scrollable::scroll_to(
        id,
        widget::scrollable::AbsoluteOffset {
            x: Some(offset.max(0.0)),
            y: None,
        },
    )
}

pub fn focus_card<Message: 'static>(id: CardId) -> Task<Message> {
    widget::operation::focus(card_focus_id(id))
}

/// Complete a loading pane's focus handoff without taking focus from a
/// control the user chose while the content was arriving.
pub fn focus_after_loading<Message: Send + 'static>(
    placeholder: widget::Id,
    target: widget::Id,
) -> Task<Message> {
    focus_loading_control(placeholder, target, false)
}

/// Hand over focus only when the previous control currently owns it.
pub fn handoff_focus<Message: Send + 'static>(
    previous: widget::Id,
    target: widget::Id,
) -> Task<Message> {
    focus_loading_control(previous, target, true)
}

fn focus_loading_control<Message: Send + 'static>(
    placeholder: widget::Id,
    target: widget::Id,
    require_placeholder: bool,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome};
    use cosmic::iced::core::id::IdEq;
    struct Restore {
        foreign_focus: bool,
        placeholder_focused: bool,
        require_placeholder: bool,
        target_present: bool,
        placeholder: widget::Id,
        target: widget::Id,
    }
    struct FocusLoaded(widget::Id);
    impl<Message: Send + 'static> Operation<Message> for FocusLoaded {
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if id.is_some_and(|id| IdEq::eq(&id.0, &self.0.0)) {
                state.focus();
            } else if state.is_focused() {
                // Unfocusing a fresh, already unfocused editor can publish
                // ClearSelection. A loading handoff must retain its cursor.
                state.unfocus();
            }
        }
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            operate(self);
        }
    }
    impl<Message: Send + 'static> Operation<Message> for Restore {
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.target_present |= id.is_some_and(|id| IdEq::eq(&id.0, &self.target.0));
            if state.is_focused() {
                if id.is_some_and(|id| IdEq::eq(&id.0, &self.placeholder.0)) {
                    self.placeholder_focused = true;
                } else {
                    self.foreign_focus = true;
                }
            }
        }
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            operate(self);
        }
        fn finish(&self) -> Outcome<Message> {
            if !self.target_present
                || self.foreign_focus
                || (self.require_placeholder && !self.placeholder_focused)
            {
                Outcome::None
            } else {
                Outcome::Chain(Box::new(FocusLoaded(self.target.clone())))
            }
        }
    }
    cosmic::iced::advanced::widget::operate(Restore {
        foreign_focus: false,
        placeholder_focused: false,
        require_placeholder,
        target_present: false,
        placeholder,
        target,
    })
}

/// End-of-strip navigation returns the keyboard from chrome without taking
/// it from a find bar, composer, or other control already inside the pane.
pub fn focus_card_if_outside<Message: Send + 'static>(
    container: widget::Id,
    target: widget::Id,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};

    struct Restore {
        query: Box<dyn Operation<focusable::Count>>,
        target: widget::Id,
    }

    impl<Message: Send + 'static> Operation<Message> for Restore {
        fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
            self.query.container(id, bounds);
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.query.focusable(id, bounds, state);
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            self.query.traverse(&mut |query| {
                operate(&mut operation::black_box(query));
            });
        }

        fn finish(&self) -> Outcome<Message> {
            match self.query.finish() {
                Outcome::Some(count) if count.total > 0 && count.focused.is_none() => {
                    Outcome::Chain(Box::new(focusable::focus(self.target.clone())))
                }
                // An unmounted pane has no controls: do not blur the window
                // by targeting an input that has not been rendered yet.
                _ => Outcome::None,
            }
        }
    }

    cosmic::iced::advanced::widget::operate(Restore {
        query: Box::new(operation::scoped(container, focusable::count())),
        target,
    })
}

/// Gives the keyboard to the first control Tab stops on inside `container`, or
/// to `chosen` there if one is given, where a reader on the keyboard goes on
/// from, or to `fallback` while there is none there. It is scrolled into view. A control inside that has the keyboard
/// already keeps it.
pub fn focus_first_within<Message: Send + 'static>(
    container: widget::Id,
    chosen: Option<widget::Id>,
    fallback: widget::Id,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
    use cosmic::iced::core::id::IdEq;

    /// Looks for a stop in the container, and then, walked again, focuses it.
    #[derive(Clone)]
    struct Enter {
        container: widget::Id,
        chosen: Option<widget::Id>,
        fallback: widget::Id,
        /// The next traversal enters the container.
        entering: bool,
        within: bool,
        /// Something inside has the keyboard.
        held: bool,
        /// A stop was found inside.
        found: bool,
        /// The second walk, which moves the keyboard.
        moving: bool,
    }

    impl<Message: Send + 'static> Operation<Message> for Enter {
        fn container(&mut self, id: Option<&widget::Id>, _bounds: Rectangle) {
            self.entering = !self.within && id.is_some_and(|id| IdEq::eq(&id.0, &self.container.0));
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            let wanted = self
                .chosen
                .as_ref()
                .is_none_or(|chosen| id.is_some_and(|id| IdEq::eq(&id.0, &chosen.0)));
            let first = self.within && !self.found && wanted && state.is_focus_stop();
            self.found |= first;
            if self.moving {
                if first {
                    state.focus();
                } else if state.is_focused() {
                    state.unfocus();
                }
            } else {
                self.held |= self.within && state.is_focused();
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            let entered = std::mem::take(&mut self.entering);
            self.within |= entered;
            operate(self);
            if entered {
                self.within = false;
            }
        }

        fn finish(&self) -> Outcome<Message> {
            if self.moving {
                Outcome::Chain(Box::new(crate::interaction::revealing_focused::<Message>()))
            } else if self.held {
                Outcome::None
            } else if self.found {
                Outcome::Chain(Box::new(Self {
                    found: false,
                    moving: true,
                    ..self.clone()
                }))
            } else {
                Outcome::Chain(Box::new(focusable::focus(self.fallback.clone())))
            }
        }
    }

    cosmic::iced::advanced::widget::operate(Enter {
        container,
        chosen,
        fallback,
        entering: false,
        within: false,
        held: false,
        found: false,
        moving: false,
    })
}

/// Which of `panes`, each with the container its content is in, the keyboard
/// is in and where: [`WorkspaceViewportEvent::KeyboardStepped`] once Tab has
/// moved it, or nothing while it is outside them all, as in the sidebar or a
/// menu drawn over the window.
pub fn keyboard_pane(panes: Vec<(CardId, widget::Id)>) -> Task<WorkspaceViewportEvent> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome};
    use cosmic::iced::core::id::IdEq;

    struct Find {
        panes: Vec<(CardId, widget::Id)>,
        /// The pane the next traversal enters.
        entering: Option<(CardId, Rectangle)>,
        /// The pane being walked.
        within: Option<(CardId, Rectangle)>,
        found: Option<WorkspaceViewportEvent>,
    }

    impl Operation<WorkspaceViewportEvent> for Find {
        fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
            self.entering = id.filter(|_| self.within.is_none()).and_then(|id| {
                self.panes
                    .iter()
                    .find(|(_, container)| IdEq::eq(&id.0, &container.0))
                    .map(|(card, _)| (*card, bounds))
            });
        }

        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if let Some((card, pane)) = self.within
                && state.is_focused()
            {
                let across = |x: f32| (x - pane.x).clamp(0.0, pane.width);
                self.found = Some(WorkspaceViewportEvent::KeyboardStepped {
                    card,
                    from: across(bounds.x),
                    to: across(bounds.x + bounds.width),
                });
            }
        }

        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn Operation<WorkspaceViewportEvent>),
        ) {
            let entered = self.entering.take();
            if entered.is_some() {
                self.within = entered;
            }
            operate(self);
            if entered.is_some() {
                self.within = None;
            }
        }

        fn finish(&self) -> Outcome<WorkspaceViewportEvent> {
            self.found.map_or(Outcome::None, Outcome::Some)
        }
    }

    cosmic::iced::advanced::widget::operate(Find {
        panes,
        entering: None,
        within: None,
        found: None,
    })
}

/// Returns the keyboard to `target` where it is still drawn, and to
/// `fallback` where it is not, as closing a panel returns it to the
/// control that opened it, which may since have gone.
pub fn focus_or<Message: Send + 'static>(
    target: widget::Id,
    fallback: widget::Id,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{Outcome, focusable};
    use cosmic::iced::core::id::IdEq;

    struct Find {
        target: widget::Id,
        fallback: widget::Id,
        present: bool,
    }

    impl<Message: Send + 'static> Operation<Message> for Find {
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            _state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
        ) {
            self.present |= id.is_some_and(|id| IdEq::eq(&id.0, &self.target.0));
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            operate(self);
        }

        fn finish(&self) -> Outcome<Message> {
            let to = if self.present {
                &self.target
            } else {
                &self.fallback
            };
            Outcome::Chain(Box::new(focusable::focus(to.clone())))
        }
    }

    cosmic::iced::advanced::widget::operate(Find {
        target,
        fallback,
        present: false,
    })
}

/// Asks whether the keyboard may move on to `target`, which was drawn after
/// the pane it is in had been given the keyboard. Yields `free` where nothing
/// but `given`, the controls that stood in for it, has the keyboard, and
/// `held` where the reader has put it somewhere else since. Yields nothing
/// until `target` is in the widget tree.
pub fn offer_focus<Message: Clone + Send + 'static>(
    given: [widget::Id; 2],
    target: widget::Id,
    free: Message,
    held: Message,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome};
    use cosmic::iced::core::id::IdEq;

    struct Offer<Message> {
        given: [widget::Id; 2],
        target: widget::Id,
        target_mounted: bool,
        taken: bool,
        free: Message,
        held: Message,
    }

    impl<Message: Clone + Send + 'static> Operation<Message> for Offer<Message> {
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.target_mounted |= id.is_some_and(|id| IdEq::eq(&id.0, &self.target.0));
            self.taken |= state.is_focused()
                && !id.is_some_and(|id| self.given.iter().any(|given| IdEq::eq(&id.0, &given.0)));
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            operate(self);
        }

        fn finish(&self) -> Outcome<Message> {
            if self.taken {
                Outcome::Some(self.held.clone())
            } else if self.target_mounted {
                Outcome::Some(self.free.clone())
            } else {
                Outcome::None
            }
        }
    }

    cosmic::iced::advanced::widget::operate(Offer {
        given,
        target,
        target_mounted: false,
        taken: false,
        free,
        held,
    })
}

/// Hover activation hands the keyboard to the pane under the pointer, but
/// only from somewhere inside `panes` or from nowhere: a field outside them,
/// such as sidebar search, keeps what is being typed into it. `panes` are
/// the strip and its tabs, as a pane without a control of its own to type
/// in, such as a browser, holds the keyboard by its tab.
/// Nothing happens while `target` is not in the widget tree, because a focus
/// operation that finds no target blurs every widget instead.
///
/// When such a field keeps the keyboard the task yields `held_outside`, so
/// the caller knows typing that follows is not meant for the pane. A caller
/// that must prepare the target first can receive `before_focus` and call
/// again after that preparation, checking the actual widget focus again.
pub fn focus_unless_held_outside<Message: Clone + Send + 'static>(
    panes: [widget::Id; 2],
    target: widget::Id,
    held_outside: Option<Message>,
    before_focus: Option<Message>,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
    use cosmic::iced::core::id::IdEq;

    struct Probe<Message> {
        panes: [widget::Id; 2],
        target: widget::Id,
        current: Option<widget::Id>,
        inside: bool,
        held_outside: bool,
        target_mounted: bool,
        report: Option<Message>,
        before_focus: Option<Message>,
    }

    impl<Message: Clone + Send + 'static> Operation<Message> for Probe<Message> {
        fn container(&mut self, id: Option<&widget::Id>, _bounds: Rectangle) {
            self.current = id.cloned();
        }

        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            _content_bounds: Rectangle,
            _translation: Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            self.current = id.cloned();
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.target_mounted |= id.is_some_and(|id| IdEq::eq(&id.0, &self.target.0));
            // Rendered text that was clicked, which no keyboard reaches by
            // Tab, holds Ctrl+A and Ctrl+C but not the keyboard.
            self.held_outside |= !self.inside && state.is_focused() && state.is_focus_stop();
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            let entering = !self.inside
                && self
                    .current
                    .as_ref()
                    .is_some_and(|id| self.panes.iter().any(|pane| IdEq::eq(&id.0, &pane.0)));
            self.current = None;
            self.inside |= entering;
            operate(self);
            if entering {
                self.inside = false;
            }
        }

        fn finish(&self) -> Outcome<Message> {
            if self.held_outside {
                self.report.clone().map_or(Outcome::None, Outcome::Some)
            } else if self.target_mounted {
                self.before_focus.clone().map_or_else(
                    || Outcome::Chain(Box::new(focusable::focus(self.target.clone()))),
                    Outcome::Some,
                )
            } else {
                Outcome::None
            }
        }
    }

    cosmic::iced::advanced::widget::operate(Probe {
        panes,
        target,
        current: None,
        inside: false,
        held_outside: false,
        target_mounted: false,
        report: held_outside,
        before_focus,
    })
}

/// Returns the keyboard to `target` when no widget in the window holds it,
/// as after the window is activated with nothing focused. A control that
/// kept focus while the window was away keeps it.
pub fn focus_if_unheld<Message: Clone + Send + 'static>(target: widget::Id) -> Task<Message> {
    focus_if_unheld_or(target, None)
}

/// As [`focus_if_unheld`], and tells `held_elsewhere` when a control other
/// than `target` keeps the keyboard.
pub fn focus_if_unheld_or<Message: Clone + Send + 'static>(
    target: widget::Id,
    held_elsewhere: Option<Message>,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
    use cosmic::iced::core::id::IdEq;

    struct Probe<Message> {
        target: widget::Id,
        held: bool,
        held_elsewhere: bool,
        target_mounted: bool,
        report: Option<Message>,
    }

    impl<Message: Clone + Send + 'static> Operation<Message> for Probe<Message> {
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            let target = id.is_some_and(|id| IdEq::eq(&id.0, &self.target.0));
            self.target_mounted |= target;
            self.held |= state.is_focused();
            self.held_elsewhere |= !target && state.is_focused();
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            operate(self);
        }

        fn finish(&self) -> Outcome<Message> {
            if self.target_mounted && !self.held {
                Outcome::Chain(Box::new(focusable::focus(self.target.clone())))
            } else if self.held_elsewhere {
                self.report.clone().map_or(Outcome::None, Outcome::Some)
            } else {
                Outcome::None
            }
        }
    }

    cosmic::iced::advanced::widget::operate(Probe {
        target,
        held: false,
        held_elsewhere: false,
        target_mounted: false,
        report: held_elsewhere,
    })
}

/// What [`leave_focused_container`] does when keyboard focus is inside one of
/// its closing containers.
#[derive(Clone, Debug)]
pub enum ContainerExit<Message> {
    /// Focus `target` directly in the same frame, without changing which pane
    /// is focused in the workspace.
    Focus(widget::Id),
    /// Emit `message` so the application can focus the pane and hand it the
    /// keyboard.
    Notify(Message),
}

/// Moves keyboard focus out of whichever closing container in `containers`
/// currently holds it, leaving focus alone when another control in the window
/// holds it.
///
/// Each entry pairs a container's [`widget::Id`] with what to do when a
/// focusable descendant inside it holds the keyboard: either focus another
/// control directly, or report a message to the application. When no widget in
/// the window holds focus (for example, after clicking a toolbar button blurred
/// a text field inside the closing container) and `unheld_fallback` is mounted,
/// focus moves to `unheld_fallback`.
pub fn leave_focused_container<Message: Clone + Send + 'static>(
    containers: Vec<(widget::Id, ContainerExit<Message>)>,
    unheld_fallback: Option<widget::Id>,
) -> Task<Message> {
    use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
    use cosmic::iced::core::id::IdEq;

    if containers.is_empty() {
        return Task::none();
    }

    struct Probe<Message> {
        containers: Vec<(widget::Id, ContainerExit<Message>)>,
        unheld_fallback: Option<widget::Id>,
        entering: Option<usize>,
        within: Option<usize>,
        found: Option<usize>,
        any_focused: bool,
        fallback_mounted: bool,
    }

    impl<Message: Clone + Send + 'static> Operation<Message> for Probe<Message> {
        fn container(&mut self, id: Option<&widget::Id>, _bounds: Rectangle) {
            self.entering = id.filter(|_| self.within.is_none()).and_then(|id| {
                self.containers
                    .iter()
                    .position(|(container, _)| IdEq::eq(&id.0, &container.0))
            });
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if let Some(fallback) = &self.unheld_fallback
                && id.is_some_and(|id| IdEq::eq(&id.0, &fallback.0))
            {
                self.fallback_mounted = true;
            }
            if state.is_focused() {
                self.any_focused = true;
                if self.found.is_none()
                    && let Some(index) = self.within
                {
                    self.found = Some(index);
                }
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            let entered = self.entering.take();
            if entered.is_some() {
                self.within = entered;
            }
            operate(self);
            if entered.is_some() {
                self.within = None;
            }
        }

        fn finish(&self) -> Outcome<Message> {
            match self.found.map(|index| &self.containers[index].1) {
                Some(ContainerExit::Focus(target)) => {
                    Outcome::Chain(Box::new(focusable::focus(target.clone())))
                }
                Some(ContainerExit::Notify(message)) => Outcome::Some(message.clone()),
                None if !self.any_focused && self.fallback_mounted => self
                    .unheld_fallback
                    .as_ref()
                    .map_or(Outcome::None, |target| {
                        Outcome::Chain(Box::new(focusable::focus(target.clone())))
                    }),
                None => Outcome::None,
            }
        }
    }

    cosmic::iced::advanced::widget::operate(Probe {
        containers,
        unheld_fallback,
        entering: None,
        within: None,
        found: None,
        any_focused: false,
        fallback_mounted: false,
    })
}

pub fn focus_handoff<Message, F>(
    handoff: FocusHandoff,
    toolbar_focus_id: widget::Id,
    card_focus: F,
) -> Task<Message>
where
    Message: Send + 'static,
    F: FnOnce(CardId) -> widget::Id,
{
    match handoff.target {
        FocusTarget::Card(id) => widget::operation::focus(card_focus(id)),
        FocusTarget::WorkspaceToolbar => widget::operation::focus(toolbar_focus_id),
        FocusTarget::Unchanged => Task::none(),
    }
}

pub fn focus_handoff_then<Message, F>(
    handoff: FocusHandoff,
    toolbar_focus_id: widget::Id,
    card_focus: F,
    after_focus: Message,
) -> Task<Message>
where
    Message: Send + 'static,
    F: FnOnce(CardId) -> widget::Id,
{
    focus_handoff(handoff, toolbar_focus_id, card_focus).chain(Task::done(after_focus))
}

/// The action a key press triggers among shortcuts whose scope applies to the
/// focused pane.
pub fn global_shortcut(
    event: &keyboard::Event,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
) -> Option<GlobalShortcut> {
    let keyboard::Event::KeyPressed { repeat, .. } = event else {
        return None;
    };
    let descriptor = global_shortcut_event_descriptor(event, shortcuts, focused)?;
    (!*repeat || descriptor.repeatable).then_some(descriptor.action)
}

/// The workspace command `event` presses in the focused pane, a repeat
/// included.
pub fn pressed_shortcut(
    event: &keyboard::Event,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
) -> Option<GlobalShortcut> {
    global_shortcut_event_descriptor(event, shortcuts, focused).map(|descriptor| descriptor.action)
}

fn global_shortcut_event_descriptor(
    event: &keyboard::Event,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
) -> Option<&'static ShortcutDescriptor> {
    let keyboard::Event::KeyPressed {
        key,
        modified_key,
        physical_key,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    // Try every eligible base-key binding before considering the symbol
    // produced by Shift (for example 1 versus !).
    global_shortcut_descriptor(key, *physical_key, *modifiers, shortcuts, focused).or_else(|| {
        if modified_key == key {
            return None;
        }
        global_shortcut_descriptor(modified_key, *physical_key, *modifiers, shortcuts, focused)
    })
}

/// Whether a press matches a workspace chord in the focused pane, including
/// repeats of chords whose commands run only on the initial press.
pub fn is_global_shortcut_press(
    event: &keyboard::Event,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
) -> bool {
    is_offered_shortcut_press(event, shortcuts, focused, ShortcutSet::EMPTY)
}

/// [`is_global_shortcut_press`], but not for a shortcut in `withheld`.
pub fn is_offered_shortcut_press(
    event: &keyboard::Event,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
    withheld: ShortcutSet,
) -> bool {
    let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
        return false;
    };
    crate::tab_history::is_chord(key, *modifiers)
        || global_shortcut_event_descriptor(event, shortcuts, focused)
            .is_some_and(|descriptor| !withheld.contains(descriptor.action))
}

fn global_shortcut_descriptor(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    shortcuts: &KeyboardShortcuts,
    focused: FocusedPane,
) -> Option<&'static ShortcutDescriptor> {
    GLOBAL_SHORTCUT_DESCRIPTORS.iter().find(|descriptor| {
        descriptor.scope.applies_to(focused)
            && shortcut_keys_in(descriptor.action, shortcuts, focused)
                .iter()
                .any(|chord| {
                    parse_shortcut(chord).is_ok_and(|binding| {
                        shortcut_matches(binding, key, physical_key, modifiers)
                    })
                })
    })
}

fn shortcut_matches(
    binding: ShortcutBinding,
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> bool {
    // Read flag by flag, so a lock modifier the user happens to be holding is
    // simply not consulted.
    binding.control == modifiers.control()
        && binding.alt == modifiers.alt()
        && binding.shift == modifiers.shift()
        && binding.logo == modifiers.logo()
        && match binding.key {
            ShortcutKey::Character(expected) if expected.is_ascii_digit() => {
                physical_digit(physical_key) == Some(expected)
            }
            ShortcutKey::Character(expected) => {
                latin_key(key, physical_key).and_then(crate::settings::normalize_shortcut_character)
                    == Some(expected)
            }
            ShortcutKey::ArrowLeft => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::ArrowLeft)
            ),
            ShortcutKey::ArrowRight => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::ArrowRight)
            ),
            ShortcutKey::ArrowUp => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::ArrowUp)
            ),
            ShortcutKey::ArrowDown => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::ArrowDown)
            ),
            ShortcutKey::Tab => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::Tab)
            ),
            // The space bar arrives as the character it types.
            ShortcutKey::Space => key.as_ref() == keyboard::Key::Character(" "),
            ShortcutKey::PageUp => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::PageUp)
            ),
            ShortcutKey::PageDown => matches!(
                key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::PageDown)
            ),
            ShortcutKey::Function(number) => {
                use keyboard::key::Named;
                let keys = [
                    Named::F1,
                    Named::F2,
                    Named::F3,
                    Named::F4,
                    Named::F5,
                    Named::F6,
                    Named::F7,
                    Named::F8,
                    Named::F9,
                    Named::F10,
                    Named::F11,
                    Named::F12,
                ];
                keys.get(usize::from(number).saturating_sub(1))
                    .is_some_and(|expected| key.as_ref() == keyboard::Key::Named(*expected))
            }
        }
}

/// A character chord that this physical event can actually dispatch. Number
/// bindings use the number row even when Shift changes the logical character.
pub fn recordable_shortcut_character(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
) -> Option<char> {
    physical_digit(physical_key).or_else(|| {
        // A logical numpad digit cannot trigger a number-row binding.
        latin_key(key, physical_key)
            .and_then(crate::settings::normalize_shortcut_character)
            .filter(|character| !character.is_ascii_digit())
    })
}

/// Whether a chord is one a text editor owns, pressed in a pane that can hold
/// one, or while a control beside the panes has the keyboard: undo or redo
/// (primary+Z, primary+Shift+Z, primary+Y) or Select All
/// (primary+A), the primary modifier being Ctrl on Linux and Cmd on macOS, in
/// a chat's message editor, a review comment, a file being edited.
///
/// The pane's content sees such a chord before the workspace does: the
/// focused editor takes it, and the workspace's action bound to the same
/// chord, such as reopening a closed pane on primary+Shift+Z or one the user
/// put on primary+A, runs only when nothing there took it
/// ([`deferred_shortcut_taken`]). A terminal and a browser page are left out
/// unless `keyboard` is elsewhere: each takes every key for its program, so
/// the chord would never reach the workspace.
pub(crate) fn defers_to_focused_editor(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    focused: FocusedPane,
    keyboard: KeyboardPlace,
) -> bool {
    (keyboard != KeyboardPlace::Pane
        || !matches!(
            focused,
            FocusedPane::Terminal { .. } | FocusedPane::Browser { .. } | FocusedPane::None
        ))
        && crate::settings::primary_alone(modifiers.control(), modifiers.alt(), modifiers.logo())
        && match latin_key(key, physical_key) {
            Some('z') => true,
            Some('y' | 'a') => !modifiers.shift(),
            _ => false,
        }
}

/// Whether the pane's content took a chord the workspace left to it first
/// ([`defers_to_focused_editor`]), so the workspace's own action for that
/// chord does not also run. A text field in the sidebar or an inspector keeps
/// such a chord even when it has nothing to do for it.
pub fn deferred_shortcut_taken(
    event: &keyboard::Event,
    captured: bool,
    focused: FocusedPane,
    keyboard: KeyboardPlace,
) -> bool {
    match event {
        keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            ..
        } => {
            (captured || keyboard.in_field())
                && defers_to_focused_editor(key, *physical_key, *modifiers, focused, keyboard)
        }
        _ => false,
    }
}

pub fn is_shortcut_number_row(physical_key: keyboard::key::Physical) -> bool {
    physical_digit(physical_key).is_some()
}

fn physical_digit(physical_key: keyboard::key::Physical) -> Option<char> {
    use keyboard::key::Code;

    let keyboard::key::Physical::Code(code) = physical_key else {
        return None;
    };
    match code {
        Code::Digit0 => Some('0'),
        Code::Digit1 => Some('1'),
        Code::Digit2 => Some('2'),
        Code::Digit3 => Some('3'),
        Code::Digit4 => Some('4'),
        Code::Digit5 => Some('5'),
        Code::Digit6 => Some('6'),
        Code::Digit7 => Some('7'),
        Code::Digit8 => Some('8'),
        Code::Digit9 => Some('9'),
        _ => None,
    }
}

/// Matches a parsed chord against a keyboard event using the product's one
/// chord grammar.
///
/// `ceditor` builds on this crate and shares [`parse_shortcut`]'s grammar, so
/// it has to share the matcher too: a forked matcher made the same configured
/// chord fire on a different physical key in each shell, and digit chords the
/// parser accepts never fired at all without the physical-digit fallback.
#[must_use]
pub fn shortcut_event_matches(binding: ShortcutBinding, event: &keyboard::Event) -> bool {
    matches!(event, keyboard::Event::KeyPressed { repeat: false, .. })
        && shortcut_press_matches(binding, event)
}

/// A held shortcut must stay reserved even when its action only runs once.
pub(crate) fn shortcut_press_matches(binding: ShortcutBinding, event: &keyboard::Event) -> bool {
    let keyboard::Event::KeyPressed {
        key,
        modified_key,
        physical_key,
        modifiers,
        ..
    } = event
    else {
        return false;
    };
    shortcut_matches(binding, key, *physical_key, *modifiers)
        || (modified_key != key
            && shortcut_matches(binding, modified_key, *physical_key, *modifiers))
}

/// Matches the unmodified/native physical form of a pressed chord. Dispatchers
/// with several actions should prefer these matches across their action list
/// before trying [`shortcut_event_matches`]'s modified-symbol fallback.
#[must_use]
pub fn shortcut_event_matches_unmodified(
    binding: ShortcutBinding,
    event: &keyboard::Event,
) -> bool {
    let keyboard::Event::KeyPressed {
        key,
        physical_key,
        modifiers,
        repeat: false,
        ..
    } = event
    else {
        return false;
    };
    shortcut_matches(binding, key, *physical_key, *modifiers)
}

/// The application's constructors for the events the strip reports, and what
/// the strip asks it about a pane.
pub struct Events<ViewportMessage, ReadsOnScroll, Keeps> {
    /// Scroll offsets and width changes, which the owner applies to the
    /// workspace so the next frame's projection matches what was drawn.
    pub viewport: ViewportMessage,
    /// Whether scrolling a pane's content tells the owner anything, so the
    /// wheel publishes [`WorkspaceViewportEvent::PointerScrolled`] only for
    /// those panes rather than on every turn over any pane.
    pub reads_on_scroll: ReadsOnScroll,
    /// The pane whose [`WorkspaceViewportEvent::PointerRested`] the owner
    /// wants: one holding focus only because the pointer entered it, and not
    /// yet rested on. No other pane reports a rest, which would change
    /// nothing.
    pub rests_on: Option<CardId>,
    /// Configured shortcuts the owner does not offer now, such as an
    /// experiment's while it is off, whose chords reach the panes as if
    /// unbound.
    pub withheld: ShortcutSet,
    /// Whether a pane's widget state is worth its memory while another strip
    /// is shown. A strip that shows such a pane again finds its content laid
    /// out and its text shaped. Asked again after every update, so a pane is
    /// let go as soon as the owner lets go of what it shows.
    pub keeps: Keeps,
}

/// What a card's view produces for [`VirtualStrip`].
///
/// `Live` rebuilds and diffs every frame. `Retained` wraps the card's body in
/// a [`crate::retained_subtree::RetainedSubtree`] keyed by `fingerprint`,
/// keeping `CardSurface`, `id_container`, and any enclosing `ui_trace::region`
/// live outside the retained boundary.
pub enum CardElement<'a, Message> {
    Live(Element<'a, Message>),
    Retained {
        fingerprint: u64,
        build: Box<dyn FnOnce() -> Element<'static, Message> + 'a>,
    },
}

impl<'a, Message: 'static> CardElement<'a, Message> {
    /// Builds a retained card entry that invokes `build` only on initial mount,
    /// when `fingerprint` changes, or on remount after parking.
    pub fn retained(
        fingerprint: u64,
        build: impl FnOnce() -> Element<'static, Message> + 'a,
    ) -> Self {
        Self::Retained {
            fingerprint,
            build: Box::new(build),
        }
    }

    /// Builds a retained card entry whose pure function pointer `build` cannot
    /// capture state outside `props`, so `D: PartialEq` is enforced by the
    /// compiler as the exact invalidation contract.
    pub fn retained_pure<D: PartialEq + 'static>(
        props: D,
        build: fn(&D) -> Element<'static, Message>,
    ) -> Self {
        Self::Live(crate::retained_subtree::view_pure(props, build))
    }

    /// Converts this card entry into its inner widget element.
    pub fn into_element(self) -> Element<'a, Message> {
        match self {
            Self::Live(element) => element,
            Self::Retained { fingerprint, build } => {
                crate::retained_subtree::view(fingerprint, build)
            }
        }
    }

    /// Wraps this card in a [`crate::ui_trace::region`] outside
    /// any retained subtree when UI tracing is active.
    pub fn traced(self, label: &'static str) -> Self {
        if !crate::ui_trace::enabled() {
            return self;
        }
        Self::Live(crate::ui_trace::region(label, self.into_element()))
    }
}

impl<'a, Message> From<Element<'a, Message>> for CardElement<'a, Message> {
    fn from(element: Element<'a, Message>) -> Self {
        Self::Live(element)
    }
}

/// Renders the workspace strip.
///
/// `viewport_width` is the width the strip is laid out against. It is a
/// parameter rather than something this function discovers through
/// `widget::responsive` because that wrapper reports no accessibility nodes,
/// which hid the whole workspace from screen readers; the owner already tracks
/// the width through `Workspace::resize_viewport`.
///
/// `container_id` supplies each card's stable container identity, which
/// scroll-to-card operations address. It is a lookup rather than something this
/// function rebuilds because `widget::Id::new` allocates, and every mounted
/// card would pay that on every redraw; the owner is expected to return a
/// cached clone.
///
/// `input` is the trace the owner's [`crate::input_trace::observe`] keeps for
/// the whole window, which hover activation reads.
pub fn view<'a, Message, BuildCard, ContainerId, ViewportMessage, ReadsOnScroll, Keeps>(
    workspace: &'a Workspace,
    shortcuts: &'a KeyboardShortcuts,
    focused_pane: FocusedPane,
    focus_follows_mouse: bool,
    input: &InputTrace,
    viewport_width: f32,
    scroll_id: widget::Id,
    build_card: BuildCard,
    container_id: ContainerId,
    events: Events<ViewportMessage, ReadsOnScroll, Keeps>,
) -> Element<'a, Message>
where
    Message: Clone + 'static,
    BuildCard: Fn(CardViewContext) -> CardElement<'a, Message> + 'a,
    ContainerId: Fn(CardId) -> widget::Id + 'a,
    ViewportMessage: Fn(WorkspaceViewportEvent) -> Message + Clone + 'a,
    ReadsOnScroll: Fn(CardId) -> bool,
    Keeps: Fn(CardId) -> bool + 'a,
{
    let Events {
        viewport: on_viewport,
        reads_on_scroll,
        rests_on,
        withheld,
        keeps,
    } = events;
    let shelf = Rc::new(RefCell::new(Shelf::default()));
    let projection = workspace.projection(viewport_width);
    let strip =
        VirtualStrip::new(
            &projection,
            Arc::clone(workspace.card_indices()),
            workspace.focused(),
            projection
                .mounted
                .iter()
                .filter_map(|mounted| {
                    let card = workspace.card(mounted.id)?;
                    let focused = workspace.focused() == Some(card.id);
                    let context = CardViewContext {
                        id: card.id,
                        focused,
                    };
                    let content = cosmic::widget::id_container(
                        build_card(context).into_element(),
                        container_id(card.id),
                    );
                    let on_screen = mounted.visibility == VisibilityClass::Visible;
                    Some(VirtualCard {
                        id: card.id,
                        x: mounted.start,
                        width: mounted.width,
                        content_width: mounted.content_width,
                        on_screen,
                        content: CardSurface::new(content)
                            .traced_by(input)
                            .on_screen(on_screen)
                            .on_pointer_focus(
                                on_viewport(WorkspaceViewportEvent::PointerFocused {
                                    card: card.id,
                                    primary: true,
                                }),
                                on_viewport(WorkspaceViewportEvent::PointerFocused {
                                    card: card.id,
                                    primary: false,
                                }),
                            )
                            // The active pane has nothing to gain from an entry.
                            .on_pointer_enter((focus_follows_mouse && !focused).then(|| {
                                on_viewport(WorkspaceViewportEvent::PointerEntered(card.id))
                            }))
                            .on_pointer_rest(
                                (focus_follows_mouse && rests_on == Some(card.id)).then(|| {
                                    on_viewport(WorkspaceViewportEvent::PointerRested(card.id))
                                }),
                            )
                            .on_pointer_scroll(reads_on_scroll(card.id).then(|| {
                                on_viewport(WorkspaceViewportEvent::PointerScrolled(card.id))
                            }))
                            .into(),
                    })
                })
                .collect(),
        )
        .with_shelf(&shelf);
    let on_viewport_for_scroll = on_viewport.clone();
    let scroll_input = Rc::new(Cell::new(false));
    let input_for_scroll = Rc::clone(&scroll_input);
    // Reordering belongs to the tab strip's explicit title handles. A wrapper
    // around pane bodies intercepts Alt drags before terminals can route them
    // to mouse-tracking applications.
    let scrollable = cosmic::widget::scrollable::horizontal(strip)
        .direction(widget::scrollable::Direction::Horizontal(
            widget::scrollable::Scrollbar::hidden(),
        ))
        .id(scroll_id.clone())
        .class(cosmic::style::iced::Scrollable::Minimal)
        .width(Length::Fill)
        .height(Length::Fill)
        .on_scroll(move |viewport| {
            on_viewport_for_scroll(WorkspaceViewportEvent::Scrolled(ViewportSample {
                offset: viewport.absolute_offset().x,
                width: viewport.bounds().width,
                user_input: input_for_scroll.get(),
            }))
        });

    // Scrollable exposes a composite ID that Iced inherits during diff even
    // when its requested ID changes. Key its entire subtree by worktree so
    // programmatic scroll operations cannot keep targeting the departed strip.
    WorkspaceSurface::new(
        // Where the panes are scrolled to is the camera's to say.
        cosmic::widget::id_container(
            crate::interaction::holds_place(scrollable),
            scroll_id.clone(),
        ),
        shortcuts,
        focused_pane,
        viewport_width,
        move |width: f32| on_viewport(WorkspaceViewportEvent::Resized(width)),
    )
    .traced_by(input)
    .with_scroll_input(scroll_input)
    .with_initial_scroll(scroll_id, workspace.camera().offset())
    .with_withheld(withheld)
    .with_shelf(shelf, keeps)
    .into()
}

/// The widget state of panes whose strip is not shown.
///
/// Every strip has a widget tree of its own, which goes when another strip
/// takes its place. Before it does, [`WorkspaceSurface`] puts its panes here,
/// where the next strip finds those it shows as well, and keeps the ones the
/// owner wants kept until a strip shows them again.
#[derive(Default)]
struct Shelf {
    /// Panes of the strip being replaced, which have missed nothing.
    leaving: HashMap<CardId, Tree>,
    /// Panes that have been out of sight.
    kept: HashMap<CardId, Tree>,
}

impl Shelf {
    /// Takes the panes out of `strip`, the content of a [`WorkspaceSurface`].
    fn clear_out(&mut self, strip: &mut Tree) {
        // Iced has the states of named widgets, the strip's own among them.
        reclaim_named_states(strip);
        let mut tree = strip;
        while tree.tag != tree::Tag::of::<VirtualStripState>() {
            let Some(child) = tree.children.first_mut() else {
                return;
            };
            tree = child;
        }
        let state = tree.state.downcast_mut::<VirtualStripState>();
        let mounted = state.mounted.drain(..).zip(tree.children.drain(..));
        // What is open over a pane belongs to where the pane was.
        self.leaving.extend(
            mounted.filter(|(_, pane)| {
                Engagement::of(pane).is_none_or(|engagement| !engagement.covered)
            }),
        );
        self.keep(state.detached.drain());
    }

    /// Keeps those of `panes` in which nothing is going on, since they won't
    /// hear how it ends.
    fn keep(&mut self, panes: impl Iterator<Item = (CardId, Tree)>) {
        self.kept.extend(
            panes.filter(|(_, pane)| Engagement::of(pane).is_none_or(Engagement::has_ended)),
        );
    }

    /// Whether `card` is here and has been out of sight.
    fn returns(&self, card: CardId) -> bool {
        !self.leaving.contains_key(&card) && self.kept.contains_key(&card)
    }

    fn take(&mut self, card: CardId) -> Option<Tree> {
        let kept = self.kept.remove(&card);
        self.leaving.remove(&card).or(kept)
    }
}

struct CardSurface<'a, Message> {
    content: Element<'a, Message>,
    /// Published for a primary press and for any other press.
    on_pointer_focus: Option<(Message, Message)>,
    on_pointer_enter: Option<Message>,
    on_pointer_rest: Option<Message>,
    on_pointer_scroll: Option<Message>,
    input: InputTrace,
    on_screen: bool,
}

impl<'a, Message> CardSurface<'a, Message> {
    fn new(content: impl Into<Element<'a, Message>>) -> Self {
        Self {
            content: content.into(),
            on_pointer_focus: None,
            on_pointer_enter: None,
            on_pointer_rest: None,
            on_pointer_scroll: None,
            input: InputTrace::default(),
            on_screen: false,
        }
    }

    /// Whether the workspace classes this pane as visible, which a pane the
    /// camera is still travelling to is before any of it is in the viewport.
    /// Such a pane takes everything but the pointer; see `update`.
    fn on_screen(mut self, on_screen: bool) -> Self {
        self.on_screen = on_screen;
        self
    }

    /// The window's record of its input, which hover activation reads for
    /// where each motion began and for presses the pane never received.
    /// Without it the pane never counts the pointer as having crossed in.
    fn traced_by(mut self, input: &InputTrace) -> Self {
        self.input = input.clone();
        self
    }

    fn on_pointer_focus(mut self, primary: Message, other: Message) -> Self {
        self.on_pointer_focus = Some((primary, other));
        self
    }

    /// Published once the pointer has moved into this pane;
    /// see [`CardPointerState`] for what counts.
    fn on_pointer_enter(mut self, message: Option<Message>) -> Self {
        self.on_pointer_enter = message;
        self
    }

    /// Published once the pointer has stayed over this pane for
    /// [`HOVER_REST`] since it crossed in; see [`rest_step`].
    fn on_pointer_rest(mut self, message: Option<Message>) -> Self {
        self.on_pointer_rest = message;
        self
    }

    /// Published when the wheel turns over this pane, before its content
    /// scrolls.
    fn on_pointer_scroll(mut self, message: Option<Message>) -> Self {
        self.on_pointer_scroll = message;
        self
    }

    fn child_layout<'layout>(layout: Layout<'layout>) -> Layout<'layout> {
        layout
            .children()
            .next()
            .expect("card surface content layout")
            .with_virtual_offset(layout.virtual_offset())
    }
}

/// Hover activation follows deliberate pointer movement only.
///
/// An entry counts when the pointer itself crossed into the pane: where the
/// motion began, according to the window's [`InputTrace`] and placed against
/// the pane where the pane is now, lay outside it. The trace, not the pane,
/// remembers that start, because a pane misses motions: over an overlay that
/// captured them, or while it was scrolled out of the mounted band. Being
/// uncovered is not an entry - a menu closing over the pane, the pointer
/// returning from a popup surface, the strip scrolling under a still pointer,
/// or a pane mounting beneath it all leave the pointer where it was.
///
/// Hover activation follows the pointer at once, as a window manager's focus
/// follows the mouse. It is reported at the next frame rather than during
/// the motion, because only once every widget has seen the motion is it
/// known whether the pointer stopped on a resize handle at the pane's edge.
/// The pointer must still be over the pane at that frame, which a pane the
/// strip moved away meanwhile is not, and must not be on such a handle, nor
/// be composing text with an input method. A key or button pressed in
/// between keeps focus where it was. Leaving a handle into the pane counts
/// as an entry of its own.
#[derive(Default)]
struct CardPointerState {
    /// When the pointer crossed into the pane, until the next frame reports
    /// it.
    entered_at: Option<Instant>,
    /// When the pointer crossed into the pane, while it has stayed over the
    /// pane since and its rest is not yet reported.
    resting_since: Option<Instant>,
    /// The press that may be selecting text, begun here or elsewhere.
    selecting: Option<Press>,
}

/// What a [`CardSurface`] remembers.
#[derive(Default)]
struct CardState {
    pointer: CardPointerState,
    engagement: Engagement,
}

/// What somebody is in the middle of in a pane, which ends with an event that
/// the pane has to hear: a button or a finger on it, or a menu open over it.
#[derive(Default)]
struct Engagement {
    /// The presses begun in the pane, some of which may have ended.
    presses: Vec<Press>,
    /// Whether something was [open](overlay::Overlay::is_passing) over the
    /// pane when the window last asked, which it does with every event.
    covered: bool,
    /// Whether the pane was taken out of the strip in the middle of either, so
    /// that it may have missed the end.
    interrupted: bool,
}

impl Engagement {
    /// That of `pane`, the tree of a strip's card. Tests have cards that are no
    /// [`CardSurface`].
    fn of(pane: &Tree) -> Option<&Self> {
        (pane.tag == tree::Tag::of::<CardState>())
            .then(|| &pane.state.downcast_ref::<CardState>().engagement)
    }

    fn has_ended(&self) -> bool {
        !self.interrupted && !self.covered && self.presses.iter().all(Press::has_ended)
    }

    /// Notes that `pane` hears nothing from now on.
    fn interrupt(pane: &mut Tree) {
        if Self::of(pane).is_some_and(|engagement| !engagement.has_ended()) {
            let state = pane.state.downcast_mut::<CardState>();
            state.engagement.interrupted = true;
        }
    }
}

/// How long the pointer stays over a pane it crossed into before it counts
/// as resting there. Long enough that crossing panes on the way to the
/// sidebar or a menu never does; short enough that stopping to read does.
pub const HOVER_REST: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestStep {
    /// Not resting, or already reported.
    None,
    /// Resting, but not for long enough yet: look again at this instant.
    WakeAt(Instant),
    /// Resting long enough, with the pointer still over the pane.
    Rested,
}

/// What a frame drawn at `now` makes of a pointer that crossed into the pane
/// at `resting_since`. A pointer no longer over the pane (or on its resize
/// handle) rested nowhere: the motion that took it away cleared
/// `resting_since` already, and this catches a pane that moved away from
/// under it instead. A frame long after the deadline, as a pane scrolled out
/// of the mounted band gets on its return, says nothing about what the
/// pointer did meanwhile, and reports nothing.
fn rest_step(resting_since: Option<Instant>, now: Instant, over: bool) -> RestStep {
    match resting_since {
        Some(since) if over => {
            let due = since + HOVER_REST;
            if now < due {
                RestStep::WakeAt(due)
            } else if now <= due + HOVER_ACTIVATION_LATENESS {
                RestStep::Rested
            } else {
                RestStep::None
            }
        }
        _ => RestStep::None,
    }
}

/// How late after the crossing an entry may still be reported. A pane
/// scrolled out of view receives no frames, and its first frame back may come
/// long after the pointer passed over it.
const HOVER_ACTIVATION_LATENESS: Duration = Duration::from_secs(1);

/// The cursor's position in the pane's coordinates, including while the
/// strip's own edge keeps it from counting as over the pane.
fn cursor_point(cursor: mouse::Cursor) -> Option<Point> {
    match cursor {
        mouse::Cursor::Available(point) | mouse::Cursor::Levitating(point) => Some(point),
        mouse::Cursor::Unavailable => None,
    }
}

fn clipped_viewport(bounds: Rectangle, viewport: &Rectangle) -> Option<Rectangle> {
    bounds.intersection(viewport)
}

fn should_forward_to_raw_children(event_captured: bool) -> bool {
    !event_captured
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for CardSurface<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<CardState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(CardState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let child = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
            .move_to(Point::ORIGIN);
        layout::Node::with_children(child.size(), vec![child])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Self::child_layout(layout),
                renderer,
                operation,
            );
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let CardState {
            pointer,
            engagement,
        } = tree.state.downcast_mut::<CardState>();
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                if *button == mouse::Button::Left {
                    pointer.selecting = Some(Press::begin(*button));
                }
                pointer.entered_at = None;
                // A press chooses the pane outright.
                pointer.resting_since = None;
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                pointer.selecting = None;
            }
            Event::Mouse(mouse::Event::CursorLeft) => *pointer = CardPointerState::default(),
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                let clip = clipped_viewport(layout.bounds(), viewport);
                let hovered = pointer.selecting.is_none()
                    && !shell.is_event_captured()
                    && clip.is_some_and(|clip| cursor.is_over(clip));
                // Where the motion began is replayed through the current
                // translation, so content scrolled under a still pointer did
                // not cross anything.
                // Coming off a resize handle counts as arriving: while the
                // pointer rested on the divider it was choosing to resize,
                // not this pane.
                let crossed_in = hovered
                    && (crate::input_trace::was_on_resize_handle()
                        || self
                            .input
                            .previous_position()
                            .zip(cursor_point(cursor))
                            .zip(clip)
                            .is_some_and(|((previous, local), clip)| {
                                !clip.contains(previous + (local - *position))
                            }));
                if !hovered {
                    pointer.entered_at = None;
                    pointer.resting_since = None;
                } else if crossed_in {
                    let now = Instant::now();
                    if self.on_pointer_enter.is_some() {
                        pointer.entered_at = Some(now);
                        shell.request_redraw();
                    }
                    // Without focus following the mouse nothing reports
                    // either, and a rest is no reason to draw again.
                    if self.on_pointer_enter.is_some() || self.on_pointer_rest.is_some() {
                        pointer.resting_since = Some(now);
                        shell.request_redraw_at(now + HOVER_REST);
                    }
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                pointer.selecting = pointer.selecting.filter(|press| !press.has_ended());
                if let Some(entered) = pointer.entered_at.take() {
                    let entered_now = now.saturating_duration_since(entered)
                        <= HOVER_ACTIVATION_LATENESS
                        && !self.input.pressed_since(entered)
                        && !self.input.composing()
                        && !crate::input_trace::on_resize_handle()
                        && clipped_viewport(layout.bounds(), viewport)
                            .is_some_and(|clip| cursor.is_over(clip));
                    // Gone when the pane became active in the meantime.
                    if entered_now && let Some(message) = &self.on_pointer_enter {
                        shell.publish(message.clone());
                    }
                }
                let over = pointer.resting_since.is_some()
                    && !crate::input_trace::on_resize_handle()
                    && clipped_viewport(layout.bounds(), viewport)
                        .is_some_and(|clip| cursor.is_over(clip));
                match rest_step(pointer.resting_since, *now, over) {
                    RestStep::None => pointer.resting_since = None,
                    RestStep::WakeAt(due) => shell.request_redraw_at(due),
                    RestStep::Rested => {
                        pointer.resting_since = None;
                        if let Some(message) = &self.on_pointer_rest {
                            shell.publish(message.clone());
                        }
                    }
                }
            }
            _ => {}
        }
        let clipped = match clipped_viewport(layout.bounds(), viewport) {
            Some(clipped) => clipped,
            // None of this pane can be pointed at, but one the camera is
            // travelling to already holds the keyboard: what is typed during
            // the journey is meant for it.
            None if self.on_screen && !matches!(event, Event::Mouse(_) | Event::Touch(_)) => {
                Rectangle::new(layout.bounds().position(), Size::ZERO)
            }
            // A press here may have moved this pane out of view. What it
            // holds, such as a button or a scrollbar, is let go all the same.
            None if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonReleased(_) | mouse::Event::CursorLeft)
                    | Event::Window(window::Event::Unfocused)
            ) =>
            {
                self.content.as_widget_mut().update(
                    &mut tree.children[0],
                    event,
                    Self::child_layout(layout),
                    mouse::Cursor::Unavailable,
                    renderer,
                    clipboard,
                    shell,
                    &Rectangle::new(layout.bounds().position(), Size::ZERO),
                );
                return;
            }
            None => return,
        };
        if let Some(press) = Press::begun_by(event)
            && cursor.is_over(clipped)
        {
            engagement.presses.retain(|press| !press.has_ended());
            engagement.presses.push(press);
        }
        // Observe before the child can capture the press, but do not capture it
        // ourselves: text selection, caret placement and controls still get it.
        // One on a resize handle only resizes. The pane it is in may not be
        // the one being typed in.
        if !shell.is_event_captured()
            && let Event::Mouse(mouse::Event::ButtonPressed(button)) = event
            && !(*button == mouse::Button::Left && crate::input_trace::on_resize_handle())
            && cursor.is_over(clipped)
            && let Some((primary, other)) = &self.on_pointer_focus
        {
            shell.publish(if *button == mouse::Button::Left {
                primary.clone()
            } else {
                other.clone()
            });
        }
        // Observed before the content scrolls and captures the wheel. A
        // touchpad lifting reports a wheel that moved nothing, which is no
        // scrolling.
        if !shell.is_event_captured()
            && let Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x, y } | mouse::ScrollDelta::Pixels { x, y },
            }) = event
            && (*x != 0.0 || *y != 0.0)
            && cursor.is_over(clipped)
            && let Some(message) = &self.on_pointer_scroll
        {
            shell.publish(message.clone());
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            Self::child_layout(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            &clipped,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let Some(clipped) = clipped_viewport(layout.bounds(), viewport) else {
            return mouse::Interaction::default();
        };
        if !cursor.is_over(clipped) {
            return mouse::Interaction::default();
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            Self::child_layout(layout),
            cursor,
            &clipped,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(clipped) = clipped_viewport(layout.bounds(), viewport) else {
            return;
        };
        renderer.with_layer(clipped, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                _theme,
                style,
                Self::child_layout(layout),
                cursor,
                &clipped,
            );
        });
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        // `overlay` is the one pass whose layout is not already on screen: the
        // workspace scrollable leaves card layouts in content space and reports
        // the camera separately as `translation`, so the card's visible
        // rectangle is its bounds plus that translation. Testing the
        // untranslated bounds against the screen-space viewport dropped every
        // overlay raised inside a card whose content-space position sat outside
        // the visible rect, which is every card past the second one however far
        // the camera had scrolled it into view.
        let clipped = clipped_viewport(layout.bounds() + translation, viewport)?;
        let Tree {
            state, children, ..
        } = tree;
        let overlay = self.content.as_widget_mut().overlay(
            &mut children[0],
            Self::child_layout(layout),
            renderer,
            &clipped,
            translation,
        );
        state.downcast_mut::<CardState>().engagement.covered = overlay
            .as_ref()
            .is_some_and(|overlay| !overlay.as_overlay().is_passing());
        overlay
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        state: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(Self::child_layout(layout), &state.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            Self::child_layout(layout),
            renderer,
            destinations,
        );
    }
}

impl<'a, Message: Clone + 'a> From<CardSurface<'a, Message>> for Element<'a, Message> {
    fn from(surface: CardSurface<'a, Message>) -> Self {
        Element::new(surface)
    }
}

struct VirtualCard<'a, Message> {
    id: CardId,
    x: f32,
    width: f32,
    content_width: f32,
    /// Whether the workspace classes the card as visible. A pane the camera
    /// is still travelling to is, without yet being inside the viewport.
    on_screen: bool,
    content: Element<'a, Message>,
}

impl<Message> VirtualCard<'_, Message> {
    fn a11y_nodes(
        &self,
        state: &Tree,
        layout: Layout<'_>,
        offset: Vector,
        cursor: mouse::Cursor,
        visible: &Rectangle,
    ) -> iced_accessibility::A11yTree {
        // `layout` carries no virtual offset, so every descendant reports its
        // bounds in strip coordinates; they are clipped to the columns the
        // camera shows and moved by the camera's `offset` once, here.
        // Retained, overscan and travelling panes stay mounted, but expose no
        // body before they enter view. Only the camera's axis is clipped:
        // what a pane scrolls out of view vertically is its own scrollables'
        // business, and stays reachable as it was.
        let bounds = layout.bounds();
        let left = bounds.x.max(visible.x);
        let right = (bounds.x + self.width).min(visible.x + visible.width);
        if right <= left {
            return iced_accessibility::A11yTree::default();
        }
        // A settled pane's body lies inside its slot, so the camera's columns
        // hide what they always did. Its popups draw over the window, not the
        // pane, and a menu reaching across a neighbour stays reachable where
        // it is painted. Only an opening pane, laid out wider than its slot,
        // keeps to the slot: past it lies its neighbour's body.
        let clip = if self.content_width > self.width {
            crate::ui_controls::accessible_bounds::columns(left, right)
        } else {
            crate::ui_controls::accessible_bounds::columns(visible.x, visible.x + visible.width)
        };
        let mut accessible = self.content.as_widget().a11y_nodes(layout, state, cursor);
        crate::ui_controls::accessible_bounds::place(&mut accessible, offset, Some(clip));
        accessible
    }

    /// The part of `viewport` this card may draw in and take pointer input
    /// from. An opening card is laid out wider than its slot, and what lies
    /// past the slot's edge belongs to its neighbour.
    fn viewport(&self, bounds: Rectangle, viewport: &Rectangle) -> Rectangle {
        if self.content_width <= self.width {
            return *viewport;
        }
        let slot = Rectangle {
            width: self.width,
            ..bounds
        };
        slot.intersection(viewport)
            .unwrap_or(Rectangle::new(slot.position(), Size::ZERO))
    }

    /// Lays out a pane, one that `returns` after it was kept without having
    /// been part of the window.
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
        returns: bool,
    ) -> layout::Node {
        let place = |content: &mut Element<'_, Message>, tree: &mut Tree| {
            content
                .as_widget_mut()
                .layout(tree, renderer, limits)
                .move_to(Point::new(self.x, 0.0))
        };
        let node = place(&mut self.content, tree);
        if !returns {
            return node;
        }
        let content = self.content.as_widget_mut();
        let layout = Layout::new(&node);
        // No focus operation reached it.
        content.operate(tree, layout, renderer, &mut unfocus());
        // Nor did any event. What it heard last may be a key or a button that
        // is up again or a pointer that is elsewhere, so it hears what ends
        // each. The owner has nothing to learn from that: it knew that the
        // pane was gone.
        let mut layout_changed = false;
        for missed in [
            Event::Mouse(mouse::Event::CursorLeft),
            Event::Window(window::Event::Unfocused),
            Event::Window(window::Event::Focused),
            Event::Keyboard(keyboard::Event::ModifiersChanged(
                keyboard::Modifiers::empty(),
            )),
            Event::InputMethod(input_method::Event::Closed),
            // A scrollbar follows the pointer until it hears this.
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut unheard = Vec::new();
            let mut shell = Shell::new(&mut unheard);
            content.update(
                tree,
                &missed,
                layout,
                mouse::Cursor::Unavailable,
                renderer,
                &mut clipboard::Null,
                &mut shell,
                &node.bounds(),
            );
            layout_changed |= shell.is_layout_invalid();
        }
        if layout_changed {
            place(&mut self.content, tree)
        } else {
            node
        }
    }

    /// The pointer as this card may see it. Widgets test the pointer against
    /// their own bounds, which for an opening card reach under its neighbour.
    fn cursor(&self, viewport: &Rectangle, cursor: mouse::Cursor) -> mouse::Cursor {
        if self.content_width <= self.width || cursor.is_over(*viewport) {
            cursor
        } else {
            mouse::Cursor::Unavailable
        }
    }
}

struct VirtualStrip<'a, Message> {
    total_width: f32,
    viewport_width: f32,
    retained: Arc<HashMap<CardId, usize>>,
    focused: Option<CardId>,
    cards: Vec<VirtualCard<'a, Message>>,
    shelf: Rc<RefCell<Shelf>>,
}

impl<'a, Message> VirtualStrip<'a, Message> {
    fn new(
        projection: &ViewportProjection,
        retained: Arc<HashMap<CardId, usize>>,
        focused: Option<CardId>,
        cards: Vec<VirtualCard<'a, Message>>,
    ) -> Self {
        debug_assert_eq!(
            cards.iter().map(|card| card.id).collect::<Vec<_>>(),
            projection.mounted_ids().collect::<Vec<_>>()
        );
        Self {
            total_width: projection.total_width,
            viewport_width: projection.viewport_width,
            retained,
            focused,
            cards,
            shelf: Rc::default(),
        }
    }

    /// Where the strip finds the state of panes that others showed before it.
    fn with_shelf(mut self, shelf: &Rc<RefCell<Shelf>>) -> Self {
        self.shelf = Rc::clone(shelf);
        self
    }

    /// The part of the strip the camera shows, in strip coordinates.
    fn a11y_visible(&self, layout: Layout<'_>) -> Rectangle {
        let bounds = layout.bounds();
        Rectangle {
            width: self.viewport_width.min(bounds.width).max(0.0),
            ..bounds
        } + layout.virtual_offset()
    }

    /// Whether `target` is a shown node of some card's accessibility tree.
    fn a11y_target_visible(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        target: &widget::Id,
    ) -> bool {
        let visible = self.a11y_visible(layout);
        let target = iced_accessibility::A11yId::from(target.clone());
        self.cards
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .any(|((card, state), child_layout)| {
                let accessible = card.a11y_nodes(
                    state,
                    child_layout.with_virtual_offset(Vector::ZERO),
                    layout.virtual_offset(),
                    // The published tree is built with the real pointer;
                    // hover-only nodes must resolve the same way here.
                    cursor,
                    &visible,
                );
                accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .any(|node| {
                        iced_accessibility::IdEq::eq(node.id(), &target) && !node.node().is_hidden()
                    })
            })
    }
}

#[derive(Default)]
struct VirtualStripState {
    mounted: Vec<CardId>,
    detached: HashMap<CardId, Tree>,
    unfocus_on_layout: std::collections::HashSet<CardId>,
    /// Mounted panes that were kept while another strip was shown, until they
    /// are laid out.
    returning: HashSet<CardId>,
    retained: Arc<HashMap<CardId, usize>>,
}

fn unfocus() -> impl Operation {
    cosmic::iced::advanced::widget::operation::focusable::unfocus::<()>()
}

// Iced extracts named states before diffing. A departing virtual card must
// reclaim those states before being parked outside the traversed child tree;
// otherwise the next frame drops them and remounting downcasts State::None.
pub(crate) fn reclaim_named_states(tree: &mut Tree) {
    if tree.isolated_named {
        return;
    }
    if let Some(widget::Id(iced_accessibility::id::Internal::Custom(_, name))) = &tree.id
        && let Some((state, children)) = tree::NAMED.with(|named| named.borrow_mut().remove(name))
    {
        tree.state = state;
        for (index, child) in children {
            if let Some(slot) = tree.children.get_mut(index) {
                *slot = child;
            }
        }
    }
    for child in &mut tree.children {
        reclaim_named_states(child);
    }
}

impl<Message> Widget<Message, Theme, Renderer> for VirtualStrip<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<VirtualStripState>()
    }

    fn state(&self) -> tree::State {
        let shelf = self.shelf.borrow();
        let mounted = self.cards.iter().map(|card| card.id);
        tree::State::new(VirtualStripState {
            mounted: mounted.clone().collect(),
            detached: HashMap::new(),
            unfocus_on_layout: Default::default(),
            returning: mounted.filter(|id| shelf.returns(*id)).collect(),
            retained: Arc::clone(&self.retained),
        })
    }

    fn children(&self) -> Vec<Tree> {
        let mut shelf = self.shelf.borrow_mut();
        self.cards
            .iter()
            .map(|card| {
                shelf
                    .take(card.id)
                    .unwrap_or_else(|| Tree::new(&card.content))
            })
            .collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<VirtualStripState>();
        let membership_changed = !Arc::ptr_eq(&state.retained, &self.retained);
        if state
            .mounted
            .iter()
            .copied()
            .eq(self.cards.iter().map(|card| card.id))
        {
            // Camera movement normally leaves the mounted band unchanged.
            // Diff those children in place, keeping their identity and storage.
            for (card, child) in self.cards.iter_mut().zip(&mut tree.children) {
                child.diff(&mut card.content);
            }
        } else {
            let mut children = mem::take(&mut tree.children);
            let previous_band = mem::take(&mut state.mounted);
            for (id, mut child) in previous_band.iter().copied().zip(children.drain(..)) {
                reclaim_named_states(&mut child);
                if !self.cards.iter().any(|card| card.id == id) {
                    crate::retained_subtree::release_parked(&mut child);
                    Engagement::interrupt(&mut child);
                }
                state.detached.insert(id, child);
            }
            for card in &mut self.cards {
                let parked = state.detached.remove(&card.id);
                if parked.is_some()
                    && !previous_band.contains(&card.id)
                    && self.focused != Some(card.id)
                {
                    // A focus operation cannot visit a parked tree. Returning
                    // an inactive pane must not revive its old input focus.
                    state.unfocus_on_layout.insert(card.id);
                }
                let mut child = parked
                    .or_else(|| {
                        let kept = self.shelf.borrow_mut().take(card.id)?;
                        state.returning.insert(card.id);
                        Some(kept)
                    })
                    .unwrap_or_else(|| Tree::new(&card.content));
                child.diff(&mut card.content);
                children.push(child);
                state.mounted.push(card.id);
            }
            tree.children = children;
        }
        // Detached trees are retained for focus/selection continuity, but need
        // pruning only after structural changes, never on animation frames.
        if membership_changed {
            state
                .detached
                .retain(|id, _| self.retained.contains_key(id));
            state
                .unfocus_on_layout
                .retain(|id| self.retained.contains_key(id));
            state.retained = Arc::clone(&self.retained);
        }
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(self.total_width), Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = limits.resolve(
            Length::Fixed(self.total_width),
            Length::Fill,
            Size::new(self.total_width, 0.0),
        );
        let VirtualStripState {
            unfocus_on_layout: pending,
            returning,
            ..
        } = tree.state.downcast_mut::<VirtualStripState>();
        let children = self
            .cards
            .iter_mut()
            .zip(&mut tree.children)
            .map(|(card, state)| {
                let child_size = Size::new(card.content_width, size.height);
                let child_limits = layout::Limits::new(child_size, child_size);
                let returns = returning.remove(&card.id);
                let node = card.layout(state, renderer, &child_limits, returns);
                if pending.remove(&card.id) {
                    card.content.as_widget_mut().operate(
                        state,
                        Layout::new(&node),
                        renderer,
                        &mut unfocus(),
                    );
                }
                node
            })
            .collect();
        layout::Node::with_children(size, children)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((card, state), child_layout) in self
                .cards
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                card.content.as_widget_mut().operate(
                    state,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    operation,
                );
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        // An accessibility action whose target is hidden or gone is stale:
        // the user can no longer perceive what it names. Otherwise the event
        // goes where it always went, so a pane holding a modal popover still
        // sees, and captures, actions aimed at its neighbours.
        if let Event::A11y(target, _) = event
            && !self.a11y_target_visible(tree, layout, cursor, target)
        {
            return;
        }
        for ((card, state), child_layout) in self
            .cards
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            let viewport = &card.viewport(child_layout.bounds(), viewport);
            let cursor = card.cursor(viewport, cursor);
            // A pane the camera is travelling to already holds the keyboard
            // and is about to be looked at, so it is shown events as though it
            // had arrived: keys typed during the journey reach it, and it
            // sizes itself before it is seen. Panes merely parked in the
            // overscan still get pointer events alone.
            let normally_delivered = card.on_screen
                || child_layout.bounds().intersects(viewport)
                || matches!(
                    event,
                    Event::Mouse(
                        mouse::Event::CursorMoved { .. }
                            | mouse::Event::CursorLeft
                            | mouse::Event::ButtonPressed(_)
                            | mouse::Event::ButtonReleased(_)
                    )
                );
            if normally_delivered {
                card.content.as_widget_mut().update(
                    state,
                    event,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
        }
        // Wheel input belongs to terminal/file content, never the outer strip.
        // Consume any remainder after children so the native scrollable cannot
        // turn a horizontal trackpad gesture into pane navigation.
        if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. }))
            && cursor.is_over(*viewport)
        {
            shell.capture_event();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.cards
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .filter_map(|((card, state), child_layout)| {
                let viewport = card.viewport(child_layout.bounds(), viewport);
                child_layout
                    .bounds()
                    .intersection(&viewport)
                    .is_some_and(|visible| cursor.is_over(visible))
                    .then(|| {
                        card.content.as_widget().mouse_interaction(
                            state,
                            child_layout.with_virtual_offset(layout.virtual_offset()),
                            cursor,
                            &viewport,
                            renderer,
                        )
                    })
            })
            .max()
            .unwrap_or_default()
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(clipped_viewport) = layout.bounds().intersection(viewport) else {
            return;
        };
        for ((card, state), child_layout) in
            self.cards.iter().zip(&tree.children).zip(layout.children())
        {
            let viewport = card.viewport(child_layout.bounds(), &clipped_viewport);
            if !child_layout.bounds().intersects(&viewport) {
                continue;
            }
            card.content.as_widget().draw(
                state,
                renderer,
                theme,
                style,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                cursor,
                &viewport,
            );
        }
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        let children = self
            .cards
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .filter_map(|((card, state), child_layout)| {
                card.content.as_widget_mut().overlay(
                    state,
                    child_layout.with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    viewport,
                    translation,
                )
            })
            .collect::<Vec<_>>();
        (!children.is_empty()).then(|| overlay::Group::with_children(children).overlay())
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        state: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let visible = self.a11y_visible(layout);
        iced_accessibility::A11yTree::join(
            self.cards
                .iter()
                .zip(&state.children)
                .zip(layout.children())
                .map(|((card, child_state), child_layout)| {
                    card.a11y_nodes(
                        child_state,
                        child_layout.with_virtual_offset(Vector::ZERO),
                        layout.virtual_offset(),
                        cursor,
                        &visible,
                    )
                }),
        )
    }

    fn drag_destinations(
        &self,
        state: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        for ((card, child_layout), child_state) in self
            .cards
            .iter()
            .zip(layout.children())
            .zip(&state.children)
        {
            card.content.as_widget().drag_destinations(
                child_state,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                renderer,
                destinations,
            );
        }
    }
}

impl<'a, Message: 'a> From<VirtualStrip<'a, Message>> for Element<'a, Message> {
    fn from(strip: VirtualStrip<'a, Message>) -> Self {
        Element::new(strip)
    }
}

struct WorkspaceSurface<'a, Message> {
    content: Element<'a, Message>,
    shortcuts: &'a KeyboardShortcuts,
    /// The shortcuts the owner does not offer now.
    withheld: ShortcutSet,
    /// The focused card determines which shortcut scopes apply.
    focused_pane: FocusedPane,
    /// The window's record of where the keyboard is.
    input: InputTrace,
    /// The strip viewport width the owner already holds, which is what the
    /// enclosing `view` laid this surface's content out against.
    reported_width: f32,
    on_resize: Box<dyn Fn(f32) -> Message + 'a>,
    initial_scroll: Option<(widget::Id, f32)>,
    scroll_input: Option<Rc<Cell<bool>>>,
    /// Shared with the strip in `content`, and which panes stay on it.
    shelf: Rc<RefCell<Shelf>>,
    keeps: Box<dyn Fn(CardId) -> bool + 'a>,
}

#[derive(Default)]
struct WorkspaceSurfaceState {
    initialized_scroll: Option<widget::Id>,
    reserved_keys: ReservedKeys,
    /// Panes kept while their strip is not shown.
    kept: HashMap<CardId, Tree>,
}

/// Keep releases and repeats with the surface that took the press,
/// even when modifiers or native focus change while the key is down.
#[derive(Default)]
pub(crate) struct ReservedKeys(HashSet<ReservedKey>);

impl ReservedKeys {
    pub(crate) fn routes(&mut self, event: &Event, reserved: bool) -> bool {
        match event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                repeat,
                ..
            }) => {
                match ReservedKey::new(*physical_key, key, modified_key, *location) {
                    // Preserve the reservation even if Shift or pane focus changed.
                    Some(identity) if *repeat => reserved || self.0.contains(&identity),
                    Some(identity) => {
                        if reserved {
                            self.0.insert(identity);
                        } else {
                            self.0.remove(&identity);
                        }
                        reserved
                    }
                    None => reserved,
                }
            }
            Event::Keyboard(keyboard::Event::KeyReleased {
                key,
                modified_key,
                physical_key,
                location,
                ..
            }) => ReservedKey::new(*physical_key, key, modified_key, *location)
                .is_some_and(|identity| self.0.remove(&identity)),
            Event::Window(window::Event::Unfocused) => {
                self.0.clear();
                false
            }
            _ => reserved,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum ReservedKey {
    Physical(keyboard::key::Physical),
    Logical(keyboard::Key, keyboard::Location),
}

impl ReservedKey {
    fn new(
        physical: keyboard::key::Physical,
        key: &keyboard::Key,
        modified_key: &keyboard::Key,
        location: keyboard::Location,
    ) -> Option<Self> {
        use keyboard::key::{NativeCode, Physical};

        if physical == Physical::Unidentified(NativeCode::Unidentified) {
            let key = if *key == keyboard::Key::Unidentified {
                modified_key
            } else {
                key
            };
            (*key != keyboard::Key::Unidentified).then(|| Self::Logical(key.clone(), location))
        } else {
            Some(Self::Physical(physical))
        }
    }
}

impl<'a, Message> WorkspaceSurface<'a, Message> {
    fn new(
        content: impl Into<Element<'a, Message>>,
        shortcuts: &'a KeyboardShortcuts,
        focused_pane: FocusedPane,
        reported_width: f32,
        on_resize: impl Fn(f32) -> Message + 'a,
    ) -> Self {
        Self {
            content: content.into(),
            shortcuts,
            withheld: ShortcutSet::EMPTY,
            focused_pane,
            input: InputTrace::default(),
            reported_width,
            on_resize: Box::new(on_resize),
            initial_scroll: None,
            scroll_input: None,
            shelf: Rc::default(),
            keeps: Box::new(|_| false),
        }
    }

    fn with_initial_scroll(mut self, id: widget::Id, offset: f32) -> Self {
        self.initial_scroll = Some((id, offset));
        self
    }

    /// The window's record of its input, which says whether the sidebar or an
    /// inspector has the keyboard instead of the focused pane.
    fn traced_by(mut self, input: &InputTrace) -> Self {
        self.input = input.clone();
        self
    }

    fn with_withheld(mut self, withheld: ShortcutSet) -> Self {
        self.withheld = withheld;
        self
    }

    fn with_scroll_input(mut self, input: Rc<Cell<bool>>) -> Self {
        self.scroll_input = Some(input);
        self
    }

    /// Lets the strip find panes on `shelf`, where those the owner `keeps`
    /// stay while another strip is shown.
    fn with_shelf(
        mut self,
        shelf: Rc<RefCell<Shelf>>,
        keeps: impl Fn(CardId) -> bool + 'a,
    ) -> Self {
        self.shelf = shelf;
        self.keeps = Box::new(keeps);
        self
    }

    fn child_layout<'layout>(layout: Layout<'layout>) -> Layout<'layout> {
        layout
            .children()
            .next()
            .expect("workspace surface content layout")
            .with_virtual_offset(layout.virtual_offset())
    }
}

impl<Message> Widget<Message, Theme, Renderer> for WorkspaceSurface<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<WorkspaceSurfaceState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(WorkspaceSurfaceState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<WorkspaceSurfaceState>();
        let mut shelf = Shelf {
            kept: mem::take(&mut state.kept),
            leaving: HashMap::new(),
        };
        let strip = &mut tree.children[0];
        if strip.id != self.content.as_widget().id() {
            shelf.clear_out(strip);
        }
        *self.shelf.borrow_mut() = shelf;
        tree.diff_children(std::slice::from_mut(&mut self.content));
        let mut shelf = self.shelf.take();
        let leaving = mem::take(&mut shelf.leaving);
        shelf.keep(leaving.into_iter());
        shelf.kept.retain(|id, _| (self.keeps)(*id));
        tree.state.downcast_mut::<WorkspaceSurfaceState>().kept = shelf.kept;
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let content = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
            .move_to(Point::ORIGIN);
        if let Some((id, offset)) = &self.initial_scroll {
            let state = tree.state.downcast_mut::<WorkspaceSurfaceState>();
            if state.initialized_scroll.as_ref() != Some(id) {
                // Startup operations may run before the strip exists. Seed the
                // new native scroll state after layout, even when its width
                // already equals the restored model's width. Do this only once
                // per strip; later user scrolling remains native state.
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    Layout::new(&content),
                    renderer,
                    &mut cosmic::iced::advanced::widget::operation::scrollable::scroll_to::<()>(
                        id.clone(),
                        widget::scrollable::AbsoluteOffset {
                            x: Some(offset.max(0.0)),
                            y: None,
                        },
                    ),
                );
                state.initialized_scroll = Some(id.clone());
            }
        }
        layout::Node::with_children(content.size(), vec![content])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                Self::child_layout(layout),
                renderer,
                operation,
            );
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let content_layout = Self::child_layout(layout);

        let state = tree.state.downcast_mut::<WorkspaceSurfaceState>();
        let keyboard = match event {
            Event::Keyboard(event) => self.input.keyboard(event),
            _ => KeyboardPlace::Pane,
        };
        let focused = self.focused_pane.with_keyboard(keyboard);
        let reserved = match event {
            Event::Keyboard(
                press @ keyboard::Event::KeyPressed {
                    key,
                    physical_key,
                    modifiers,
                    ..
                },
            ) => {
                is_offered_shortcut_press(press, self.shortcuts, focused, self.withheld)
                    && !defers_to_focused_editor(key, *physical_key, *modifiers, focused, keyboard)
            }
            _ => false,
        };
        // A chord typed in a sidebar field stays out of the pane, even one the
        // field does nothing with. An inspector keeps its own from the pane.
        let beside = keyboard == KeyboardPlace::SidebarField
            && matches!(event, Event::Keyboard(keyboard::Event::KeyPressed { .. }));
        if state.reserved_keys.routes(event, reserved || beside) {
            if reserved || !beside {
                shell.capture_event();
            }
            return;
        }
        if !should_forward_to_raw_children(shell.is_event_captured()) {
            return;
        }

        let Some(clipped) = clipped_viewport(layout.bounds(), viewport) else {
            return;
        };
        if let Some(input) = &self.scroll_input {
            input.set(matches!(
                event,
                Event::Mouse(mouse::Event::WheelScrolled { .. }) | Event::Touch(_)
            ));
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            content_layout,
            cursor,
            renderer,
            clipboard,
            shell,
            &clipped,
        );
        if let Some(input) = &self.scroll_input {
            input.set(false);
        }
        // Reported on redraw rather than from `layout`, because layout runs
        // during view building where publishing a message would fight the
        // reflow it triggers.
        // Publish after native scroll feedback from the old layout, so that
        // feedback cannot cancel the newly computed focused-card reveal.
        //
        // The comparison is against the width the owner already holds rather
        // than against a width remembered here, because the shell re-runs
        // this whole pass for the same frame while any pass publishes, and
        // rebuilds the view in between. A remembered width would be reported
        // afresh by a pass that changed nothing the owner reads - a height
        // change, or a strip remounted with fresh widget state - and each
        // such report costs another full update-and-layout pass. Comparing
        // against the owner's own value makes the second pass over one frame
        // silent as soon as the owner has stored what was reported.
        if let Event::Window(window::Event::RedrawRequested(_)) = event {
            let measured = layout.bounds().width;
            if measured.is_finite() && measured >= 0.0 && measured != self.reported_width {
                shell.publish((self.on_resize)(measured));
            }
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if let Some(clipped) = clipped_viewport(layout.bounds(), viewport) {
            self.content.as_widget().mouse_interaction(
                &tree.children[0],
                Self::child_layout(layout),
                cursor,
                &clipped,
                renderer,
            )
        } else {
            mouse::Interaction::default()
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(clipped) = clipped_viewport(layout.bounds(), viewport) else {
            return;
        };
        renderer.with_layer(clipped, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                Self::child_layout(layout),
                cursor,
                &clipped,
            );
        });
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        // Same contract as the card surface: during `overlay` the layout is in
        // the coordinate space of whatever scrolls this surface, and
        // `translation` is what puts it on screen. The strip mounts above the
        // workspace scrollable so the translation is usually zero, but reading
        // it keeps the surface correct the day something scrolls it.
        let clipped = clipped_viewport(layout.bounds() + translation, viewport)?;
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            Self::child_layout(layout),
            renderer,
            &clipped,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        state: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(Self::child_layout(layout), &state.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        state: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        let mut inner = cosmic::iced::advanced::clipboard::DndDestinationRectangles::new();
        self.content.as_widget().drag_destinations(
            &state.children[0],
            Self::child_layout(layout),
            renderer,
            &mut inner,
        );
        let mut rectangles = inner.into_rectangles();
        clip_drag_destinations(&mut rectangles, layout.bounds());
        destinations.append(&mut rectangles);
    }
}

/// Keeps only the part of each drop target that the strip shows.
///
/// The strip mounts cards past its edges and scrolls them without clipping
/// their drop targets, so a card scrolled half out of view would otherwise
/// reach under the sidebar and take a drop aimed there.
pub fn clip_drag_destinations(rectangles: &mut Vec<DndDestinationRectangle>, bounds: Rectangle) {
    let (left, top) = (f64::from(bounds.x), f64::from(bounds.y));
    let (right, bottom) = (
        left + f64::from(bounds.width),
        top + f64::from(bounds.height),
    );
    rectangles.retain_mut(|destination| {
        let rectangle = &mut destination.rectangle;
        let x = rectangle.x.max(left);
        let y = rectangle.y.max(top);
        let width = (rectangle.x + rectangle.width).min(right) - x;
        let height = (rectangle.y + rectangle.height).min(bottom) - y;
        *rectangle = cosmic::iced::clipboard::dnd::Rectangle {
            x,
            y,
            width,
            height,
        };
        width > 0.0 && height > 0.0
    });
}

impl<'a, Message: 'a> From<WorkspaceSurface<'a, Message>> for Element<'a, Message> {
    fn from(surface: WorkspaceSurface<'a, Message>) -> Self {
        Element::new(surface)
    }
}

#[cfg(test)]
mod shelf_tests;
#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[path = "widget_forwarding_test.rs"]
pub mod forwarding_test;
