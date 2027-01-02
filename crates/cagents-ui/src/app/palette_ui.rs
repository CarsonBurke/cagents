use super::*;
use crate::interaction::{Ends, ListStep};
use cagents_ui_settings::{KeyListener, Listening, PressedKey, Recording};
use sidebar::{
    SelectionRow,
    navigation::{Activation, Current},
};
use workspace_widget::GlobalShortcut as Command;

pub(super) mod command_run;
mod kept;
mod ranking;
mod row;

#[derive(Debug, Default)]
pub(super) struct State {
    /// What the Keyboard settings read the keys pressed next for. They read
    /// them whatever has the keyboard, as the palette does while it is open.
    listening: Option<Listening>,
    /// Why the keys just pressed can't be the shortcut being recorded.
    recording_error: Option<String>,
    /// The keys just pressed, and which of [`SettingsField::SHORTCUTS`] has
    /// them, where the shortcut being recorded can take them from it.
    reassign: Option<(String, usize)>,
    pressed_key_filter: Option<PressedKey>,
    query: Option<String>,
    selected: Option<EntryIdentity>,
    /// The result that was highlighted in the window's last process, by its
    /// [`kept::name`], until it is listed again. Nothing is highlighted
    /// meanwhile, for Enter to run something else.
    returning: Option<String>,
    move_pane: Option<CardId>,
    /// The move picker for `move_pane` offers only other projects'
    /// channels than the one the pane is shown in. Set whenever `move_pane`
    /// is, and read only while it is.
    move_elsewhere: bool,
    /// The slot picker: what choosing one of the panes it lists does.
    slot_pick: Option<slots::Pick>,
    /// Every result the open palette offers, built when it opens and by the
    /// projections, which run after whatever could change one; the view and
    /// the keys read them rather than walking the workspace again.
    entries: Vec<Entry>,
    /// The entries the query matches, best first, as indices into `entries`.
    matches: Vec<usize>,
    /// A saved command being run, which the palette shows instead of its
    /// results.
    command_run: Option<command_run::Flow>,
    /// Saved commands' runs whose arguments were being typed as the palette
    /// closed or went to another page, as its shortcut sends it, one for each
    /// command, the last left last. The commands' page opens on one again, as
    /// it was left, and choosing its command finds what was typed for it.
    runs_aside: Vec<command_run::Flow>,
    /// What was typed for saved commands before this window last closed,
    /// until each is chosen again.
    unsent_runs: BTreeMap<uuid::Uuid, crate::commands::UnsentRun>,
    /// Counts the pages the palette has opened on, for [`Page`].
    pages: u64,
    /// Where the results are scrolled, and how tall their view is.
    results: crate::interaction::ListScroll,
    /// Whether the search field has just answered an Enter, which it
    /// captures as every focused widget does. The press reaches the window
    /// after the field's message, and is the palette's own to act on; any
    /// other captured Enter was a focused row's, which already ran it.
    /// Spent by that press in [`Cagents::key_event`].
    query_entered: bool,
    /// Why the result highlighted when it was refused did not open in a new
    /// slot, shown at the palette's foot while that result stays
    /// highlighted, rather than in a banner the palette's reader would miss.
    refusal: Option<(EntryIdentity, TransientNotice)>,
}

/// The palette's page as the keys held on it see it: a page the palette
/// opens on, and each stage of a saved command it runs, is another, so an
/// Enter held from the one before does not choose on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Page {
    opened: u64,
    run: Option<command_run::Step>,
}

impl State {
    /// Leaves the move picker and the slot picker for the palette's own
    /// results, as every way of opening or closing the palette does.
    pub(super) fn reset_mode(&mut self) {
        self.move_pane = None;
        self.move_elsewhere = false;
        self.slot_pick = None;
    }

    /// Opens the palette's field on `query`, as a new page.
    fn open_page(&mut self, query: String) {
        self.stop_listening();
        self.refusal = None;
        self.returning = None;
        self.query = Some(query);
        self.results.reset();
        self.pages = self.pages.wrapping_add(1);
    }

    /// Spends the mark [`Self::query_entered`] left for the press it marks.
    pub(super) fn take_query_entered(&mut self) -> bool {
        std::mem::take(&mut self.query_entered)
    }

    pub(super) fn page(&self) -> Page {
        Page {
            opened: self.pages,
            run: self.command_run.as_ref().map(command_run::Flow::step),
        }
    }

    pub(super) fn pressed_key_filter(&self) -> Option<&PressedKey> {
        self.pressed_key_filter.as_ref()
    }

    pub(super) fn clear_pressed_key_filter(&mut self) {
        self.pressed_key_filter = None;
    }

    /// What the Keyboard settings show of the keys being read.
    pub(super) fn key_listener(&self) -> KeyListener<'_> {
        KeyListener {
            listening: self.listening.clone(),
            refused: self.recording_error.as_deref(),
            owner: self
                .reassign
                .as_ref()
                .map(|(_, owner)| SettingsField::SHORTCUTS[*owner]),
        }
    }

    /// The shortcut being recorded.
    fn recording(&self) -> Option<&Recording> {
        match &self.listening {
            Some(Listening::Shortcut(recording)) => Some(recording),
            _ => None,
        }
    }

    /// Reads no more keys for the Keyboard settings.
    pub(super) fn stop_listening(&mut self) {
        self.listening = None;
        self.recording_error = None;
        self.reassign = None;
    }

    pub(super) fn is_open(&self) -> bool {
        self.query.is_some()
    }

    /// What is typed into the open palette's field, while it has one.
    #[cfg(target_os = "linux")]
    pub(super) fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    /// The results the query matches, best first.
    fn results(&self) -> impl ExactSizeIterator<Item = &Entry> + '_ {
        self.matches.iter().map(|index| &self.entries[*index])
    }

    /// The results as the projection oracle compares them.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "{:?}",
            self.results()
                .map(|entry| (&entry.label, &entry.detail, &entry.identity))
                .collect::<Vec<_>>()
        )
    }
}

/// A palette result, with what matching and ranking read of it computed once.
#[derive(Debug)]
struct Entry {
    label: String,
    /// The kind prefix stripped from `label`, lowercased (such as
    /// `"settings: "`), or `""` when `label` has none.
    prefix: &'static str,
    /// What a query is matched against: the label without its kind's prefix,
    /// lowercased.
    search: String,
    /// Other words that find it, lowercased; see [`ranking::other_names`].
    also: &'static [&'static str],
    /// The names of what can be chosen where it leads, lowercased; see
    /// [`Cagents::palette_choices`].
    choices: &'static [&'static str],
    kind: ranking::Kind,
    detail: Detail,
    message: Message,
    identity: Option<EntryIdentity>,
    category: char,
    /// Ties between equal scores go to recent results, then common commands;
    /// in the slot picker, to what a pane needs, then how recently it was
    /// used. See [`Cagents::slot_pick_rank`].
    rank: (usize, usize),
}

/// What a result shows beside its label.
#[derive(Debug, Clone, PartialEq)]
enum Detail {
    Text(String),
    /// The chords that run the command, drawn as key caps, and as written,
    /// for a search to read.
    Shortcut {
        chords: Vec<String>,
        text: String,
    },
    /// A pane's activity, read when the row is drawn: it changes as agents
    /// work, without a projection.
    PaneStatus(CardId),
}

impl Detail {
    fn shortcut(chords: &[String]) -> Self {
        Self::Shortcut {
            chords: chords.to_vec(),
            text: cagents::settings::format_chords(chords),
        }
    }
}

impl From<String> for Detail {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Detail {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}
#[derive(Debug, Clone)]
pub enum Action {
    /// Makes the keys pressed next a shortcut.
    Record(Recording),
    /// Takes the keys just pressed from the shortcut that has them.
    Reassign,
    /// Lists the shortcuts of the keys pressed next.
    FilterKey,
    /// Reads no keys, and gives the keyboard back to the control that did.
    CancelKeys,
    /// Reads no keys if they still are for this, once a press elsewhere has
    /// taken the keyboard.
    LeaveKeys(Listening),
    Open,
    /// Opens on the saved commands, as Ctrl+P and the header's Commands do.
    OpenCommands,
    /// Opens on `:`, for the number of a line to go to.
    OpenGoToLine,
    /// Goes to a line of the file in the pane.
    GoToLine(CardId, crate::line_target::LineTarget),
    SavedCommand(command_run::Action),
    MovePane(CardId),
    /// The move picker on other projects' channels alone.
    MovePaneElsewhere(CardId),
    Close,
    /// A press beyond the palette, or the window losing the keyboard to
    /// another application: closes the palette, or cancels the shortcut
    /// being recorded as Escape does.
    Dismiss,
    /// The application's window or the palette's surface lost the keyboard
    /// a moment ago: unless one of them has it back, as one does when the
    /// keyboard only moved between them, the palette closes, as VS Code's
    /// does once it loses focus.
    KeyboardLeft,
    Query(String),
    /// The results were scrolled to `offset` in a view `viewport` tall.
    Scrolled {
        offset: f32,
        viewport: f32,
    },
    /// The pointer moved over a result that isn't the highlighted one.
    Pointed(usize),
    /// Enter pressed in the search field; see [`State::query_entered`].
    QueryEntered,
    Run(MessageBox),
    Submit,
    /// Ctrl+Enter, Cmd+Enter on macOS: opens the selected channel or pane
    /// in a new slot of the workspace, as it does on a sidebar row.
    SubmitInNewSlot,
    FocusPane(CardId),
    /// Opens Settings on one of its pages.
    OpenSettingsPage(SettingsCategory),
    /// Opens the settings file itself, for what no page offers.
    OpenSettingsFile,
    /// Opens the palette as the slot picker for `pick`.
    PickSlotPane(slots::Pick),
}

/// What a highlighted channel or pane says about opening it in a new slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewSlotHint {
    /// Ctrl+Enter, or Cmd+Enter, opens it in one.
    Chord,
    /// The workspace has no room for another.
    Full,
}

/// What the highlighted channel or pane says in place of the new-slot chord
/// once the workspace has as many slots as Panes side by side allows.
const SLOTS_FULL: &str = "Slots full";

/// The chord that opens a palette result in a new slot.
const NEW_SLOT_CHORD: &str = if cfg!(target_os = "macos") {
    "Cmd+Enter"
} else {
    "Ctrl+Enter"
};
// Box breaks the recursive Message/Action representation.
#[derive(Debug, Clone)]
pub struct MessageBox(pub Box<Message>);

// Selection is an intent captured by a query or navigation key, not a live row index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryIdentity {
    Command(Command),
    Pane(CardId),
    Workspace(Activation),
    ResumeConversation,
    NextFailed,
    MarkAllRead,
    NewWorktree(ProjectId),
    RenameChannel(crate::model::ChannelId),
    DeleteChannel(crate::model::ChannelId),
    NewBrowser,
    #[cfg(target_os = "linux")]
    ImportBrowserLogins,
    CopyPath(CardId),
    CloseOtherPanes(CardId),
    ForkChat(CardId),
    PullRequests(ProjectId),
    Bot(uuid::Uuid),
    MovePane(CardId, crate::model::ChannelId),
    SlotPane(slots::Pick, CardId),
    PickSlotPane(slots::Pick),
    OpenSlotHome(CardId),
    Diagnostic(CardId, bool),
    SavedCommand(uuid::Uuid),
    NewCommand,
    ManageCommands,
    LoadCommandsAgain,
    Commit(CardId),
    GoToLine,
    Accounts,
    SettingsPage(SettingsCategory),
    SettingsFile,
}

impl EntryIdentity {
    /// The row's button, the same node in every snapshot: the search
    /// field names the highlighted one as its active descendant.
    fn widget_id(&self) -> widget::Id {
        crate::ui_controls::listbox::option_id(format!("palette.row.{self:?}"))
    }

    fn capture(message: &Message) -> Option<Self> {
        Some(match message {
            Message::RunCommand(command) => Self::Command(*command),
            Message::Palette(Action::FocusPane(card)) => Self::Pane(*card),
            Message::Sidebar(SidebarAction::ActivateRow(activation)) => {
                Self::Workspace(activation.clone())
            }
            Message::ResumeConversation(resume_ui::Action::Open) => Self::ResumeConversation,
            Message::Sidebar(SidebarAction::NextFailed) => Self::NextFailed,
            Message::Sidebar(SidebarAction::MarkAllRead) => Self::MarkAllRead,
            Message::Sidebar(SidebarAction::NewWorktree { project_id, .. }) => {
                Self::NewWorktree(*project_id)
            }
            Message::Sidebar(SidebarAction::RenameChannel(id)) => Self::RenameChannel(*id),
            Message::Sidebar(SidebarAction::DeleteChannel { channel_id }) => {
                Self::DeleteChannel(*channel_id)
            }
            Message::NewBrowser => Self::NewBrowser,
            #[cfg(target_os = "linux")]
            Message::BrowserImport(browser_import_ui::Action::Open) => Self::ImportBrowserLogins,
            Message::ChromeUi(chrome_ui::Action::CopyPath(card)) => Self::CopyPath(*card),
            Message::ChromeUi(chrome_ui::Action::CloseOthers(card)) => Self::CloseOtherPanes(*card),
            Message::ChatUi(chat_ui::Action::BranchPicker(target, true)) => {
                Self::ForkChat(target.card)
            }
            Message::Sidebar(SidebarAction::OpenBot(id)) => Self::Bot(*id),
            Message::Sidebar(SidebarAction::BrowsePullRequests { project_id }) => {
                Self::PullRequests(*project_id)
            }
            Message::MovePaneToChannel { card, channel } => Self::MovePane(*card, *channel),
            Message::Slots(slots::Action::Choose { pick, card }) => Self::SlotPane(*pick, *card),
            Message::Slots(slots::Action::Pick(pick)) => Self::PickSlotPane(*pick),
            Message::Slots(slots::Action::OpenInChannel(card)) => Self::OpenSlotHome(*card),
            Message::Repository(RepositoryAction::Language {
                card,
                action: repository_widget::EditorLspAction::Diagnostic(forward),
            }) => Self::Diagnostic(*card, *forward),
            Message::Palette(Action::SavedCommand(command_run::Action::Choose(id))) => {
                Self::SavedCommand(*id)
            }
            Message::Palette(Action::SavedCommand(command_run::Action::New)) => Self::NewCommand,
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)) => {
                Self::ManageCommands
            }
            Message::Palette(Action::SavedCommand(command_run::Action::LoadAgain)) => {
                Self::LoadCommandsAgain
            }
            Message::ContextSection(context_sections::Action::Commit(card)) => Self::Commit(*card),
            Message::Palette(Action::GoToLine(..)) => Self::GoToLine,
            Message::AccountUi(account_ui::Action::OpenPane) => Self::Accounts,
            Message::Palette(Action::OpenSettingsPage(page)) => Self::SettingsPage(*page),
            Message::Palette(Action::OpenSettingsFile) => Self::SettingsFile,
            _ => return None,
        })
    }

    fn matches(&self, message: &Message) -> bool {
        match (self, message) {
            (Self::Command(expected), Message::RunCommand(actual)) => expected == actual,
            (Self::Pane(expected), Message::Palette(Action::FocusPane(actual))) => {
                expected == actual
            }
            (Self::Workspace(expected), Message::Sidebar(SidebarAction::ActivateRow(actual))) => {
                expected == actual
            }
            (Self::NextFailed, Message::Sidebar(SidebarAction::NextFailed)) => true,
            (Self::MarkAllRead, Message::Sidebar(SidebarAction::MarkAllRead)) => true,
            (
                Self::NewWorktree(expected),
                Message::Sidebar(SidebarAction::NewWorktree { project_id, .. }),
            ) => expected == project_id,
            (
                Self::RenameChannel(expected),
                Message::Sidebar(SidebarAction::RenameChannel(actual)),
            ) => expected == actual,
            (
                Self::DeleteChannel(expected),
                Message::Sidebar(SidebarAction::DeleteChannel { channel_id }),
            ) => expected == channel_id,
            (Self::NewBrowser, Message::NewBrowser) => true,
            #[cfg(target_os = "linux")]
            (
                Self::ImportBrowserLogins,
                Message::BrowserImport(browser_import_ui::Action::Open),
            ) => true,
            (Self::CopyPath(expected), Message::ChromeUi(chrome_ui::Action::CopyPath(actual)))
            | (
                Self::CloseOtherPanes(expected),
                Message::ChromeUi(chrome_ui::Action::CloseOthers(actual)),
            ) => expected == actual,
            (
                Self::ForkChat(expected),
                Message::ChatUi(chat_ui::Action::BranchPicker(target, true)),
            ) => *expected == target.card,
            (
                Self::PullRequests(expected),
                Message::Sidebar(SidebarAction::BrowsePullRequests { project_id }),
            ) => expected == project_id,
            (Self::Bot(expected), Message::Sidebar(SidebarAction::OpenBot(id))) => expected == id,
            (Self::ResumeConversation, Message::ResumeConversation(resume_ui::Action::Open)) => {
                true
            }
            (
                Self::MovePane(expected_card, expected_channel),
                Message::MovePaneToChannel { card, channel },
            ) => expected_card == card && expected_channel == channel,
            (
                Self::SlotPane(expected_pick, expected_card),
                Message::Slots(slots::Action::Choose { pick, card }),
            ) => expected_pick == pick && expected_card == card,
            (Self::PickSlotPane(expected_pick), Message::Slots(slots::Action::Pick(pick))) => {
                expected_pick == pick
            }
            (
                Self::OpenSlotHome(expected_card),
                Message::Slots(slots::Action::OpenInChannel(card)),
            ) => expected_card == card,
            (
                Self::Diagnostic(expected_card, expected_forward),
                Message::Repository(RepositoryAction::Language {
                    card,
                    action: repository_widget::EditorLspAction::Diagnostic(forward),
                }),
            ) => expected_card == card && expected_forward == forward,
            (
                Self::SavedCommand(expected),
                Message::Palette(Action::SavedCommand(command_run::Action::Choose(actual))),
            ) => expected == actual,
            (
                Self::NewCommand,
                Message::Palette(Action::SavedCommand(command_run::Action::New)),
            )
            | (
                Self::ManageCommands,
                Message::Palette(Action::SavedCommand(command_run::Action::Manage)),
            )
            | (
                Self::LoadCommandsAgain,
                Message::Palette(Action::SavedCommand(command_run::Action::LoadAgain)),
            ) => true,
            (
                Self::Commit(expected),
                Message::ContextSection(context_sections::Action::Commit(actual)),
            ) => expected == actual,
            (Self::Accounts, Message::AccountUi(account_ui::Action::OpenPane)) => true,
            (Self::GoToLine, Message::Palette(Action::GoToLine(..))) => true,
            (Self::SettingsPage(expected), Message::Palette(Action::OpenSettingsPage(actual))) => {
                expected == actual
            }
            (Self::SettingsFile, Message::Palette(Action::OpenSettingsFile)) => true,
            _ => false,
        }
    }
}

/// How long after the keyboard leaves the window, or the palette's surface,
/// it may take to arrive in the other.
const KEYBOARD_SETTLES: Duration = Duration::from_millis(150);

const ROW_HEIGHT: f32 = 40.0;
const PALETTE_WIDTH: f32 = 560.0;
const ROW_SPACING: f32 = space::XXS;
/// The tallest the results grow before they scroll.
const RESULTS_HEIGHT: f32 = 360.0;
/// The results' rows, one height so that only those in and near view are
/// built, however many the palette offers.
const ROWS: crate::interaction::UniformRows = crate::interaction::UniformRows {
    height: ROW_HEIGHT,
    gap: ROW_SPACING,
    padding: 0.0,
    rail_in_padding: true,
};

/// The results' list box, which the search field controls.
fn results_id() -> widget::Id {
    crate::ui_controls::listbox::option_id("palette.results")
}

/// Which kind of results `query` asks for, and what it looks for among them.
/// A palette opened on one kind has its prefix already, so typing that again
/// changes nothing.
fn palette_query(query: &str) -> (Option<char>, &str) {
    let query = query.trim();
    match query.chars().next() {
        Some(prefix @ ('>' | '@' | '#' | '/' | ':')) => (
            Some(prefix),
            query.trim_start_matches(|ch: char| ch == prefix || ch.is_whitespace()),
        ),
        _ => (None, query),
    }
}

fn palette_mode_query(query: &str, moving: bool) -> (Option<char>, &str) {
    if moving {
        (None, query.trim())
    } else {
        palette_query(query)
    }
}

/// The kind prefix stripped from a destination's label in the move picker,
/// lowercased.
const MOVE_PANE_PREFIX: &str = "move pane to channel: ";

/// The kind prefixes stripped from palette labels when indexing their names,
/// paired with their lowercased forms.
const LABEL_PREFIXES: [(&str, &str); 6] = [
    ("Focus pane: ", "focus pane: "),
    ("Open project: ", "open project: "),
    ("Open worktree: ", "open worktree: "),
    ("Open channel: ", "open channel: "),
    ("Open bot: ", "open bot: "),
    ("Settings: ", "settings: "),
];

/// Splits a label into its lowercased kind prefix (or `""`) and the rest.
fn split_search_label(label: &str, moving: bool) -> (&'static str, &str) {
    if moving {
        return label
            .strip_prefix("Move pane to channel: ")
            .map_or(("", label), |rest| (MOVE_PANE_PREFIX, rest));
    }
    LABEL_PREFIXES
        .into_iter()
        .find_map(|(prefix, lower)| label.strip_prefix(prefix).map(|rest| (lower, rest)))
        .unwrap_or(("", label))
}

/// Strips `lower_prefix` (a lowercased ASCII kind prefix such as
/// `"settings: "`) from the start of `query`, matching either its colon form
/// (`"Settings: Keyboard"`, `"Settings:Keyboard"`, `"Settings:"`) or its words
/// followed by whitespace and a name (`"settings keyboard"`).
fn strip_label_prefix_ascii<'a>(query: &'a str, lower_prefix: &str) -> Option<&'a str> {
    if lower_prefix.is_empty() {
        return None;
    }
    let colon = lower_prefix.trim_end();
    if let Some((head, tail)) = query.split_at_checked(colon.len())
        && head.eq_ignore_ascii_case(colon)
    {
        return Some(tail.trim_start());
    }
    let stem = colon.trim_end_matches(':');
    if let Some((head, tail)) = query.split_at_checked(stem.len())
        && head.eq_ignore_ascii_case(stem)
        && let Some(rest) = tail
            .strip_prefix(char::is_whitespace)
            .map(str::trim_start)
            .filter(|rest| !rest.is_empty())
    {
        return Some(rest);
    }
    None
}

#[cfg(test)]
fn search_label(label: &str, moving: bool) -> &str {
    split_search_label(label, moving).1
}

fn entry_category(message: &Message) -> char {
    match message {
        Message::Palette(Action::FocusPane(_)) | Message::Slots(slots::Action::Choose { .. }) => {
            '@'
        }
        Message::Sidebar(SidebarAction::ActivateRow(_)) => '#',
        Message::Palette(Action::SavedCommand(_)) => '/',
        Message::Palette(Action::GoToLine(..)) => ':',
        _ => '>',
    }
}

fn entry_key(message: &Message) -> Option<String> {
    RecentKey::from_message(message).map(RecentKey::to_key)
}

pub(super) fn workspace_key(row: SelectionRow) -> Option<String> {
    match row {
        SelectionRow::Worktree(_, id) => Some(format!("worktree:{id}")),
        SelectionRow::Channel(id) => Some(format!("channel:{id}")),
        SelectionRow::Project(id) => Some(format!("folder:{id}")),
        SelectionRow::Card(_) | SelectionRow::Bot(_) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RecentKey {
    Command(Command),
    Pane(CardId),
    Worktree(crate::model::WorktreeId),
    Channel(crate::model::ChannelId),
    Folder(ProjectId),
    ResumeConversation,
    NextFailed,
    MarkAllRead,
    NewWorktree,
    RenameChannel,
    NewBrowser,
    #[cfg(target_os = "linux")]
    ImportBrowserLogins,
    CopyPath,
    CloseOtherPanes,
    ForkChat,
    SavedCommand(uuid::Uuid),
    Commit,
    OpenAccounts,
    SettingsPage(SettingsCategory),
}

impl RecentKey {
    fn to_key(self) -> String {
        match self {
            Self::Command(command) => {
                let index = SettingsField::SHORTCUTS
                    .iter()
                    .position(|field| field.shortcut_action() == Some(command))
                    .expect("RecentKey::Command came from SettingsField::SHORTCUTS");
                let name = KeyboardShortcuts::action_names()[index];
                format!("command:{name}")
            }
            Self::Pane(id) => format!("pane:{id}"),
            Self::Worktree(id) => format!("worktree:{id}"),
            Self::Channel(id) => format!("channel:{id}"),
            Self::Folder(id) => format!("folder:{id}"),
            Self::ResumeConversation => "command:resume_conversation".into(),
            Self::NextFailed => "command:next_failed".into(),
            Self::MarkAllRead => "command:mark_all_read".into(),
            Self::NewWorktree => "command:new_worktree".into(),
            Self::RenameChannel => "command:rename_channel".into(),
            Self::NewBrowser => "command:new_browser".into(),
            #[cfg(target_os = "linux")]
            Self::ImportBrowserLogins => "command:import_browser_logins".into(),
            Self::CopyPath => "command:copy_path".into(),
            Self::CloseOtherPanes => "command:close_other_panes".into(),
            Self::ForkChat => "command:fork_chat".into(),
            Self::SavedCommand(id) => format!("saved-command:{id}"),
            Self::Commit => "command:commit".into(),
            Self::OpenAccounts => "command:open_accounts".into(),
            Self::SettingsPage(page) => format!("settings:{page:?}"),
        }
    }
    fn from_message(message: &Message) -> Option<Self> {
        match message {
            Message::RunCommand(command) => SettingsField::SHORTCUTS
                .iter()
                .position(|field| field.shortcut_action() == Some(*command))
                .and_then(|index| KeyboardShortcuts::action_names().get(index))
                .map(|_| Self::Command(*command)),
            Message::Palette(Action::FocusPane(id))
            | Message::Slots(slots::Action::Choose { card: id, .. }) => Some(Self::Pane(*id)),
            Message::Sidebar(SidebarAction::ActivateRow(activation)) => match activation.row() {
                SelectionRow::Worktree(_, id) => Some(Self::Worktree(id)),
                SelectionRow::Channel(id) => Some(Self::Channel(id)),
                SelectionRow::Project(id) => Some(Self::Folder(id)),
                SelectionRow::Card(_) | SelectionRow::Bot(_) => None,
            },
            Message::ResumeConversation(resume_ui::Action::Open) => Some(Self::ResumeConversation),
            Message::Sidebar(SidebarAction::NextFailed) => Some(Self::NextFailed),
            Message::Sidebar(SidebarAction::MarkAllRead) => Some(Self::MarkAllRead),
            Message::Sidebar(SidebarAction::NewWorktree { .. }) => Some(Self::NewWorktree),
            Message::Sidebar(SidebarAction::RenameChannel(_)) => Some(Self::RenameChannel),
            Message::NewBrowser => Some(Self::NewBrowser),
            #[cfg(target_os = "linux")]
            Message::BrowserImport(browser_import_ui::Action::Open) => {
                Some(Self::ImportBrowserLogins)
            }
            Message::ChromeUi(chrome_ui::Action::CopyPath(_)) => Some(Self::CopyPath),
            Message::ChromeUi(chrome_ui::Action::CloseOthers(_)) => Some(Self::CloseOtherPanes),
            Message::ChatUi(chat_ui::Action::BranchPicker(_, true)) => Some(Self::ForkChat),
            Message::Palette(Action::SavedCommand(command_run::Action::Choose(id))) => {
                Some(Self::SavedCommand(*id))
            }
            // Making and managing saved commands isn't remembered: under `/`
            // the commands themselves lead, for Enter to run.
            Message::ContextSection(context_sections::Action::Commit(_)) => Some(Self::Commit),
            Message::AccountUi(account_ui::Action::OpenPane) => Some(Self::OpenAccounts),
            Message::Palette(Action::OpenSettingsPage(page)) => Some(Self::SettingsPage(*page)),
            _ => None,
        }
    }

    fn parse(key: &str) -> Option<Self> {
        let parse_uuid = |value: &str| {
            let id = uuid::Uuid::parse_str(value).ok()?;
            (id.to_string() == value).then_some(id)
        };
        if let Some(name) = key.strip_prefix("command:") {
            return match name {
                "resume_conversation" => Some(Self::ResumeConversation),
                // What opened the pane's earlier views, which Candidates took
                // the place of.
                "open_work" | "open_worktrees" => Some(Self::Command(Command::OpenCandidates)),
                "next_failed" => Some(Self::NextFailed),
                "mark_all_read" => Some(Self::MarkAllRead),
                "new_worktree" => Some(Self::NewWorktree),
                "rename_channel" => Some(Self::RenameChannel),
                "new_browser" => Some(Self::NewBrowser),
                #[cfg(target_os = "linux")]
                "import_browser_logins" => Some(Self::ImportBrowserLogins),
                "copy_path" => Some(Self::CopyPath),
                "close_other_panes" => Some(Self::CloseOtherPanes),
                "fork_chat" => Some(Self::ForkChat),
                "commit" => Some(Self::Commit),
                "open_accounts" => Some(Self::OpenAccounts),
                _ => KeyboardShortcuts::action_names()
                    .iter()
                    .position(|candidate| *candidate == name)
                    .and_then(|index| SettingsField::SHORTCUTS.get(index))
                    .and_then(|field| field.shortcut_action())
                    .map(Self::Command),
            };
        }
        if let Some(id) = key.strip_prefix("pane:") {
            return parse_uuid(id).map(CardId::from_uuid).map(Self::Pane);
        }
        if let Some(id) = key.strip_prefix("worktree:") {
            return parse_uuid(id)
                .map(crate::model::WorktreeId::from_uuid)
                .map(Self::Worktree);
        }
        if let Some(id) = key.strip_prefix("channel:") {
            return parse_uuid(id)
                .map(crate::model::ChannelId::from_uuid)
                .map(Self::Channel);
        }
        if let Some(id) = key.strip_prefix("folder:") {
            return parse_uuid(id).map(ProjectId::from_uuid).map(Self::Folder);
        }
        if let Some(id) = key.strip_prefix("saved-command:") {
            return parse_uuid(id).map(Self::SavedCommand);
        }
        if let Some(name) = key.strip_prefix("settings:") {
            return SettingsCategory::listed()
                .find(|page| format!("{page:?}") == name)
                .map(Self::SettingsPage);
        }
        None
    }
}

/// Pre-parsed recent ranks (at most 24 entries) so ranking thousands of
/// palette candidates never allocates per-entry formatted key strings.
struct RecentRanks {
    ranks: HashMap<RecentKey, usize>,
}

impl RecentRanks {
    fn from_recents(recents: &[String]) -> Self {
        let mut ranks = HashMap::with_capacity(recents.len());
        for (index, key) in recents.iter().enumerate() {
            if let Some(parsed) = RecentKey::parse(key) {
                ranks.entry(parsed).or_insert(index);
            }
        }
        Self { ranks }
    }

    fn rank(&self, message: &Message) -> usize {
        if self.ranks.is_empty() {
            return usize::MAX;
        }
        RecentKey::from_message(message)
            .and_then(|key| self.ranks.get(&key).copied())
            .unwrap_or(usize::MAX)
    }
}

pub(super) mod matching;

#[cfg(test)]
thread_local! {
    static SCORES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CANDIDATE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn match_score(label: &str, query: &str) -> Option<usize> {
    match_score_lowered(label, &matching::lowercase(query))
}

#[cfg(test)]
fn match_score_lowered(label: &str, lowered_query: &str) -> Option<usize> {
    let prepared = crate::search_match::PreparedQuery::new(lowered_query);
    score_prepared(&matching::lowercase(label), &prepared)
}

/// How well an entry's lowercased search text matches a compiled lowercased
/// query, in the pickers, whose results are all of one kind.
fn score_prepared(
    lowered_label: &str,
    query: &crate::search_match::PreparedQuery<'_>,
) -> Option<usize> {
    #[cfg(test)]
    SCORES.with(|scores| scores.set(scores.get() + 1));
    query.score(lowered_label)
}

/// Verbose navigation prefixes hidden when drawing a row in the normal
/// palette, because the leading icon and muted place suffix already tell
/// sighted users what kind of result it is. `"Settings: "` stays visible
/// because it names the destination page, and `"Move pane to channel: "` stays
/// visible outside the move picker so moving a pane never looks identical to
/// opening a channel.
const VISUAL_STRIPPED_PREFIXES: [&str; 5] = [
    "Focus pane: ",
    "Open project: ",
    "Open worktree: ",
    "Open channel: ",
    "Open bot: ",
];

/// Strips the redundant visual prefix (if any) from `label` for rendering,
/// returning `(stripped_bytes, visible_label)` while leaving `entry.label`
/// intact for search matching and screen-reader names.
fn strip_visual_prefix(label: &str, moving: bool) -> (usize, &str) {
    if moving {
        return label
            .strip_prefix("Move pane to channel: ")
            .map_or((0, label), |rest| (label.len() - rest.len(), rest));
    }
    VISUAL_STRIPPED_PREFIXES
        .into_iter()
        .find_map(|prefix| label.strip_prefix(prefix).map(|rest| (prefix.len(), rest)))
        .unwrap_or((0, label))
}

/// A result's label as drawn: redundant action verbs such as `"Focus pane: "`
/// are omitted visually (while staying searchable and spoken to screen
/// readers), and where its pane or channel lives — from the first `" · "`
/// onward — is muted so the title reads first; query matches are highlighted
/// wherever they fall.
fn highlighted_label(
    label: &str,
    query: &str,
    moving: bool,
    placed: bool,
) -> Element<'static, Message> {
    let (visible, marks) = display_label_and_marks(label, query, moving, placed);
    let mut text = crate::ui_controls::fade_text(visible.to_owned()).width(Length::Fill);
    let muted = cosmic::theme::Text::Custom(design::muted_text);
    let accent = cosmic::theme::Text::Custom(design::accent_text);
    for (range, matched) in marks {
        text = if matched {
            text.highlight(&[range], accent)
        } else {
            text.tint(range, muted)
        };
    }
    widget::container(text)
        .width(Length::Fill)
        .clip(true)
        .class(design::transparent())
        .into()
}

/// The visible label and shifted highlight/mute ranges for [`highlighted_label`].
fn display_label_and_marks<'a>(
    label: &'a str,
    query: &str,
    moving: bool,
    placed: bool,
) -> (&'a str, Vec<(std::ops::Range<usize>, bool)>) {
    let (stripped, visible) = strip_visual_prefix(label, moving);
    let marks = label_marks(label, query, moving, placed)
        .into_iter()
        .filter_map(|(range, matched)| {
            (range.end > stripped).then(|| {
                (
                    range.start.saturating_sub(stripped)..range.end - stripped,
                    matched,
                )
            })
        })
        .collect();
    (visible, marks)
}

/// The stretches of `label` [`highlighted_label`] sets apart, in order:
/// `true` for a match of `query`, `false` for a muted verb or place.
fn label_marks(
    label: &str,
    query: &str,
    moving: bool,
    placed: bool,
) -> Vec<(std::ops::Range<usize>, bool)> {
    let (prefix, searchable) = split_search_label(label, moving);
    let offset = label.len() - searchable.len();
    let query = strip_label_prefix_ascii(query, prefix).unwrap_or(query);
    let matches = if query.is_empty() {
        Vec::new()
    } else {
        matching::highlighted_ranges(searchable, query, offset)
    };
    let mut marks = Vec::with_capacity(matches.len() * 2 + 2);
    if offset > 0 {
        marks.push((0..offset, false));
    }
    let place = placed
        .then(|| label[offset..].find(" · ").map(|start| offset + start))
        .flatten()
        .unwrap_or(label.len());
    let mut muted_from = place;
    for range in matches {
        // The place is muted around the matches within it.
        if range.start > muted_from {
            marks.push((muted_from..range.start, false));
        }
        muted_from = muted_from.max(range.end);
        marks.push((range, true));
    }
    if muted_from < label.len() {
        marks.push((muted_from..label.len(), false));
    }
    marks
}

/// The glyph a built-in command's result leads with.
fn command_icon(command: Command) -> crate::ui_controls::Icon {
    use crate::ui_controls::Icon;
    match command {
        Command::ToggleProjects => Icon::Sidebar,
        Command::FilterAttention => Icon::Filter,
        Command::NextDecision | Command::PreviousDecision => Icon::Attention,
        Command::EndChat => Icon::Stop,
        Command::ToggleCheckouts => Icon::Worktree,
        Command::OpenCandidates | Command::OpenWorktrees => Icon::DraftPullRequest,
        Command::OpenProject => Icon::OpenFolder,
        Command::RenamePane => Icon::Rename,
        Command::NewThread | Command::QuickChat => Icon::Chat,
        Command::ChatAccount => Icon::Avatar,
        Command::ChatModel => Icon::Agent,
        Command::ChatPermissions => Icon::Permission,
        Command::Dictate => Icon::Microphone,
        Command::ToggleInspector | Command::ToggleAllInspectors => Icon::SplitPanel,
        Command::OpenSettings => Icon::Settings,
        Command::MovePaneLeft => Icon::ChevronLeft,
        Command::MovePaneRight => Icon::ChevronRight,
        Command::ReopenPane => Icon::Undo,
        Command::NewTerminal => Icon::Terminal,
        Command::NewEditor => Icon::TextFile,
        Command::NewChannel => Icon::ChannelAdd,
        Command::ClonePane => Icon::Copy,
        Command::CloseFocusedCard => Icon::Close,
        Command::FocusProjectSearch | Command::FindInPane => Icon::Search,
        Command::FitPanes | Command::CyclePaneWidth => Icon::ZoomFit,
        Command::CycleWorkspace(_) => Icon::Repeat,
        Command::ReviewToggleViewed => Icon::Check,
        Command::ToggleTabFocus => Icon::Keyboard,
        Command::GoBack => Icon::ChevronLeft,
        Command::GoForward => Icon::ChevronRight,
        Command::GoToLine => Icon::Jump,
        Command::SearchFiles => Icon::Search,
        command if command.assigned_slot().is_some() => Icon::Grid,
        Command::ToggleWorkspace => Icon::Grid,
        _ => Icon::Jump,
    }
}

/// The shared elevated card surface for floating overlays (command palette,
/// command runner, rename dialog, and quick chat).
pub(super) fn overlay_card() -> cosmic::theme::Container<'static> {
    design::elevated()
}

/// Gives the keyboard to the control `id`.
fn focus_control(id: widget::Id) -> Task<Message> {
    iced::widget::operation::focus(id).map(cosmic::Action::App)
}

impl Cagents {
    pub(super) fn update_palette(&mut self, action: Action) -> Task<Message> {
        // Every palette action is user input but the answers a command's run
        // waits for, and its looks at whether that run still waits to start,
        // which must still settle it: the update may be called off.
        let settles = matches!(
            action,
            Action::SavedCommand(
                command_run::Action::Finished { .. }
                    | command_run::Action::Reread { .. }
                    | command_run::Action::WaitDue(_)
                    | command_run::Action::WaitRead { .. }
            )
        );
        if !settles && (self.window_exit.update_prepared || self.window_exit.exit.is_some()) {
            return Task::none();
        }
        match action {
            Action::Record(recording) => self.listen_for_keys(Listening::Shortcut(recording)),
            Action::FilterKey => self.listen_for_keys(Listening::Filter),
            Action::CancelKeys => self.cancel_listening(),
            Action::LeaveKeys(listening) => {
                if self.palette.listening.as_ref() == Some(&listening) {
                    self.palette.stop_listening();
                }
                Task::none()
            }
            Action::Reassign => self.reassign_shortcut(),
            Action::Open => {
                if self.workspace_inputs_blocked() {
                    return Task::none();
                }
                self.show_palette_page(String::new())
            }
            Action::OpenCommands => {
                // Pressed again, the control that opened the commands closes
                // them, as the other header toggles do.
                if self.palette_shows_commands() {
                    return self.update_palette(Action::Close);
                }
                // From another of the palette's modes, or a header popup, it
                // goes to the commands; only a dialog holds it back.
                if self.modal_is_open() {
                    return Task::none();
                }
                // A run whose argument was being typed comes back as it was.
                if let Some(resumed) = self.resume_command_run(None) {
                    return resumed;
                }
                let focus = self.show_palette_page("/".into());
                // A window that could not read the list yet tries again.
                let read = if self.commands.catalog == crate::command_ui::Catalog::Read {
                    Task::none()
                } else {
                    self.update_commands(super::command_ui::Action::Changed)
                };
                Task::batch([focus, read])
            }
            Action::OpenGoToLine => {
                if self.workspace_inputs_blocked() || self.line_count_in_front().is_none() {
                    return Task::none();
                }
                self.show_palette_page(":".into())
            }
            Action::GoToLine(card, target) => self.go_to_line(card, target),
            Action::SavedCommand(action) => self.update_command_run(action),
            Action::MovePane(card) | Action::MovePaneElsewhere(card) => {
                if self.workspace_inputs_blocked() || !self.pane_has_move_destination(card) {
                    return Task::none();
                }
                let elsewhere = matches!(action, Action::MovePaneElsewhere(_));
                self.show_palette_page_with_mode(String::new(), |palette| {
                    palette.move_pane = Some(card);
                    palette.move_elsewhere = elsewhere;
                })
            }
            Action::PickSlotPane(pick) => {
                // Allowed even while the command palette is already open so
                // picking a slot action from the palette transitions directly
                // into slot-picker mode instead of being blocked by itself.
                let blocked =
                    self.modal_is_open() || self.chrome_ui.is_open() || self.quick_chat.is_shown();
                let valid = match pick {
                    slots::Pick::Add => !self.slots_full(),
                    slots::Pick::Replace(card) => self.is_workspace_slot(card),
                };
                if blocked || !self.slots_shown() || !valid {
                    return Task::none();
                }
                self.show_palette_page_with_mode(String::new(), |palette| {
                    palette.slot_pick = Some(pick);
                })
            }
            Action::Close => {
                self.set_command_run_aside();
                self.palette.query = None;
                self.palette.reset_mode();
                self.palette.selected = None;
                self.palette.command_run = None;
                self.palette.query_entered = false;
                self.refresh_palette();
                self.leave_window_overlay()
            }
            Action::Dismiss => {
                if self.palette.is_open() {
                    self.update_palette(Action::Close)
                } else {
                    Task::none()
                }
            }
            Action::KeyboardLeft => {
                // A saved command's argument being typed stays for the
                // reader's return, as from copying what to type into it.
                if !self.palette.is_open() || self.palette.command_run.is_some() {
                    return Task::none();
                }
                match self.application_keyboard() {
                    Some(None) => Task::none(),
                    // The palette's surface may yet be told it has it: see
                    // again once it no longer may.
                    Some(Some(left)) => cosmic::task::future(async move {
                        tokio::time::sleep(left).await;
                        Message::Palette(Action::KeyboardLeft)
                    }),
                    None => self.update_palette(Action::Dismiss),
                }
            }
            Action::Query(query) => {
                // A query opens a closed palette, which holds no entries yet.
                if self.palette.query.is_none() {
                    self.palette.reset_mode();
                    self.palette.open_page(query);
                    self.refresh_palette();
                } else {
                    self.palette.query = Some(query);
                    self.filter_palette();
                }
                self.capture_first_palette_entry();
                self.reveal_palette_selection()
            }
            Action::QueryEntered => {
                self.palette.query_entered = true;
                Task::none()
            }
            Action::Scrolled { offset, viewport } => {
                self.palette.results.reported(offset, viewport);
                Task::none()
            }
            Action::Pointed(index) => {
                // What a click takes and what Enter takes are one row.
                self.select_palette_row(index);
                Task::none()
            }
            Action::Run(MessageBox(message)) => self.run_palette_command(*message),
            Action::OpenSettingsPage(page) => {
                let open = self.dispatch(Message::Sidebar(SidebarAction::OpenSettings));
                open.chain(self.dispatch(Message::SelectSettingsCategory(page)))
            }
            Action::OpenSettingsFile => self.open_settings_file(),
            Action::FocusPane(id) => {
                if self.modal_is_open() || self.focused_repository_is_saving() {
                    return Task::none();
                }
                if self
                    .card_state(id)
                    .is_none_or(|card| !card.existence.is_open())
                    || self.refuse_for_deleting_card(id)
                {
                    return Task::none();
                }
                let card = self
                    .card_state(id)
                    .expect("the open target is still present");
                let channel = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.cards.contains(&id))
                    .map(|channel| channel.id);
                let path = channel.map_or_else(
                    || {
                        self.card_worktree(card)
                            .map(Path::to_path_buf)
                            .or_else(|| self.active_workspace.clone())
                    },
                    |channel| self.channel_directory(channel),
                );
                if path
                    .as_deref()
                    .is_some_and(|path| self.refuse_in_deleting_worktree(path))
                {
                    return Task::none();
                }
                let navigation = if self.workspace.order().any(|candidate| candidate == id) {
                    Task::none()
                } else if let Some(channel) = channel {
                    self.navigate_to_channel(channel)
                } else if let Some(path) = path {
                    let (selected, task) = self.navigate_to_worktree_checked(path, false);
                    if !selected {
                        return task;
                    }
                    task
                } else {
                    Task::none()
                };
                navigation.chain(self.dispatch(Message::FocusCard(id)))
            }
            Action::SubmitInNewSlot => {
                let Some(row) = self
                    .palette
                    .selected
                    .as_ref()
                    .and_then(|selected| self.palette_new_slot_row(selected))
                else {
                    return Task::none();
                };
                // Through the gates a sidebar row's opening passes, such as a
                // save in flight or a dialog.
                self.dispatch(Message::Sidebar(SidebarAction::OpenPaletteResultInNewSlot(
                    row,
                )))
            }
            Action::Submit => {
                let Some(selected) = self.palette.selected.as_ref() else {
                    return self.update_palette(Action::Close);
                };
                if let EntryIdentity::Workspace(activation) = selected {
                    return self.run_palette_command(Message::Sidebar(SidebarAction::ActivateRow(
                        activation.clone(),
                    )));
                }
                let entry = self
                    .palette_entries()
                    .into_iter()
                    .find(|(_, _, message)| selected.matches(message));
                match entry {
                    Some((_, _, message)) => self.run_palette_command(message),
                    // Already loading them: the first is highlighted once
                    // they are here.
                    None if *selected == EntryIdentity::LoadCommandsAgain
                        && self.commands.reading =>
                    {
                        Task::none()
                    }
                    None => self.unavailable_palette_result(),
                }
            }
        }
    }

    /// What the highlighted result `identity` says about opening it in a new
    /// slot, if that would add one.
    fn palette_new_slot_hint(&self, identity: &EntryIdentity) -> Option<NewSlotHint> {
        let row = self.palette_new_slot_row(identity)?;
        self.opens_a_new_slot(row).then(|| {
            if self.slots_full() {
                NewSlotHint::Full
            } else {
                NewSlotHint::Chord
            }
        })
    }

    /// [`Self::palette_new_slot_hint`] for the highlighted result.
    #[cfg(test)]
    pub(super) fn selected_new_slot_hint(&self) -> Option<NewSlotHint> {
        self.palette
            .selected
            .as_ref()
            .and_then(|identity| self.palette_new_slot_hint(identity))
    }

    /// The sidebar row `identity` names, if the workspace shows and it is a
    /// channel or pane that can open in a new slot.
    fn palette_new_slot_row(&self, identity: &EntryIdentity) -> Option<SelectionRow> {
        if !self.slots_shown() {
            return None;
        }
        match identity {
            EntryIdentity::Pane(card) => Some(SelectionRow::Card(*card)),
            EntryIdentity::Workspace(activation)
                if matches!(activation.row(), SelectionRow::Channel(_)) =>
            {
                Some(activation.row())
            }
            _ => None,
        }
    }

    fn unavailable_palette_result(&mut self) -> Task<Message> {
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            "That palette result is no longer available. Choose another result.",
        ));
        self.refuse_in_palette();
        Task::none()
    }

    /// Moves the reason the highlighted result was just refused from the
    /// window's notices to the palette's foot, where its reader looks.
    fn refuse_in_palette(&mut self) {
        if let Some(selected) = self.palette.selected.clone()
            && let Some(notice) = self.status.take()
        {
            self.palette.refusal = Some((selected, notice));
        }
    }

    /// The open slot picker mode, if any.
    pub(super) fn slot_pick(&self) -> Option<slots::Pick> {
        self.palette.slot_pick
    }

    /// The slot card currently being replaced by the open slot picker, if any.
    pub(super) fn slot_picker_target(&self) -> Option<CardId> {
        match self.palette.slot_pick {
            Some(slots::Pick::Replace(card)) => Some(card),
            _ => None,
        }
    }

    fn run_palette_command(&mut self, message: Message) -> Task<Message> {
        // Switching from the command palette into the slot picker keeps the
        // palette open and focused in place.
        if let Message::Slots(slots::Action::Pick(pick)) = message {
            return self.update_palette(Action::PickSlotPane(pick));
        }
        // A saved command runs inside the palette, which shows how it went,
        // and so does reading the commands again.
        if let Message::Palette(Action::SavedCommand(
            action @ (command_run::Action::Choose(_) | command_run::Action::LoadAgain),
        )) = message
        {
            return self.update_command_run(action);
        }
        if self.palette_workspace_hold_reason(&message).is_some() {
            self.refuse_workspace_write();
            self.refuse_in_palette();
            return Task::none();
        }
        if let Message::Sidebar(SidebarAction::ActivateRow(activation)) = message {
            return self.dispatch(Message::Sidebar(SidebarAction::ActivatePaletteWorkspace(
                activation,
            )));
        }
        // Checked here rather than dispatched, so a refusal stays in the
        // palette rather than reaching the window's notices.
        if let Message::Slots(slots::Action::Choose { pick, card }) = message {
            if !self.slots_shown()
                || (matches!(pick, slots::Pick::Replace(_)) && self.picked_slot(pick).is_none())
            {
                return self.update_palette(Action::Close);
            }
            let Some(placement) = self.slot_pick_placement(pick, card) else {
                if self.status.is_none() {
                    drop(self.unavailable_palette_result());
                }
                self.refuse_in_palette();
                return Task::none();
            };
            return self.open_palette_pane_in_slot(card, placement);
        }
        if let Message::Palette(Action::FocusPane(card)) = &message
            && self.refuse_palette_pane(*card)
        {
            self.refuse_in_palette();
            return Task::none();
        }
        if matches!(
            message,
            Message::RunCommand(Command::NextDecision | Command::PreviousDecision)
        ) && self.agents_to_look_at().stop_count() == 0
        {
            self.status = Some(super::decision_inbox::none_to_look_at_notice());
            self.refuse_in_palette();
            return Task::none();
        }
        if matches!(message, Message::Sidebar(SidebarAction::NextFailed))
            && self.sidebar_state.decisions().failed == 0
        {
            self.status = Some(TransientNotice::warning(Raised::Asked, "No failed chats"));
            self.refuse_in_palette();
            return Task::none();
        }
        self.close_palette_after_command(entry_key(&message));
        let command = self.dispatch(message);
        self.finish_palette_command(command)
    }

    pub(super) fn finish_palette_workspace_activation(
        &mut self,
        row: SelectionRow,
        accepted: bool,
        task: Task<Message>,
    ) -> Task<Message> {
        if !accepted {
            if self.status.is_none() {
                drop(self.unavailable_palette_result());
            }
            self.refuse_in_palette();
            return task;
        }
        self.close_palette_after_command(workspace_key(row));
        self.finish_palette_command(task)
    }

    /// Opens `card`, a palette result whose slot was checked, in the
    /// workspace at `placement`. Going to a pane waits for the palette to
    /// close, as Focus pane does, so it closes first; the pane ranks among
    /// the recent results once it opened.
    pub(super) fn open_palette_pane_in_slot(
        &mut self,
        card: CardId,
        placement: slots::Placement,
    ) -> Task<Message> {
        self.close_palette_after_command(None);
        let (accepted, task) = self.open_row_in_slot(SelectionRow::Card(card), placement);
        if accepted && let Some(key) = entry_key(&Message::Palette(Action::FocusPane(card))) {
            self.remember_palette_recent(key);
        }
        self.finish_palette_command(task)
    }

    /// Closes the palette once `row` opened in a new slot, ranking it among
    /// the recent results. A refused one leaves the palette open, with the
    /// reason, and is not remembered as run.
    pub(super) fn finish_palette_new_slot(
        &mut self,
        row: SelectionRow,
        accepted: bool,
        task: Task<Message>,
    ) -> Task<Message> {
        if !accepted {
            if self.status.is_none() {
                drop(self.unavailable_palette_result());
            }
            self.refuse_in_palette();
            return task;
        }
        let key = match row {
            SelectionRow::Card(card) => entry_key(&Message::Palette(Action::FocusPane(card))),
            row => workspace_key(row),
        };
        self.close_palette_after_command(key);
        self.finish_palette_command(task)
    }

    /// Ranks `key` first among the palette's results from now on.
    fn remember_palette_recent(&mut self, key: String) {
        self.settings
            .palette_recents
            .retain(|recent| recent != &key);
        self.settings.palette_recents.insert(0, key);
        self.settings.palette_recents.truncate(24);
    }

    fn close_palette_after_command(&mut self, key: Option<String>) {
        if let Some(key) = key {
            self.remember_palette_recent(key);
        }
        self.palette.refusal = None;
        self.palette.command_run = None;
        self.palette.query = None;
        self.palette.reset_mode();
        self.palette.selected = None;
        self.refresh_palette();
    }

    fn finish_palette_command(&mut self, command: Task<Message>) -> Task<Message> {
        // Opening the settings file is not ranked, so nothing rewrites the
        // file while an editor is reading it.
        let changed = self.settings != *self.settings_persistence.base;
        let save = if self.settings_path.is_some() && changed {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        let command = Task::batch([command, save]);
        // A command can move focus to another pane synchronously. Give the
        // keyboard back, there or to where it was, before running the
        // command's explicit focus effects, which may instead land in a dialog
        // or another control.
        self.leave_window_overlay().chain(command)
    }

    fn palette_workspace_hold_reason(&self, message: &Message) -> Option<&'static str> {
        let reason = self.workspace_write_hold_reason()?;
        match message {
            Message::RunCommand(
                Command::NewTerminal | Command::NewEditor | Command::NewChannel,
            )
            | Message::MovePaneToChannel { .. } => Some(reason),
            // Where pages can't open here, the system browser shows it.
            Message::NewBrowser
                if cfg!(target_os = "linux") && self.browser_unavailable_reason().is_none() =>
            {
                Some(reason)
            }
            Message::RunCommand(Command::ReopenPane) => self
                .latest_reopen_candidate()
                .filter(|&card| !self.closed_pane_reopen_admitted(card))
                .map(|_| reason),
            _ => None,
        }
    }

    /// Whether the next key press is a shortcut being recorded or a key to
    /// filter the shortcuts by, rather than anything the shell acts on.
    pub(super) fn palette_records_keys(&self) -> bool {
        self.palette.listening.is_some()
    }

    /// Whether the palette answers Tab itself rather than the shell's
    /// focus traversal: while recording, and on the results, where Tab
    /// steps the selection as Down does and keyboard focus stays in the
    /// search field. Traversal would otherwise put focus on a row apart
    /// from the selection, so Enter and the key hints would describe
    /// different rows. A saved command's run page is a form, whose fields
    /// and buttons Tab moves between, within the page: it is a focus scope.
    pub(super) fn palette_owns_keyboard(&self) -> bool {
        self.palette_records_keys()
            || (self.palette.query.is_some() && self.palette.command_run.is_none())
    }

    /// Answers a key the palette or its shortcut recorder owns, with the
    /// projection the answer needs: one that moves only the palette's own
    /// selection or focus, or changes nothing, projects nothing. `None`
    /// when the key is not the palette's.
    #[cfg(test)]
    pub(super) fn palette_key_event(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<(Task<Message>, Projection)> {
        self.palette_key_event_captured(event, false)
    }

    /// The palette's answer to a key, which a widget in the window other
    /// than the palette's search field may have `captured` already, as a
    /// focused row captures the Enter it answers.
    pub(super) fn palette_key_event_captured(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        if self.palette_records_keys() {
            // Recording is globally visible, but a real dialog owns its
            // key before the recording or settings draft can change.
            if self.modal_is_open() {
                return None;
            }
            if is_escape_press(event) {
                return Some((self.cancel_listening(), self.palette_projection()));
            }
            // A pending Reassign is reached with the keyboard: Tab and
            // Shift+Tab move focus to it rather than being recorded, which
            // would withdraw the offer the user is navigating to. It is the
            // only control to reach meanwhile, so either direction lands on
            // it.
            if self.palette.reassign.is_some() && is_tab_press(event).is_some() {
                return Some((
                    focus_control(cagents_ui_settings::reassign_button()),
                    Projection::Unchanged,
                ));
            }
            if let keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            } = event
            {
                let space = keyboard::Key::Character(" ".into());
                // The Space that pressed the button which records isn't the
                // shortcut, however long it is held.
                if *key == space && crate::interaction::space_press_held() {
                    return Some((Task::none(), Projection::Unchanged));
                }
                let name = match key {
                    key if *key == space => Some("Space".into()),
                    keyboard::Key::Character(value) if value.chars().count() == 1 => {
                        workspace_widget::recordable_shortcut_character(key, *physical_key)
                            .map(|character| character.to_ascii_uppercase().to_string())
                            .or_else(|| {
                                (self.palette.listening == Some(Listening::Filter))
                                    .then(|| value.to_uppercase())
                            })
                    }
                    keyboard::Key::Named(name) => match name {
                        keyboard::key::Named::ArrowLeft => Some("Left".into()),
                        keyboard::key::Named::ArrowRight => Some("Right".into()),
                        keyboard::key::Named::ArrowUp => Some("Up".into()),
                        keyboard::key::Named::ArrowDown => Some("Down".into()),
                        keyboard::key::Named::Tab => Some("Tab".into()),
                        keyboard::key::Named::PageUp => Some("PageUp".into()),
                        keyboard::key::Named::PageDown => Some("PageDown".into()),
                        keyboard::key::Named::F1
                        | keyboard::key::Named::F2
                        | keyboard::key::Named::F3
                        | keyboard::key::Named::F4
                        | keyboard::key::Named::F5
                        | keyboard::key::Named::F6
                        | keyboard::key::Named::F7
                        | keyboard::key::Named::F8
                        | keyboard::key::Named::F9
                        | keyboard::key::Named::F10
                        | keyboard::key::Named::F11
                        | keyboard::key::Named::F12 => Some(format!("{name:?}")),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(name) = name {
                    let mut chord = String::new();
                    for name in settings::ModifierNames::CURRENT.held(
                        modifiers.control(),
                        modifiers.alt(),
                        modifiers.logo(),
                        modifiers.shift(),
                    ) {
                        chord.push_str(name);
                        chord.push('+');
                    }
                    chord.push_str(if name == "," {
                        "Comma"
                    } else if name == "+" {
                        "Plus"
                    } else {
                        &name
                    });
                    return Some((
                        match self.palette.recording().cloned() {
                            Some(recording) => self.record_shortcut(&recording, chord),
                            None => self.filter_by_key(event.clone(), chord),
                        },
                        Projection::Full,
                    ));
                }
                if matches!(key, keyboard::Key::Character(_)) {
                    self.palette.reassign = None;
                    self.palette.recording_error = Some(
                        "This key cannot trigger a shortcut. Use the number row for digit bindings."
                            .into(),
                    );
                    return Some((
                        focus_control(cagents_ui_settings::key_listener()),
                        Projection::Full,
                    ));
                }
            }
            return Some((Task::none(), Projection::Unchanged));
        }
        self.palette.query.as_ref()?;
        // The shortcut that opened the palette closes it again, and the
        // other one goes to its page, as in VS Code or Zed.
        if let Some(command @ (Command::CommandPalette | Command::RunSavedCommand)) =
            workspace_widget::global_shortcut(
                event,
                &self.settings.keyboard_shortcuts,
                self.focused_pane(),
            )
        {
            return Some((self.toggle_palette(command), self.palette_projection()));
        }
        if let Some(answer) = self.command_run_key(event, captured) {
            return Some(answer);
        }
        if is_escape_press(event) {
            return Some((
                self.update_palette(Action::Close),
                self.palette_projection(),
            ));
        }
        // Tab and Shift+Tab step the selection, as Down and Up do; focus
        // stays in the search field.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Tab),
            modifiers,
            ..
        } = event
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo()
        {
            return Some((
                self.step_palette_selection(if modifiers.shift() {
                    ListStep::Previous
                } else {
                    ListStep::Next
                }),
                Projection::Unchanged,
            ));
        }
        // A focused row answered this Enter by running its own entry, which
        // may have left the palette open, as a refused one does: choosing
        // the selection too would take a second action on one press.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            ..
        } = event
            && captured
        {
            return Some((Task::none(), Projection::Unchanged));
        }
        // Enter answers the page it was pressed on: held from one that
        // opened this, such as the entry that opened the commands, its
        // repeats choose nothing here.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            ..
        } = event
            && !self
                .input_focus
                .held_key
                .admits(event, held_key::Surface::Palette(self.palette.page()))
        {
            return Some((Task::none(), Projection::Unchanged));
        }
        // Ctrl+Enter opens the selected channel or pane in a new slot.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modifiers,
            ..
        } = event
            && *modifiers == keyboard::Modifiers::COMMAND
            && self
                .palette
                .selected
                .as_ref()
                .is_some_and(|selected| self.palette_new_slot_row(selected).is_some())
        {
            return Some((
                self.update_palette(Action::SubmitInNewSlot),
                Projection::Full,
            ));
        }
        // On a saved command, it changes what the command would run on.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modifiers,
            ..
        } = event
            && *modifiers == keyboard::Modifiers::COMMAND
            && let Some(id) = self.selected_saved_command()
            && self.command_subject(id).is_some()
        {
            return Some((
                self.update_command_run(command_run::Action::Ask(id)),
                Projection::Full,
            ));
        }
        // Shift+Enter edits the selected saved command, rather than run it.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modifiers,
            ..
        } = event
            && *modifiers == keyboard::Modifiers::SHIFT
            && let Some(id) = self.selected_saved_command()
        {
            return Some((
                self.update_command_run(command_run::Action::EditCommand(id)),
                Projection::Full,
            ));
        }
        let typed = self
            .palette
            .query
            .as_deref()
            .is_some_and(|query| !query.is_empty());
        if let Some(step) = ListStep::pressed_in_field(event, !typed) {
            return Some((self.step_palette_selection(step), Projection::Unchanged));
        }
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modifiers,
            ..
        } = event
            && modifiers.is_empty()
        {
            return Some((self.update_palette(Action::Submit), Projection::Full));
        }
        Some((Task::none(), Projection::Unchanged))
    }

    /// The window or the palette's surface lost the keyboard: once the
    /// compositor has had a moment to give it to the other, see whether the
    /// application still has it. A keyboard moving between the window and
    /// the surface leaves one, then enters the other.
    pub(super) fn palette_may_have_lost_keyboard(&self) -> Task<Message> {
        if !self.palette.is_open() {
            return Task::none();
        }
        cosmic::task::future(async {
            tokio::time::sleep(KEYBOARD_SETTLES).await;
            Message::Palette(Action::KeyboardLeft)
        })
    }

    /// Whether the window, or the palette's surface, has the keyboard:
    /// `Some(None)` if one has it, and `Some` of how much longer the
    /// palette's surface, just asked for, may yet be told it has it.
    fn application_keyboard(&self) -> Option<Option<Duration>> {
        if self.refresh_ui.focused {
            return Some(None);
        }
        #[cfg(target_os = "linux")]
        return self.overlay_keyboard();
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Reads the keys pressed next for the Keyboard settings, whose field for
    /// them takes the keyboard.
    fn listen_for_keys(&mut self, listening: Listening) -> Task<Message> {
        self.palette.stop_listening();
        self.palette.listening = Some(listening);
        focus_control(cagents_ui_settings::key_listener())
    }

    /// Reads no more keys, and gives the keyboard back to the control that
    /// asked for them. What was recorded before stays.
    fn cancel_listening(&mut self) -> Task<Message> {
        let listening = self.palette.listening.take();
        self.palette.stop_listening();
        match listening {
            None => Task::none(),
            Some(Listening::Filter) => focus_control(cagents_ui_settings::key_filter_button()),
            Some(Listening::Shortcut(Recording { field, replaces })) => {
                let place = replaces.and_then(|replaced| {
                    self.drafted_chords(field)
                        .iter()
                        .position(|chord| *chord == replaced)
                });
                focus_control(match place {
                    Some(place) => cagents_ui_settings::shortcut_button(field, place),
                    None => cagents_ui_settings::add_shortcut_button(field),
                })
            }
        }
    }

    /// Lists the shortcuts that `event`, which `chord` spells, triggers.
    fn filter_by_key(&mut self, event: keyboard::Event, chord: String) -> Task<Message> {
        self.palette.stop_listening();
        // It looks through every shortcut, so what was looked for before goes.
        let top = self.dispatch(Message::SelectSettingsCategory(SettingsCategory::Keyboard));
        self.palette.pressed_key_filter = Some(PressedKey { event, chord });
        Task::batch([top, focus_control(cagents_ui_settings::key_filter_button())])
    }

    /// Palette-local transitions update only `self.palette` (and close any
    /// chrome popup); unless the update tail must close or commit pending
    /// work, they leave every projected workspace surface untouched.
    pub(super) fn palette_projection(&self) -> Projection {
        if self.update_tail_may_close_or_commit() {
            Projection::Full
        } else {
            Projection::Unchanged
        }
    }

    /// Opens the palette's results on `query`, from closed or from any of
    /// its other pages, with the keyboard in its field.
    fn show_palette_page(&mut self, query: String) -> Task<Message> {
        self.show_palette_page_with_mode(query, |_| {})
    }

    fn show_palette_page_with_mode(
        &mut self,
        query: String,
        configure: impl FnOnce(&mut State),
    ) -> Task<Message> {
        crate::ui_trace::latency_to_next_frame("palette shown", Instant::now());
        self.chrome_ui.close();
        self.set_command_run_aside();
        let opens = !self.window_overlay_open();
        self.palette.open_page(query);
        self.palette.reset_mode();
        configure(&mut self.palette);
        self.refresh_palette();
        self.capture_first_palette_entry();
        let field = widget::Id::new("palette.query");
        // Another page of the open palette takes it from the palette itself.
        let focus = if opens {
            self.enter_window_overlay(field.clone())
        } else {
            iced::widget::operation::focus(field.clone()).map(cosmic::Action::App)
        };
        focus
            .chain(widget::text_input::move_cursor_to_end(field).map(cosmic::Action::App))
            .chain(self.reveal_palette_selection())
    }

    /// Whether the open palette shows everything it searches, as its own
    /// shortcut opens it, rather than the saved commands or a picker.
    fn palette_shows_everything(&self) -> bool {
        self.palette.command_run.is_none()
            && !self.palette_is_picker()
            && self
                .palette
                .query
                .as_deref()
                .is_some_and(|query| palette_query(query).0 != Some('/'))
    }

    /// `command`'s shortcut, pressed while the palette is open: on the page
    /// it opens, it closes the palette; on another, it goes to its page.
    fn toggle_palette(&mut self, command: Command) -> Task<Message> {
        match command {
            Command::CommandPalette if self.palette_shows_everything() => {
                self.update_palette(Action::Close)
            }
            Command::CommandPalette => self.show_palette_page(String::new()),
            _ => self.update_palette(Action::OpenCommands),
        }
    }

    /// Moves the selection by `step`, an arrow wrapping around, and scrolls
    /// it into view.
    pub(super) fn step_palette_selection(&mut self, step: ListStep) -> Task<Message> {
        let Some(next) = ROWS.step(
            step,
            self.selected_palette_index(),
            self.palette.matches.len(),
            self.palette.results.view_or(RESULTS_HEIGHT),
            Ends::Wrap,
        ) else {
            return Task::none();
        };
        self.select_palette_row(next);
        self.reveal_palette_selection()
    }

    /// Highlights the result at `index`, which Enter then takes.
    fn select_palette_row(&mut self, index: usize) {
        let selected = self
            .palette
            .results()
            .nth(index)
            .and_then(|entry| entry.identity.clone());
        self.palette.returning = None;
        self.palette.selected = selected;
    }

    /// The keys of `field` as the settings show them, saved or not.
    fn drafted_chords(&self, field: SettingsField) -> Vec<String> {
        let action = field.shortcut_action().expect("shortcut field");
        settings::parse_chords(
            self.settings_ui
                .draft
                .shortcut_value(action)
                .expect("shortcut draft"),
        )
    }

    fn record_shortcut(&mut self, recording: &Recording, chord: String) -> Task<Message> {
        self.palette.reassign = None;
        let field = recording.field;
        let (chords, place) = recording.record(self.drafted_chords(field), &chord);
        let value = settings::format_chords(&chords);
        match settings_update(&self.settings, field, &value) {
            SettingsDecision::Invalid(reason) => {
                self.palette.recording_error = Some(reason);
                if let Ok(binding) = settings::parse_shortcut(&chord)
                    && settings::shortcut_chord_refusal(binding).is_none()
                    && let Some(owner) =
                        self.settings
                            .keyboard_shortcuts
                            .actions()
                            .iter()
                            .position(|chords| {
                                chords.iter().any(|candidate| {
                                    settings::parse_shortcut(candidate).ok() == Some(binding)
                                })
                            })
                    && SettingsField::SHORTCUTS[owner] != field
                {
                    self.palette.reassign = Some((chord, owner));
                }
                // The offer to reassign the keys pressed before may have had it.
                focus_control(cagents_ui_settings::key_listener())
            }
            _ => {
                self.palette.stop_listening();
                Task::batch([
                    self.apply_setting_input(field, value),
                    focus_control(cagents_ui_settings::shortcut_button(field, place)),
                ])
            }
        }
    }

    /// Takes the keys just pressed from the shortcut that has them, for the
    /// one being recorded.
    fn reassign_shortcut(&mut self) -> Task<Message> {
        let (Some((chord, owner)), Some(recording)) = (
            self.palette.reassign.take(),
            self.palette.recording().cloned(),
        ) else {
            return Task::none();
        };
        let field = recording.field;
        let owner_field = SettingsField::SHORTCUTS[owner];
        let binding = settings::parse_shortcut(&chord).expect("recorded chord");
        let mut next = self.settings.clone();
        let mut remaining = self.drafted_chords(owner_field);
        remaining.retain(|chord| settings::parse_shortcut(chord).ok() != Some(binding));
        next.keyboard_shortcuts.set_action(owner, remaining.clone());
        let index = SettingsField::SHORTCUTS
            .iter()
            .position(|candidate| *candidate == field)
            .expect("shortcut");
        let (mine, place) = recording.record(self.drafted_chords(field), &chord);
        next.keyboard_shortcuts.set_action(index, mine.clone());
        let attempted = next.clone();
        match next.validate() {
            Ok(next) => {
                let previous = std::mem::replace(&mut self.settings, next);
                for (field, chords) in [(owner_field, &remaining), (field, &mine)] {
                    self.settings_ui
                        .draft
                        .set(field, settings::format_chords(chords));
                    self.settings_ui.pending.remove(&field);
                    self.settings_ui.invalid.remove(&field);
                }
                self.retry_shortcut_drafts();
                self.palette.stop_listening();
                let save = self.save_settings_task(false);
                self.refresh_settings_feedback();
                Task::batch([
                    save,
                    self.synchronize_settings(&previous),
                    focus_control(cagents_ui_settings::shortcut_button(field, place)),
                ])
            }
            Err(_) => {
                self.palette.recording_error = Some(
                    if remaining.is_empty() && settings::shortcut_required(owner) {
                        format!(
                            "{} always needs a shortcut. Give it another one first.",
                            owner_field.label()
                        )
                    } else {
                        refusal(field, &attempted)
                            .or_else(|| refusal(owner_field, &attempted))
                            .unwrap_or_else(|| "Couldn’t save it. Check the other settings.".into())
                    },
                );
                focus_control(cagents_ui_settings::key_listener())
            }
        }
    }

    fn capture_first_palette_entry(&mut self) {
        self.palette.returning = None;
        let first = self
            .palette
            .results()
            .next()
            .and_then(|entry| entry.identity.clone());
        self.palette.selected = first;
    }

    /// Where the selection is among the results the palette shows.
    /// The saved command the palette's selection runs, if it runs one.
    fn selected_saved_command(&self) -> Option<uuid::Uuid> {
        let index = self.selected_palette_index()?;
        match self.palette.results().nth(index)?.identity {
            Some(EntryIdentity::SavedCommand(id)) => Some(id),
            _ => None,
        }
    }

    fn selected_palette_index(&self) -> Option<usize> {
        let selected = self.palette.selected.as_ref()?;
        self.palette
            .results()
            .position(|entry| selected.matches(&entry.message))
    }

    /// Builds the open palette's results again from the workspace, keeping
    /// its query. A closed palette keeps none.
    pub(super) fn refresh_palette(&mut self) {
        if self.palette.query.is_none() {
            self.palette.entries = Vec::new();
            self.palette.matches = Vec::new();
            return;
        }
        let moving = self.palette_is_picker();
        let recents = RecentRanks::from_recents(&self.settings.palette_recents);
        self.palette.entries = self
            .palette_candidates(true)
            .into_iter()
            .map(|candidate| self.palette_entry(candidate, moving, true, &recents))
            .collect();
        self.follow_selected_workspace();
        self.filter_palette();
        self.highlight_returning_entry();
    }

    /// Keeps the highlight on its workspace when a repository read has since
    /// learned more of the checkout, which changes the result's identity.
    /// One that is no longer the workspace chosen isn't followed.
    fn follow_selected_workspace(&mut self) {
        let Some(EntryIdentity::Workspace(selected)) = &self.palette.selected else {
            return;
        };
        if selected.resolve(&self.sidebar_model).is_none() {
            return;
        }
        let row = selected.row();
        let current = self.palette.entries.iter().find_map(|entry| {
            entry.identity.as_ref().filter(|identity| {
                matches!(identity, EntryIdentity::Workspace(current) if current.row() == row)
            })
        });
        if let Some(current) = current.cloned() {
            self.palette.selected = Some(current);
        }
    }

    /// Shows the saved commands just read. The first is highlighted if none
    /// was there to be, or if "Load commands again" was and went with the
    /// failure it answered. An Enter still held doesn't run it.
    pub(super) fn show_read_commands(&mut self) {
        self.refresh_palette();
        if matches!(
            self.palette.selected,
            None | Some(EntryIdentity::LoadCommandsAgain)
        ) && !self.awaits_returning_entry()
            && self.selected_palette_index().is_none()
            && !self.palette.matches.is_empty()
        {
            self.capture_first_palette_entry();
            self.input_focus.held_key.forget();
        }
    }

    /// Matches the results already built against the query.
    fn filter_palette(&mut self) {
        // The line the query names is a result of its own, not one of those
        // built when the palette opened.
        self.palette.entries.retain(|entry| entry.category != ':');
        if let Some(entry) = self.queried_line() {
            let entry = self.palette_entry(entry, false, true, &RecentRanks::from_recents(&[]));
            self.palette.entries.push(entry);
        }
        let matches = self.palette_matches(&self.palette.entries);
        // With nothing to list, the results' scrollable goes, and comes back
        // at the top.
        if matches.is_empty() {
            self.palette.results.reset();
        }
        self.palette.matches = matches;
    }

    /// The result for a query that names a line, as `:42` does.
    fn queried_line(&self) -> Option<(String, Detail, Message)> {
        if self.palette_is_picker() {
            return None;
        }
        let query = self.palette.query.as_deref()?;
        let (label, detail, message) = match palette_query(query) {
            (Some(':'), line) => self.palette_line_result(&format!(":{line}")),
            _ => self.palette_line_result(query),
        }?;
        Some((label, detail.into(), message))
    }

    /// Whether the palette is a picker, the move picker or the slot
    /// picker, whose query is matched literally, without the `/`, `>`, `@`
    /// and `#` categories.
    fn palette_is_picker(&self) -> bool {
        self.palette.move_pane.is_some() || self.palette.slot_pick.is_some()
    }

    fn palette_entry(
        &self,
        (label, detail, message): (String, Detail, Message),
        moving: bool,
        live_status: bool,
        recents: &RecentRanks,
    ) -> Entry {
        let recent = recents.rank(&message);
        let common = match message {
            Message::RunCommand(Command::NewTerminal) => 0,
            Message::RunCommand(Command::NewThread) => 1,
            Message::RunCommand(Command::OpenSettings) => 2,
            _ => 3,
        };
        let (prefix, searchable) = split_search_label(&label, moving);
        let search = matching::lowercase(searchable);
        Entry {
            prefix,
            search,
            also: ranking::other_names(&message),
            choices: self.palette_choices(&message),
            kind: ranking::Kind::of(&message),
            label,
            detail: match message {
                Message::Palette(Action::FocusPane(card))
                | Message::Slots(slots::Action::Choose { card, .. })
                    if live_status =>
                {
                    Detail::PaneStatus(card)
                }
                _ => detail,
            },
            identity: EntryIdentity::capture(&message),
            category: entry_category(&message),
            rank: match message {
                Message::Slots(slots::Action::Choose { card, .. }) => {
                    self.slot_pick_rank(card, recent)
                }
                _ => (recent, common),
            },
            message,
        }
    }

    /// The names of a choice `message` leads to, for one people know by
    /// another name than the command's, while the chat in front offers it.
    fn palette_choices(&self, message: &Message) -> &'static [&'static str] {
        match message {
            Message::RunCommand(Command::ChatPermissions)
                if self.composing_chat_offers_allowed_only() =>
            {
                ranking::ALLOWED_ONLY_NAMES
            }
            _ => &[],
        }
    }

    /// The indices of the `entries` the query matches, best first; equal
    /// matches keep their order. See [`ranking`] for what comes first.
    fn palette_matches(&self, entries: &[Entry]) -> Vec<usize> {
        let moving = self.palette_is_picker();
        let (category, query) =
            palette_mode_query(self.palette.query.as_deref().unwrap_or(""), moving);
        // There only while the query names a line, which nothing answers
        // better.
        let line = entries.iter().position(|entry| entry.category == ':');
        if category == Some(':') {
            return line.into_iter().collect();
        }
        let query = matching::lowercase(query);
        let picked = moving.then(|| crate::search_match::PreparedQuery::new(&query));
        let picked_move = if moving {
            strip_label_prefix_ascii(&query, MOVE_PANE_PREFIX)
                .map(crate::search_match::PreparedQuery::new)
        } else {
            None
        };
        let ranked = (!moving).then(|| ranking::Query::new(&query));
        let mut scored: Vec<_> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                if entry.identity == Some(EntryIdentity::LoadCommandsAgain) {
                    return None;
                }
                if category.is_some_and(|category| entry.category != category)
                    || Some(index) == line
                {
                    return None;
                }
                let (recent, common) = entry.rank;
                let score = match &picked {
                    Some(picked) => {
                        let direct = score_prepared(&entry.search, picked);
                        let stripped = picked_move
                            .as_ref()
                            .filter(|_| entry.prefix == MOVE_PANE_PREFIX)
                            .and_then(|rest| rest.score(&entry.search));
                        match (direct, stripped) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        }?
                    }
                    None => 0,
                };
                let ((quality, lead), kind) = match &ranked {
                    Some(ranked) if !query.is_empty() => {
                        #[cfg(test)]
                        SCORES.with(|scores| scores.set(scores.get() + 1));
                        (
                            ranked.rate(entry.prefix, &entry.search, entry.also, entry.choices)?,
                            entry.kind,
                        )
                    }
                    _ => {
                        // Nothing typed says what kind of thing is wanted: what
                        // was used last leads.
                        ((ranking::Quality::Named, 0), ranking::Kind::Command)
                    }
                };
                // Of two that answer alike, the shorter is the closer.
                let length = if query.is_empty() || moving {
                    0
                } else {
                    entry.search.len()
                };
                Some(((score, quality, kind, lead, recent, common, length), index))
            })
            .collect();
        scored.sort_by_key(|(key, _)| *key);
        let mut matches: Vec<_> = (line.into_iter())
            .chain(scored.into_iter().map(|(_, index)| index))
            .collect();
        // The way out of a list that failed to load stays below the commands
        // whatever is typed: nothing typed can match what isn't there.
        if category == Some('/') {
            matches.extend(
                entries
                    .iter()
                    .position(|entry| entry.identity == Some(EntryIdentity::LoadCommandsAgain)),
            );
        }
        matches
    }

    fn palette_detail<'a>(&self, detail: &'a Detail) -> Cow<'a, str> {
        match detail {
            Detail::Text(text) | Detail::Shortcut { text, .. } => text.into(),
            Detail::PaneStatus(card) => self.palette_pane_status(*card).into(),
        }
    }

    /// How wide the palette or rename open over the window is drawn.
    #[cfg(target_os = "linux")]
    pub(super) fn window_overlay_width(&self) -> f32 {
        if self.palette.query.is_some() {
            PALETTE_WIDTH
        } else {
            super::chrome_ui::RENAME_WIDTH
        }
    }

    /// Puts the keyboard back where the palette or rename open over the
    /// window had it: their surface, opening, had none to take it.
    #[cfg(target_os = "linux")]
    pub(super) fn refocus_window_overlay(&mut self) -> Task<Message> {
        if let Some(focus) = self.command_run_focus() {
            return focus;
        }
        if self.palette.query.is_some() {
            return iced::widget::operation::focus(widget::Id::new("palette.query"))
                .map(cosmic::Action::App)
                .chain(self.reveal_palette_selection());
        }
        let rename = widget::Id::new(super::chrome_ui::RENAME_INPUT);
        let focus = iced::widget::operation::focus(rename.clone());
        // The title it opens with is selected to be typed over, once:
        // shown again, it keeps the draft as the reader left it.
        if self.window_overlay_was_shown() {
            focus.map(cosmic::Action::App)
        } else {
            focus
                .chain(iced::widget::operation::select_all(rename))
                .map(cosmic::Action::App)
        }
    }

    /// Scrolls the results just far enough to show the selection. The
    /// offset they will report is taken at once, so the frame drawn before
    /// they report it builds the rows scrolled to rather than blank room.
    fn reveal_palette_selection(&mut self) -> Task<Message> {
        let Some(index) = self.selected_palette_index() else {
            return Task::none();
        };
        let palette = &mut self.palette;
        let results = &mut palette.results;
        if results.view() > 0.0 {
            results.scroll_to(ROWS.reveal(
                index,
                results.view(),
                palette.matches.len(),
                results.current(),
            ));
        }
        crate::interaction::reveal_list_selection(
            widget::Id::new("palette.commands"),
            index,
            ROWS.height,
            ROWS.gap,
        )
    }

    fn palette_pane_rows(
        &self,
        live_status: bool,
    ) -> Vec<(CardId, String, Cow<'static, str>, Detail)> {
        // All lookups live for this immutable entry build. Preserve each
        // resolver's first match without scanning memberships for every pane.
        let mut cards = HashMap::new();
        for card in &self.durable.cards {
            cards.entry(card.id).or_insert(card);
        }
        // Match card_state's validated index preference, including its fallback
        // when a restored index is absent or stale.
        for (id, index) in &self.card_indices.positions {
            if let Some(card) = self.durable.cards.get(*index).filter(|card| card.id == *id) {
                cards.insert(*id, card);
            }
        }
        let mut projects = HashMap::new();
        for project in &self.sidebar_model.projects {
            projects.entry(project.id).or_insert(project);
        }
        let mut worktree_labels = HashMap::new();
        for project in projects.values() {
            for worktree in &project.worktrees {
                worktree_labels
                    .entry((project.id, worktree.id))
                    .or_insert_with(|| format!("{} · {}", worktree.label(), project.name));
            }
        }
        let mut path_labels = HashMap::new();
        for project in &self.sidebar_model.projects {
            // worktree_at prefers a folder binding over rows at the same path.
            // A binding without a corresponding row still reserves that path.
            if let Some(key) = project.folder_key() {
                path_labels
                    .entry(project.repository.as_path())
                    .or_insert_with(|| {
                        worktree_labels
                            .get(&(key.project_id, key.worktree_id))
                            .map(String::as_str)
                    });
            }
            for worktree in &project.worktrees {
                path_labels
                    .entry(worktree.path.as_path())
                    .or_insert_with(|| {
                        worktree_labels
                            .get(&(project.id, worktree.id))
                            .map(String::as_str)
                    });
            }
        }
        let channel_places: Vec<(&str, Option<&str>)> = self
            .durable
            .channels
            .iter()
            .map(|channel| {
                (
                    channel.title.as_str(),
                    projects
                        .get(&channel.project_id)
                        .map(|project| project.name.as_str()),
                )
            })
            .collect();
        let mut pane_channels = HashMap::new();
        for (channel, &place) in self.durable.channels.iter().zip(&channel_places) {
            let primary = channel.cards.iter().copied().find(|id| {
                cards.get(id).is_some_and(|card| {
                    card.existence.is_open() && matches!(card.kind, CardKind::Chat(_))
                })
            });
            for id in &channel.cards {
                let entry = pane_channels.entry(*id).or_insert((place, None));
                // Empty channels count for ownership but never supply a title.
                if !channel.title.is_empty() && entry.1.is_none() {
                    entry.1 = Some((channel, primary));
                }
            }
        }
        let roots = self.indexed_worktree_roots();
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| {
                let title = self.card_display_title_in_channel(card, || {
                    let (channel, primary) = pane_channels.get(&card.id)?.1?;
                    (primary == Some(card.id)).then_some(channel)
                });
                let checkout = (!pane_channels.contains_key(&card.id))
                    .then(|| self.unchanneled_card_worktree_indexed(card, &roots))
                    .flatten();
                // A checkout names where a shell is, so its title need not.
                let title = self
                    .titled_beside_place(
                        card,
                        self.chrome_ui.chat_names.shown(card.id, title),
                        checkout,
                    )
                    .to_owned();
                let place = pane_channels
                    .get(&card.id)
                    .map(|((channel_title, project_name), _)| {
                        let show_channel = !channel_title.is_empty() && *channel_title != title;
                        match (show_channel, *project_name) {
                            (true, Some(project)) => {
                                Cow::Owned(format!("{channel_title} · {project}"))
                            }
                            (true, None) => Cow::Owned((*channel_title).to_owned()),
                            (false, Some(project)) => Cow::Owned(project.to_owned()),
                            (false, None) if !channel_title.is_empty() => {
                                Cow::Owned((*channel_title).to_owned())
                            }
                            (false, None) => Cow::Borrowed("Global"),
                        }
                    })
                    .or_else(|| {
                        checkout.map(|path| {
                            path_labels.get(path).copied().flatten().map_or_else(
                                || {
                                    Cow::Owned(
                                        path.file_name()
                                            .unwrap_or(path.as_os_str())
                                            .to_string_lossy()
                                            .into_owned(),
                                    )
                                },
                                |label| Cow::Owned(label.to_owned()),
                            )
                        })
                    });
                let place = place.unwrap_or(Cow::Borrowed("Global"));
                let detail = if live_status {
                    Detail::PaneStatus(card.id)
                } else {
                    self.palette_pane_status(card.id).into()
                };
                (card.id, title, place, detail)
            })
            .collect()
    }

    fn palette_pane_entries(&self, live_status: bool) -> Vec<(String, Detail, Message)> {
        self.palette_pane_rows(live_status)
            .into_iter()
            .map(|(id, title, place, detail)| {
                (
                    format!("Focus pane: {title} · {place}"),
                    detail,
                    Message::Palette(Action::FocusPane(id)),
                )
            })
            .collect()
    }

    /// What `card`'s agent does, in the words every other view says it, and
    /// whether it has news. An idle pane says nothing, so the panes doing
    /// something, or waiting on the reader, stand out among the rest.
    fn palette_pane_status(&self, card: CardId) -> String {
        use crate::agent::standing::Standing;
        let unread = self.sidebar_state.has_card_update(card);
        let standing = self
            .card_state(card)
            .and_then(|card| self.card_agent(card))
            .map(|(_, standing)| standing)
            .filter(|standing| {
                !matches!(
                    standing,
                    Standing::Idle | Standing::Running | Standing::NotRunning
                )
            });
        let words = standing.map(|standing| match standing {
            Standing::Background => self
                .palette_pane_background(card)
                .unwrap_or_else(|| standing.words().to_owned()),
            _ => standing.words().to_owned(),
        });
        match words {
            Some(words) if unread => format!("{words} · Unread"),
            Some(words) => words,
            None if unread => "Unread".into(),
            None => String::new(),
        }
    }

    /// What `card`'s resting agent left running, by name, as its sidebar row
    /// says it.
    fn palette_pane_background(&self, card: CardId) -> Option<String> {
        let (state, background) = self.sidebar_state.card_background(card)?;
        Some(background.sentence(state, crate::chat::now_ms().unwrap_or_default()))
    }

    /// The results the query matches, best first, built afresh from the
    /// workspace rather than read from what the palette keeps.
    pub(super) fn palette_entries(&self) -> Vec<(String, String, Message)> {
        let mut candidates = self.palette_candidates(false);
        candidates.extend(self.queried_line());
        self.filter_palette_entries(candidates)
    }

    /// Everything the palette can offer, unranked.
    fn palette_candidates(&self, live_status: bool) -> Vec<(String, Detail, Message)> {
        // The projection oracle's own full projection builds them too.
        #[cfg(test)]
        if !super::projection_oracle::verifying() {
            CANDIDATE_BUILDS.with(|builds| builds.set(builds.get() + 1));
        }
        if let Some(card) = self.palette.move_pane {
            return self.pane_move_palette_entries(card);
        }
        if let Some(pick) = self.palette.slot_pick {
            return self.slot_pick_palette_entries(pick, live_status);
        }
        let to_look_at = self.agents_to_look_at().stop_count();
        let mut entries: Vec<_> = workspace_widget::GLOBAL_SHORTCUT_DESCRIPTORS
            .iter()
            // The palette is open already, and lists the saved commands
            // themselves under `/`.
            .filter(|descriptor| {
                !matches!(
                    descriptor.action,
                    Command::CommandPalette | Command::RunSavedCommand
                )
            })
            .filter(|descriptor| descriptor.scope.applies_to(self.focused_pane()))
            .filter(|descriptor| self.command_can_run(descriptor.action))
            // Offered only where some pane has an inspector, and named for
            // what it would do now.
            .filter_map(|descriptor| {
                let label = match descriptor.action {
                    Command::ToggleAllInspectors => match self.strip_inspectors_state() {
                        None => return None,
                        Some(open) => pane_inspector::all_inspectors_label(open),
                    },
                    Command::ToggleWorkspace if !self.slots_enabled() => return None,
                    Command::ToggleCheckouts if !self.sidebar_checkouts_enabled() => return None,
                    // Offered where there is a worktree to open; the New tab
                    // menu says what it needs otherwise.
                    Command::NewEditor if self.editor_worktree().is_none() => return None,
                    // The second shortcut to what `OpenCandidates` lists.
                    Command::OpenWorktrees => return None,
                    Command::ToggleWorkspace if self.slots_shown() => "Leave workspace",
                    Command::ToggleWorkspace => "Enter workspace",
                    Command::CloseFocusedCard
                        if self
                            .workspace
                            .focused()
                            .is_some_and(|card| self.is_workspace_slot(card)) =>
                    {
                        "Remove from workspace"
                    }
                    Command::ToggleTabFocus if self.tab_moves_focus => "Turn off Tab moves focus",
                    Command::ToggleTabFocus => "Turn on Tab moves focus",
                    command if command.assigned_slot().is_some() && !self.slots_shown() => {
                        return None;
                    }
                    _ => descriptor.label,
                };
                let label = match descriptor.action {
                    Command::NextDecision | Command::PreviousDecision if to_look_at == 0 => {
                        return None;
                    }
                    Command::NextDecision => format!("{label} ({to_look_at})"),
                    _ => label.to_owned(),
                };
                Some((descriptor, label))
            })
            .map(|(descriptor, label)| {
                (
                    label,
                    Detail::shortcut(&workspace_widget::shortcut_keys_in(
                        workspace_widget::bound_action(
                            descriptor.action,
                            &self.settings.keyboard_shortcuts,
                        ),
                        &self.settings.keyboard_shortcuts,
                        self.focused_pane(),
                    )),
                    Message::RunCommand(descriptor.action),
                )
            })
            .collect();
        if let Some(card) = self.workspace.focused()
            && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.editor_focus_target(card).is_some())
        {
            for (label, chord, forward) in [
                ("Next diagnostic", "F8", true),
                ("Previous diagnostic", "Shift+F8", false),
            ] {
                entries.push((
                    label.into(),
                    Detail::shortcut(&[chord.to_owned()]),
                    Message::Repository(RepositoryAction::Language {
                        card,
                        action: repository_widget::EditorLspAction::Diagnostic(forward),
                    }),
                ));
            }
        }
        if let Some(card) = self
            .workspace
            .focused()
            .filter(|card| self.pane_can_commit(*card))
        {
            entries.push((
                "Commit changes".into(),
                "Write the message in source control".into(),
                Message::ContextSection(context_sections::Action::Commit(card)),
            ));
        }
        // A chat's inspector lists no changes; its bar's View changes opens
        // them in an editor, where they are committed.
        if let Some(card) = self.workspace.focused()
            && let Some(view) = self
                .inspector_toolbar_entries(card, crate::device::is_remote())
                .into_iter()
                .find(|entry| entry.kind == inspector_toolbar::Kind::ViewChanges)
            && let Ok(action) = view.press
        {
            entries.push((
                view.title,
                "In an editor beside the chat".into(),
                Message::InspectorToolbar(action),
            ));
        }
        if let Some(project) = self
            .project_in_front()
            .filter(|project| !self.project_elsewhere(*project))
            .and_then(|project| self.sidebar_model.project(project))
            .filter(|project| project.kind == ProjectKind::Git)
        {
            entries.push((
                "New worktree".into(),
                format!("In {}", project.name).into(),
                Message::Sidebar(SidebarAction::NewWorktree {
                    project_id: project.id,
                    repository: project.repository.clone(),
                }),
            ));
        }
        if let Some((channel_id, channel_title)) = self.active_palette_channel() {
            entries.push((
                "Rename channel".into(),
                channel_title.clone().into(),
                Message::Sidebar(SidebarAction::RenameChannel(channel_id)),
            ));
            entries.push((
                "Delete channel".into(),
                channel_title.into(),
                Message::Sidebar(SidebarAction::DeleteChannel { channel_id }),
            ));
        }
        entries.push((
            if self.browser_is_external_only() {
                "Open in system browser"
            } else {
                start_ui::NEW_BROWSER
            }
            .into(),
            String::new().into(),
            Message::NewBrowser,
        ));
        #[cfg(target_os = "linux")]
        if !self.browser_is_external_only() {
            entries.push((
                "Import browser logins".into(),
                "Copy cookies from other browsers".into(),
                Message::BrowserImport(browser_import_ui::Action::Open),
            ));
        }
        if let Some(card) = self.workspace.focused() {
            entries.extend(self.pane_menu_palette_entries(card));
        }
        if self.slots_shown() && !self.slots_full() {
            entries.push((
                "Add workspace slot".into(),
                "Choose an open pane for a new slot".into(),
                Message::Slots(slots::Action::Pick(slots::Pick::Add)),
            ));
        }
        entries.push((
            "Open Accounts".into(),
            "Sign in, see usage and choose what new chats use".into(),
            Message::AccountUi(account_ui::Action::OpenPane),
        ));
        entries.extend(SettingsCategory::listed().map(|page| {
            (
                format!("Settings: {}", page.label()),
                String::new().into(),
                Message::Palette(Action::OpenSettingsPage(page)),
            )
        }));
        entries.push((
            "Open settings.toml".into(),
            "Edit the settings file".into(),
            Message::Palette(Action::OpenSettingsFile),
        ));
        let decisions = self.sidebar_state.decisions();
        if decisions.failed > 0 {
            entries.push((
                "Next failed chat".into(),
                super::decision_inbox::failed_detail(decisions).into(),
                Message::Sidebar(SidebarAction::NextFailed),
            ));
        }
        let unread = self.sidebar_state.unread_updates().len();
        if unread > 0 {
            entries.push((
                "Mark all as read".into(),
                format!("{unread} unread").into(),
                Message::Sidebar(SidebarAction::MarkAllRead),
            ));
        }
        entries.push((
            "Resume chat".into(),
            "Search saved chats".into(),
            Message::ResumeConversation(resume_ui::Action::Open),
        ));
        use crate::commands::Accepts;
        let [anywhere, pull_request, issue] =
            [Accepts::Nothing, Accepts::PullRequest, Accepts::Issue]
                .map(|accepts| self.command_context(accepts));
        // Rows name the project of a pull request in any but this one.
        let here = self.workspace_context();
        entries.extend(self.commands.rows.iter().map(|command| {
            let context = match command.accepts {
                Accepts::Nothing => &anywhere,
                Accepts::PullRequest => &pull_request,
                Accepts::Issue => &issue,
            };
            (
                command.name.clone(),
                command_run::detail(command, context, &here).into(),
                Message::Palette(Action::SavedCommand(command_run::Action::Choose(
                    command.id,
                ))),
            )
        }));
        entries.push((
            "New command".into(),
            "Save instructions to run again".into(),
            Message::Palette(Action::SavedCommand(command_run::Action::New)),
        ));
        entries.push((
            "Manage commands".into(),
            "Edit, remove and approve commands".into(),
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)),
        ));
        if matches!(self.commands.catalog, crate::command_ui::Catalog::Failed(_)) {
            entries.push((
                "Load commands again".into(),
                String::new().into(),
                Message::Palette(Action::SavedCommand(command_run::Action::LoadAgain)),
            ));
        }
        entries.extend(self.palette_pane_entries(live_status));
        if let Some(card) = self.workspace.focused() {
            entries.extend(self.pane_move_palette_entries(card));
        }
        let open =
            |current| Message::Sidebar(SidebarAction::ActivateRow(Activation::open(current)));
        entries.extend(self.sidebar_model.bots.iter().map(|bot| {
            (
                format!("Open bot: {}", bot.name),
                String::new().into(),
                Message::Sidebar(SidebarAction::OpenBot(bot.id)),
            )
        }));
        for project in &self.sidebar_model.projects {
            if let Some(page) = Activation::project_heading(project).filter(Activation::navigates) {
                entries.push((
                    format!("Open project: {}", project.name),
                    String::new().into(),
                    Message::Sidebar(SidebarAction::ActivateRow(page)),
                ));
            }
            if project.lists_pull_requests() {
                let reviews = project.reviews_requested();
                entries.push((
                    format!("Pull requests in {}", project.name),
                    if reviews == 0 {
                        String::new()
                    } else {
                        format!("{reviews} to review")
                    }
                    .into(),
                    Message::Sidebar(SidebarAction::BrowsePullRequests {
                        project_id: project.id,
                    }),
                ));
            }
            for channel in &project.channels {
                entries.push((
                    format!("Open channel: {} · {}", channel.title, project.name),
                    String::new().into(),
                    open(Current::Channel(project, channel)),
                ));
            }
            for worktree in &project.worktrees {
                entries.push((
                    format!("Open worktree: {} · {}", worktree.label(), project.name),
                    String::new().into(),
                    open(Current::Worktree(project, worktree)),
                ));
            }
        }
        entries
    }

    /// The channel currently shown in the workspace, when the palette may
    /// rename or delete it.
    fn active_palette_channel(&self) -> Option<(crate::model::ChannelId, String)> {
        if self.slots_shown() {
            return None;
        }
        let id = self.durable.active_channel?;
        if self.channel_ui.is_deleting(id) || self.channel_elsewhere(id) {
            return None;
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let title = channel_ui::channel_display_title(
            channel,
            self.sidebar_model.project(channel.project_id),
        )
        .into_owned();
        Some((id, title))
    }

    /// What the tab menu of `card`, the pane in front, offers that no
    /// shortcut does, while it would do something.
    fn pane_menu_palette_entries(&self, card: CardId) -> Vec<(String, Detail, Message)> {
        let mut entries = Vec::new();
        if let Some(path) = self.pane_path(card) {
            entries.push((
                "Copy path".into(),
                // The folder or file by name: a row has no room for all of it.
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
                    .into(),
                Message::ChromeUi(chrome_ui::Action::CopyPath(card)),
            ));
        }
        // In the workspace the other panes belong to other places, and the
        // tab menu doesn't offer to close them either.
        let others = self
            .workspace
            .shown()
            .filter(|other| *other != card)
            .count();
        if others > 0 && !self.is_workspace_slot(card) {
            entries.push((
                "Close other panes".into(),
                if others == 1 {
                    "1 pane".to_owned()
                } else {
                    format!("{others} panes")
                }
                .into(),
                Message::ChromeUi(chrome_ui::Action::CloseOthers(card)),
            ));
        }
        if self.is_workspace_slot(card) {
            entries.push((
                "Choose another pane for this slot".into(),
                "Replace this slot in the workspace".into(),
                Message::Slots(slots::Action::Pick(slots::Pick::Replace(card))),
            ));
            if let Some(label) = self.slot_home_label(card) {
                entries.push((
                    label.into(),
                    "Leave workspace for this pane".into(),
                    Message::Slots(slots::Action::OpenInChannel(card)),
                ));
            }
        }
        if let Some(target) = self.chat_fork_target(card) {
            entries.push((
                "Fork chat".into(),
                "Choose where to branch off".into(),
                Message::ChatUi(chat_ui::Action::BranchPicker(target, true)),
            ));
        }
        entries
    }

    /// Whether `command` would do something now. One that would not is left
    /// out of the results rather than offered and then ignored. Only what
    /// the pane in front doesn't already decide is asked here; see
    /// [`workspace_widget::ShortcutScope`].
    fn command_can_run(&self, command: Command) -> bool {
        let focused = self.workspace.focused();
        // Where the pane in front is among those shown, and how many are.
        let place = || {
            let position = self
                .workspace
                .shown()
                .position(|card| Some(card) == focused)?;
            Some((position, self.workspace.shown().count()))
        };
        match command {
            Command::ChatAccount | Command::ChatModel | Command::ChatPermissions => {
                focused.is_some_and(|card| self.chat_control_opens(card, command))
            }
            Command::Dictate => crate::dictation::available(),
            Command::FilterAttention => !self.sidebar_model.projects.is_empty(),
            Command::ToggleCheckouts => self.has_git_project(),
            Command::FocusProjectSearch => {
                sidebar::search_is_reachable(&self.sidebar_model, self.projects_sidebar_mode())
            }
            Command::RenamePane | Command::CloseFocusedCard => focused.is_some(),
            Command::EndChat => focused.is_some_and(|card| self.holds_agent(card)),
            Command::ClonePane => focused
                .and_then(|card| self.card_state(card))
                .is_some_and(|card| card.existence.is_open() && !card.kind.is_utility()),
            Command::MovePaneLeft
            | Command::FocusAdjacent(crate::workspace::FocusDirection::Left) => {
                place().is_some_and(|(position, _)| position > 0)
            }
            Command::MovePaneRight
            | Command::FocusAdjacent(crate::workspace::FocusDirection::Right) => {
                place().is_some_and(|(position, shown)| position + 1 < shown)
            }
            Command::ReopenPane => self.latest_reopen_candidate().is_some(),
            Command::FocusPane1
            | Command::FocusPane2
            | Command::FocusPane3
            | Command::FocusPane4
            | Command::FocusPane5
            | Command::FocusPane6
            | Command::FocusPane7
            | Command::FocusPane8
            | Command::FocusPane9 => self
                .pane_named_by(command)
                .is_some_and(|card| Some(card) != focused),
            Command::CyclePaneWidth => focused.is_some_and(|card| {
                self.workspace
                    .next_width_preset(card, self.panes_side_by_side())
                    .is_some()
            }),
            Command::FitPanes => self
                .workspace
                .fitted_width(self.panes_side_by_side())
                .is_some(),
            Command::CycleWorkspace(_) => {
                let places = self.sidebar_model.projects.iter().map(|project| {
                    usize::from(project.kind == ProjectKind::Folder)
                        + project.channels.len()
                        + project.worktrees.len()
                });
                places.sum::<usize>() > 1
            }
            Command::FindInPane => self.focused_pane_can_find(),
            Command::GoBack => self.can_travel(repository_widget::Travel::Back),
            Command::GoForward => self.can_travel(repository_widget::Travel::Forward),
            Command::GoToLine => self.line_count_in_front().is_some(),
            Command::SearchFiles => self.file_search_pane().is_some(),
            _ => true,
        }
    }

    /// Whether any open project is a Git repository with checkouts to show or hide.
    fn has_git_project(&self) -> bool {
        self.sidebar_model
            .projects
            .iter()
            .any(|project| project.kind == ProjectKind::Git)
    }

    /// The pane a Focus pane shortcut goes to, if the window shows as many.
    fn pane_named_by(&self, command: Command) -> Option<CardId> {
        let index = match command {
            Command::FocusPane1 => 0,
            Command::FocusPane2 => 1,
            Command::FocusPane3 => 2,
            Command::FocusPane4 => 3,
            Command::FocusPane5 => 4,
            Command::FocusPane6 => 5,
            Command::FocusPane7 => 6,
            Command::FocusPane8 => 7,
            Command::FocusPane9 => 8,
            _ => return None,
        };
        self.workspace.shown().nth(index)
    }

    /// Whether the pane in front has something Find in pane searches.
    fn focused_pane_can_find(&self) -> bool {
        if self.focused_findable_repository_card().is_some() {
            return true;
        }
        let runtime = self
            .workspace
            .focused()
            .and_then(|card| self.cards.get(&card));
        match runtime {
            // A project's page takes the settings' place without their search.
            Some(CardRuntime::Settings) => self.project_page.project().is_none(),
            Some(CardRuntime::Work | CardRuntime::Chat(_) | CardRuntime::Terminal(_)) => true,
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(_)) => true,
            _ => false,
        }
    }

    /// The slot picker's results: every open pane no slot shows, with its
    /// title leading and its channel/project origin deduplicated so a primary
    /// chat never repeats its own channel name ("Title · Title · project").
    fn slot_pick_palette_entries(
        &self,
        pick: slots::Pick,
        live_status: bool,
    ) -> Vec<(String, Detail, Message)> {
        self.palette_pane_rows(live_status)
            .into_iter()
            .filter_map(|(card, title, _place, detail)| {
                if self.slots_ui.slots.contains(card) || self.closes_out_of_sight(card) {
                    return None;
                }
                let formatted = match self.slot_origin_summary(card, &title) {
                    Some(origin) => format!("{title} \u{b7} {origin}"),
                    None => title,
                };
                Some((
                    formatted,
                    detail,
                    Message::Slots(slots::Action::Choose { pick, card }),
                ))
            })
            .collect()
    }

    /// Context header above the search field while the palette is acting as
    /// the workspace slot picker, so the target slot and capacity stay clear
    /// even after typing into the filter box.
    fn slot_picker_header(&self, pick: slots::Pick) -> Element<'_, Message> {
        let mut cells: Vec<Element<'_, Message>> = Vec::with_capacity(4);
        match pick {
            slots::Pick::Add => {
                cells.push(
                    widget::container(crate::ui_controls::passive_icon(
                        crate::ui_controls::Icon::Grid,
                        design::LEADING_ICON_SIZE,
                    ))
                    .center_x(Length::Fixed(design::list::ICON))
                    .into(),
                );
                cells.push(design::heading("Add workspace slot").into());
                cells.push(iced::widget::Space::new().width(Length::Fill).into());
                cells.push(
                    design::caption(format!(
                        "{} of {} slots",
                        self.slots_ui.slots.cards().len(),
                        self.panes_side_by_side()
                    ))
                    .into(),
                );
            }
            slots::Pick::Replace(card) => match self.picked_slot(pick) {
                Some(slot) => {
                    cells.push(
                        widget::container(super::slots::slot_number(slot, true))
                            .center_x(Length::Fixed(design::list::ICON))
                            .into(),
                    );
                    cells
                        .push(design::heading(format!("Choose pane for slot {}", slot + 1)).into());
                    let current = self.slot_card_title(card);
                    if !current.is_empty() {
                        cells.push(
                            crate::ui_controls::FadeText::caption(format!("Replacing {current}"))
                                .width(Length::Fill)
                                .into(),
                        );
                    }
                }
                None => {
                    cells.push(
                        widget::container(crate::ui_controls::passive_icon(
                            crate::ui_controls::Icon::Warning,
                            design::LEADING_ICON_SIZE,
                        ))
                        .center_x(Length::Fixed(design::list::ICON))
                        .into(),
                    );
                    cells.push(design::heading("Slot unavailable").into());
                }
            },
        }
        widget::container(
            widget::row::with_children(cells)
                .spacing(design::list::GAP)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([0.0, design::list::icon_x()])
        .width(Length::Fill)
        .into()
    }

    fn pane_move_palette_entries(&self, card: CardId) -> Vec<(String, Detail, Message)> {
        let elsewhere = self.palette.move_pane == Some(card) && self.palette.move_elsewhere;
        self.pane_move_labeled_destinations(card, elsewhere)
            .into_iter()
            .map(|(channel, label)| {
                (
                    format!("Move pane to channel: {label}"),
                    String::new().into(),
                    Message::MovePaneToChannel {
                        card,
                        channel: channel.id,
                    },
                )
            })
            .collect()
    }

    fn filter_palette_entries(
        &self,
        entries: Vec<(String, Detail, Message)>,
    ) -> Vec<(String, String, Message)> {
        let moving = self.palette_is_picker();
        let recents = RecentRanks::from_recents(&self.settings.palette_recents);
        let entries: Vec<_> = entries
            .into_iter()
            .map(|entry| self.palette_entry(entry, moving, false, &recents))
            .collect();
        let matches = self.palette_matches(&entries);
        let mut entries: Vec<_> = entries.into_iter().map(Some).collect();
        matches
            .into_iter()
            .filter_map(|index| entries[index].take())
            .map(|entry| {
                let detail = self.palette_detail(&entry.detail).into_owned();
                (entry.label, detail, entry.message)
            })
            .collect()
    }

    pub(super) fn palette_surface(&self) -> Option<Element<'_, Message>> {
        if self.palette.command_run.is_some() {
            return self.command_run_surface();
        }
        let query = self.palette.query.as_ref()?;
        let selected = self.selected_palette_index();
        let selected_entry =
            selected.map(|index| &self.palette.entries[self.palette.matches[index]]);
        let moving = self.palette_is_picker();
        let (_, needle) = palette_mode_query(query, moving);
        let highlighted = selected_entry
            .and_then(|entry| entry.identity.as_ref())
            .map(EntryIdentity::widget_id);
        let selected_is_saved_command = matches!(
            selected_entry.and_then(|entry| entry.identity.as_ref()),
            Some(EntryIdentity::SavedCommand(_))
        );
        let count = self.palette.matches.len();
        // Only the rows in and near view are built, so a palette of
        // thousands of panes and workspaces costs what one of ten does, on
        // every frame the window draws while it is open.
        let rows = ROWS.options(
            self.palette.results.offset(),
            RESULTS_HEIGHT,
            count,
            |index| {
                let entry = &self.palette.entries[self.palette.matches[index]];
                self.palette_row(index, count, entry, selected == Some(index), needle, moving)
            },
        );
        let placeholder: Cow<'_, str> = match self.palette.slot_pick {
            Some(slots::Pick::Add) => "Filter open panes for a new slot".into(),
            Some(pick) => match self.picked_slot(pick) {
                Some(slot) => format!("Filter open panes for slot {}", slot + 1).into(),
                None => "Filter open panes".into(),
            },
            None if self.palette.move_pane.is_some() && self.palette.move_elsewhere => {
                "Move pane to another project's channel".into()
            }
            None if self.palette.move_pane.is_some() => "Move pane to channel".into(),
            None if self.line_count_in_front().is_some() => {
                "Search everything: / commands, > actions, @ panes, # places, : line".into()
            }
            None => "Search everything: / commands, > actions, @ panes, # places".into(),
        };
        let input = crate::ui_controls::field::search(placeholder, query)
            .id(widget::Id::new("palette.query"))
            .on_input(|query| Message::Palette(Action::Query(query)))
            .on_submit(|_| Message::Palette(Action::QueryEntered))
            // Focus stays in the field while the keys move the highlight, so
            // the field names the highlighted result to a screen reader.
            .combobox(results_id(), highlighted);
        let caption = |text: String| -> Element<'_, Message> {
            widget::container(design::caption(text))
                .padding(
                    design::list::edge_padding(space::XS, space::XS).left(design::list::label_x()),
                )
                .into()
        };
        let mut captions = Vec::new();
        // The saved commands' own state leads them: still being read, or
        // unreadable, the list beneath is not all there is.
        if let Some(status) = self.command_catalog_caption(query) {
            captions.push(caption(status));
        }
        if count == 0 {
            captions.push(caption(self.palette_empty_caption(query).to_owned()));
        }
        let rows = crate::ui_controls::listbox::listbox(
            widget::container(rows).padding(design::list::scroll_padding(0.0)),
            results_id(),
            "Results",
        );
        let keys = if let Some(kind) = self
            .selected_saved_command()
            .and_then(|command| self.command_subject(command))
        {
            crate::interaction::key_hints([
                (&["Up", "Down"][..], "choose"),
                (&["Enter"][..], "run"),
                (
                    &[NEW_SLOT_CHORD][..],
                    match kind {
                        crate::commands::SubjectKind::PullRequest => "change PR",
                        crate::commands::SubjectKind::Issue => "change issue",
                    },
                ),
                (&["Shift+Enter"][..], "edit"),
                (&["Escape"][..], "close"),
            ])
        } else if selected_is_saved_command {
            crate::interaction::key_hints([
                (&["Up", "Down"][..], "choose"),
                (&["Enter"][..], "run"),
                (&["Shift+Enter"][..], "edit"),
                (&["Escape"][..], "close"),
            ])
        } else if self.palette.slot_pick.is_some() {
            crate::interaction::key_hints([
                (&["Up", "Down"][..], "choose"),
                (&["Enter"][..], "put in slot"),
                (&["Escape"][..], "close"),
            ])
        } else {
            let enter_verb = match selected_entry.and_then(|entry| entry.identity.as_ref()) {
                Some(EntryIdentity::Pane(_)) => "switch",
                Some(
                    EntryIdentity::Workspace(_)
                    | EntryIdentity::SettingsPage(_)
                    | EntryIdentity::SettingsFile
                    | EntryIdentity::Accounts
                    | EntryIdentity::ResumeConversation
                    | EntryIdentity::Command(
                        Command::OpenSettings
                        | Command::OpenWorktrees
                        | Command::OpenProject
                        | Command::OpenCandidates,
                    ),
                ) => "open",
                Some(EntryIdentity::MovePane(..)) => "move here",
                Some(EntryIdentity::GoToLine) => "go to line",
                _ => "run",
            };
            crate::interaction::key_hints([
                (&["Up", "Down"][..], "choose"),
                (&["Enter"][..], enter_verb),
                (&["Escape"][..], "close"),
            ])
        };
        // The field and the rows share the list grid: one edge for the
        // field's border and the rows' highlights, with the thumb in the
        // trailing gutter; see `design::list`.
        // The captions go with the field, so the results that follow keep
        // their place, and their scroll, as a caption comes and goes.
        let mut head = Vec::with_capacity(3 + captions.len());
        if let Some(pick) = self.palette.slot_pick {
            head.push(self.slot_picker_header(pick));
        }
        head.push(
            widget::container(input)
                .padding(design::list::edge_padding(0.0, 0.0))
                .into(),
        );
        head.extend(captions);
        let mut column: Vec<Element<'_, Message>> =
            vec![widget::column::with_children(head).spacing(space::S).into()];
        if count > 0 {
            // Scrolling is told only when it would build other rows, not on
            // every frame it moves.
            column.push(
                ROWS.report_scroll(
                    widget::container(crate::interaction::overflow_fade_y(
                        widget::scrollable(rows)
                            .id(widget::Id::new("palette.commands"))
                            .height(Length::Shrink),
                        design::floating_fill,
                    ))
                    .max_height(RESULTS_HEIGHT),
                    &self.palette.results,
                    count,
                    |offset, viewport| Message::Palette(Action::Scrolled { offset, viewport }),
                ),
            );
        }
        // The reason a result was refused stands over the keys, both on the
        // field glyph's column.
        fn foot(line: Element<'_, Message>) -> Element<'_, Message> {
            widget::container(line)
                .padding([0.0, design::list::icon_x()])
                .into()
        }
        column.extend(self.palette_refusal_line().map(foot));
        column.push(foot(keys));
        Some(
            widget::container(widget::column::with_children(column).spacing(space::S))
                .padding([space::M, 0.0])
                .width(PALETTE_WIDTH)
                .class(overlay_card())
                .into(),
        )
    }

    /// Result `index` of `count`: its kind's glyph, its label with the
    /// query's matches marked, and what it says beside it, such as its
    /// shortcut or its pane's activity.
    fn palette_row<'a>(
        &'a self,
        index: usize,
        count: usize,
        entry: &'a Entry,
        is_selected: bool,
        needle: &str,
        moving: bool,
    ) -> Element<'a, Message> {
        let Some(identity) = entry.identity.clone() else {
            return iced::widget::Space::new().height(ROW_HEIGHT).into();
        };
        let label = entry.label.as_str();
        let hold = self.palette_workspace_hold_reason(&entry.message);
        let detail: Option<Element<'_, Message>> = match (hold, &entry.detail) {
            (Some(reason), _) => Some(design::caption(reason).into()),
            (None, Detail::Shortcut { chords, .. }) if chords.is_empty() => None,
            (None, Detail::Shortcut { chords, .. }) => {
                Some(crate::interaction::chords_caps(chords.iter().map(
                    |chord| crate::interaction::KeyChord::new(chord.as_str()),
                )))
            }
            // The one mark its tab ends in, whose tooltip says the rest and
            // names what runs; the row's description says it in words.
            (None, Detail::PaneStatus(card)) => sidebar::pane_attention_indicator_naming(
                self.sidebar_state.card_attention(*card),
                self.palette_pane_background(*card).as_deref(),
            ),
            (None, detail) => Some(self.palette_detail(detail))
                .filter(|text| !text.is_empty())
                .map(|text| {
                    widget::container(crate::ui_controls::FadeText::caption(text.into_owned()))
                        .max_width(220.0)
                        .clip(true)
                        .into()
                }),
        };
        let placed = matches!(
            identity,
            EntryIdentity::Pane(_)
                | EntryIdentity::Workspace(_)
                | EntryIdentity::MovePane(..)
                | EntryIdentity::SlotPane(..)
        );
        let icon = widget::container(
            widget::icon(self.palette_entry_icon(&entry.message)).size(design::ROW_ICON_SIZE),
        )
        .class(design::transparent())
        .center_x(Length::Fixed(design::list::ICON))
        .center_y(Length::Fill);
        let mut cells = vec![highlighted_label(label, needle, moving, placed)];
        cells.extend(detail);
        // The highlighted channel or pane says how to open it in a new slot
        // while the workspace shows, or that it has no room for another.
        if is_selected && let Some(hint) = self.palette_new_slot_hint(&identity) {
            cells.push(match hint {
                NewSlotHint::Chord => {
                    crate::interaction::key_hints([(&[NEW_SLOT_CHORD][..], "new slot")])
                }
                NewSlotHint::Full => design::caption(SLOTS_FULL).into(),
            });
        }
        let row = widget::row::with_children(vec![
            icon.into(),
            widget::row::with_children(cells)
                .spacing(space::M)
                .align_y(Alignment::Center)
                .into(),
        ])
        .spacing(design::list::GAP)
        .align_y(Alignment::Center);
        // A reader going through the results hears only the options, not the
        // key caps drawn in them.
        let described = match &entry.detail {
            Detail::Shortcut { chords, .. } if hold.is_none() && !chords.is_empty() => {
                Some(format!(
                    "Shortcut: {}",
                    crate::interaction::spoken_chords(
                        chords
                            .iter()
                            .map(|chord| crate::interaction::KeyChord::new(chord.as_str()))
                    )
                ))
            }
            // The mark is a picture, so its words are said here.
            Detail::PaneStatus(card) => {
                Some(self.palette_pane_status(*card)).filter(|status| !status.is_empty())
            }
            _ => None,
        };
        let mut button =
            widget::button::custom(
                widget::container(row)
                    .height(Length::Fill)
                    .align_y(Alignment::Center),
            )
            .id(identity.widget_id())
            .name(label)
            .class(sidebar::navigation_row_style(is_selected))
            // A row's highlight spans the search field's width, its glyph sits
            // in the column the field's own takes and its label starts on the
            // field's text column, while its shortcut ends the row's inset from
            // the trailing edge; see `design::list`.
            .padding([0.0, design::list::INSET])
            .width(Length::Fill)
            .height(ROW_HEIGHT)
            .on_press_maybe(hold.is_none().then(|| {
                Message::Palette(Action::Run(MessageBox(Box::new(entry.message.clone()))))
            }));
        if let Some(described) = described {
            button = button.description(described);
        }
        // Shift+Enter on a row an assistive technology focused edits its
        // saved command, as it does from the field.
        let edit = match &entry.message {
            Message::Palette(Action::SavedCommand(command_run::Action::Choose(id))) => Some(
                Message::Palette(Action::SavedCommand(command_run::Action::EditCommand(*id))),
            ),
            _ => None,
        };
        let pointed = crate::ui_controls::pointed(
            button,
            (!is_selected).then_some(Message::Palette(Action::Pointed(index))),
        );
        row::owned(
            identity,
            crate::ui_controls::listbox::option_of(pointed, is_selected, index, count),
            edit,
        )
    }

    /// The glyph a result leads with: the kind of thing choosing it goes to
    /// or runs, so a mixed list of commands, panes and workspaces scans by
    /// kind before it is read.
    fn palette_entry_icon(&self, message: &Message) -> widget::icon::Handle {
        use crate::ui_controls::Icon;
        match message {
            Message::Palette(Action::FocusPane(card))
            | Message::Slots(slots::Action::Choose { card, .. }) => return self.card_icon(*card),
            Message::Sidebar(SidebarAction::ActivateRow(activation)) => match activation.row() {
                SelectionRow::Channel(_) => Icon::Channel,
                SelectionRow::Worktree(..) => Icon::Worktree,
                _ => Icon::Folder,
            },
            Message::MovePaneToChannel { .. } => Icon::Channel,
            Message::Slots(slots::Action::Pick(slots::Pick::Replace(_))) => Icon::Repeat,
            Message::Slots(slots::Action::Pick(slots::Pick::Add)) => Icon::Plus,
            Message::Slots(slots::Action::OpenInChannel(_)) => Icon::Open,
            Message::Slots(slots::Action::Remove(_)) => Icon::Minus,
            Message::Palette(Action::SavedCommand(command_run::Action::New)) => Icon::Plus,
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)) => Icon::Edit,
            Message::Palette(Action::SavedCommand(command_run::Action::LoadAgain)) => Icon::Refresh,
            Message::Palette(Action::SavedCommand(_)) => Icon::Command,
            Message::ResumeConversation(_) => Icon::History,
            Message::Sidebar(SidebarAction::NextFailed) => Icon::Warning,
            Message::Sidebar(SidebarAction::MarkAllRead) => Icon::Check,
            Message::Sidebar(SidebarAction::NewWorktree { .. }) => Icon::WorktreeAdd,
            Message::Sidebar(SidebarAction::RenameChannel(_)) => Icon::Rename,
            Message::Sidebar(SidebarAction::DeleteChannel { .. }) => Icon::Delete,
            Message::NewBrowser => Icon::Browser,
            #[cfg(target_os = "linux")]
            Message::BrowserImport(browser_import_ui::Action::Open) => Icon::Import,
            Message::ChromeUi(chrome_ui::Action::CopyPath(_)) => Icon::CopyPath,
            Message::ChromeUi(chrome_ui::Action::CloseOthers(_)) => Icon::Close,
            Message::ChatUi(chat_ui::Action::BranchPicker(..)) => Icon::Branch,
            Message::Sidebar(SidebarAction::OpenBot(_)) => Icon::Agent,
            Message::Sidebar(SidebarAction::BrowsePullRequests { .. }) => Icon::PullRequest,
            Message::Repository(_) => Icon::Warning,
            Message::RunCommand(command) => command_icon(*command),
            Message::ContextSection(context_sections::Action::Commit(_)) => Icon::Changes,
            Message::InspectorToolbar(inspector_toolbar::Action::ViewChanges(_)) => Icon::Diff,
            Message::AccountUi(account_ui::Action::OpenPane) => Icon::Users,
            Message::Palette(Action::OpenSettingsPage(page)) => {
                cagents_ui_settings::category_icon(*page)
            }
            Message::Palette(Action::OpenSettingsFile) => Icon::Edit,
            _ => Icon::Jump,
        }
        .handle()
    }

    /// The reason the highlighted result was refused, while it still holds:
    /// a slot limit goes once the workspace has room again.
    fn shown_palette_refusal(&self) -> Option<&TransientNotice> {
        let (identity, notice) = self.palette.refusal.as_ref()?;
        (self.palette.selected.as_ref() == Some(identity)
            && (notice.key != Some(NoticeKey::SlotLimit) || self.slots_full()))
        .then_some(notice)
    }

    /// What the palette's foot says about the highlighted result's refusal.
    #[cfg(test)]
    pub(super) fn palette_refusal(&self) -> Option<&str> {
        self.shown_palette_refusal()
            .map(|notice| notice.message.as_str())
    }

    /// Why the highlighted result was refused, while it stays highlighted.
    fn palette_refusal_line(&self) -> Option<Element<'_, Message>> {
        let notice = self.shown_palette_refusal()?;
        let mut lines = vec![design::body(notice.message.as_str()).into()];
        if let Some(details) = notice.details.as_deref() {
            lines.push(design::caption(details).into());
        }
        Some(
            widget::row::with_children(vec![
                notice.severity.mark(16),
                widget::column::with_children(lines)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .into(),
        )
    }

    /// Whether the palette is open on the saved commands, or running one.
    pub(super) fn palette_shows_commands(&self) -> bool {
        self.palette.command_run.is_some()
            || self
                .palette
                .query
                .as_deref()
                .is_some_and(|query| palette_query(query).0 == Some('/'))
                && !self.palette_is_picker()
    }

    /// What the palette says when nothing matches.
    fn palette_empty_caption(&self, query: &str) -> &'static str {
        if self.palette.move_pane.is_some() {
            "No matching channels"
        } else if self.palette.slot_pick.is_some() {
            if !query.trim().is_empty() {
                "No matching panes"
            } else if self
                .durable
                .cards
                .iter()
                .any(|card| card.existence.is_open())
            {
                "Every open pane is in a slot already"
            } else {
                "No panes are open. Start one from a channel, then add it here."
            }
        } else if palette_query(query).0 == Some('/') {
            "No matching commands"
        } else if palette_query(query).0 == Some('@') {
            if palette_query(query).1.is_empty() {
                "No open panes"
            } else {
                "No matching panes"
            }
        } else if palette_query(query).0 == Some('#') {
            if palette_query(query).1.is_empty() {
                "No open projects or channels"
            } else {
                "No matching places"
            }
        } else if palette_query(query).0 == Some(':') {
            if self.line_count_in_front().is_some() {
                "Type a line, or a line and column such as 42:7"
            } else {
                "The pane in front doesn't show a file's text"
            }
        } else {
            "No matching results"
        }
    }

    /// In `/` mode, a command list not read yet, empty, or that could not be.
    fn command_catalog_caption(&self, query: &str) -> Option<String> {
        if self.palette_is_picker() || palette_query(query).0 != Some('/') {
            return None;
        }
        match &self.commands.catalog {
            crate::command_ui::Catalog::Reading if self.commands.rows.is_empty() => {
                Some("Loading commands…".into())
            }
            crate::command_ui::Catalog::Read
                if self.commands.rows.is_empty() && palette_query(query).1.is_empty() =>
            {
                Some("No saved commands yet.".into())
            }
            crate::command_ui::Catalog::Failed(error) => Some(format!(
                "Commands couldn't be loaded. {}",
                design::failure_cause(error)
            )),
            _ => None,
        }
    }

    /// Reopens this exact closed pane, including after its channel's retirement
    /// settles. A later close must never change the intent being replayed.
    pub(super) fn reopen_closed_pane(&mut self, id: CardId) -> Task<Message> {
        // Only its tab closed: the live chat gets it back.
        if self.is_put_away(id) {
            return self.focus_attention_card(id);
        }
        if !self.closed_pane_reopen_admitted(id) {
            self.refuse_workspace_write();
            return Task::none();
        }
        let Some(index) = self
            .recently_closed
            .iter()
            .position(|(card, _)| card.id == id)
        else {
            return self
                .kept_chat_entry(id)
                .map_or_else(Task::none, |entry| self.reopen_kept_chat(entry));
        };
        let scope = self.active_workspace_destination();
        let (card, saved_scope) = self.recently_closed[index].clone();
        if self.workspace_write_held() && card.kind.is_utility() {
            return self.reopen_utility_pane(index);
        }
        // Asked for from another folder than it was closed in, as from the
        // notice of its close, a chat goes back to its own.
        let elsewhere = saved_scope != scope
            && matches!(
                saved_scope,
                Some(
                    WorkspaceDestination::Worktree(_)
                        | WorkspaceDestination::Folder(_)
                        | WorkspaceDestination::Bot(_)
                )
            );
        if let Some(entry) = self.kept_chat_entry(id)
            && (elsewhere || self.kept_chat_lost_checkout(&entry))
        {
            return self.reopen_kept_chat(entry);
        }
        // A conversation still stopping, or whose stop was refused, reopens
        // through its stop even before its provider named it.
        if let CardKind::Chat(session) = &card.kind
            && (session.launch.session_id.is_some() || self.has_background_close(session))
        {
            let task = self.resume_saved_conversation(crate::persistence::SavedConversation {
                card: card.id,
                title: card.title.clone(),
                session: session.clone(),
                open: false,
                updated_at_unix_ms: crate::chat::now_ms().unwrap_or(0) as i64,
            });
            return task;
        }
        if let Some(home @ channel_ui::ClosedCardHome::Pending(_)) = self.closed_card_home(card.id)
        {
            return self
                .defer_channel_reopen(home, channel_ui::Reopen::Pane(card.id))
                .unwrap_or_else(Task::none);
        }
        if card.kind.is_utility() {
            return self.reopen_utility_pane(index);
        }
        // Close retires the old card's filing. The matching saved
        // destination identifies the workspace being reopened in;
        // channel membership is restored separately on insertion, into
        // the channel entered here.
        let mut previous = (None, None);
        let (owner, scope, revived) = match saved_scope {
            Some(WorkspaceDestination::Worktree(_) | WorkspaceDestination::Folder(_)) => {
                (self.active_workspace.clone(), Task::none(), None)
            }
            Some(WorkspaceDestination::Channel(id)) => {
                previous = (self.durable.active_channel, self.active_workspace.clone());
                let home = self.closed_channel_home(id);
                let revived = match home {
                    Some(channel_ui::ClosedCardHome::Retired(retired)) => Some(retired),
                    _ => None,
                };
                match home.and_then(|home| self.enter_closed_card_home(home)) {
                    Some(entered) => (None, entered, revived),
                    // Closed in the strip on screen, which takes it back.
                    None if saved_scope == scope => (None, Task::none(), None),
                    // Its channel could not be brought back, and the
                    // pane belongs nowhere else.
                    None => return Task::none(),
                }
            }
            Some(WorkspaceDestination::Bot(id)) => (
                None,
                self.show_bot_place(bot_place::BotPlace::Bot(id)),
                None,
            ),
            None => (None, Task::none(), None),
        };
        self.recently_closed.remove(index);
        let reopened = self.duplicate_pane_in_scope(card, owner);
        // A pane that cannot be cloned, or that opens outside the
        // window, leaves a revived channel with nothing in it.
        let abandoned = revived.map_or_else(Task::none, |retired| {
            self.abandon_empty_revival(retired, previous)
        });
        Task::batch([scope, reopened, abandoned])
    }

    /// Brings back what the utility pane closed at `index` showed.
    fn reopen_utility_pane(&mut self, index: usize) -> Task<Message> {
        let (card, _) = self.recently_closed.remove(index);
        match self.closed_page(card.id) {
            Some(project) => self.open_project_page(project),
            None => self.open_utility_card(card.kind),
        }
    }

    fn closed_pane_reopen_admitted(&self, id: CardId) -> bool {
        if !self.workspace_write_held() {
            return true;
        }
        let Some((card, _)) = self.recently_closed.iter().find(|(card, _)| card.id == id) else {
            return self
                .kept_chat_entry(id)
                .is_none_or(|entry| self.resume_existing_while_held(&entry.session).is_some());
        };
        card.kind.is_utility()
            || matches!(&card.kind, CardKind::Chat(session)
                if (session.launch.session_id.is_some() || self.has_background_close(session))
                    && self.resume_existing_while_held(session).is_some())
    }

    /// What Reopen closed pane brings back: the tab this window closed last,
    /// wherever it was closed. Closing a channel's last tab leaves the
    /// channel, so undoing it has to work from where that lands.
    fn latest_reopen_candidate(&self) -> Option<CardId> {
        let recent = self
            .recently_closed
            .iter()
            .rposition(|(card, destination)| {
                // A project's page goes to its project.
                self.closed_page(card.id).is_some() || self.reopens_from_anywhere(*destination)
            });
        self.last_put_away(recent)
            .or_else(|| recent.map(|at| self.returned_reopen_origin(&self.recently_closed[at].0)))
            .or_else(|| self.latest_kept_chat_here())
    }

    /// Whether a pane closed in `destination` reopens there whatever this
    /// window shows: in the place on screen, or in a channel, which it goes
    /// to. A folder's or worktree's own strip takes back only what was closed
    /// while it shows.
    fn reopens_from_anywhere(&self, destination: Option<WorkspaceDestination>) -> bool {
        destination == self.active_workspace_destination()
            || matches!(destination, Some(WorkspaceDestination::Bot(_)))
            || matches!(destination, Some(WorkspaceDestination::Channel(id))
            if !matches!(
                self.closed_channel_home(id),
                None | Some(channel_ui::ClosedCardHome::Strip)
            ))
    }

    /// The draft a closed terminal came from, where it is kept, or `card`.
    pub(super) fn returned_reopen_origin(&self, card: &CardState) -> CardId {
        match &card.kind {
            CardKind::Terminal(terminal) => self
                .terminal_return_draft(terminal.id, None)
                .filter(|origin| self.kept_chat_entry(*origin).is_some())
                .unwrap_or(card.id),
            _ => card.id,
        }
    }

    /// The chat last saved with unsent work that belongs here.
    fn latest_kept_chat_here(&self) -> Option<CardId> {
        let scope = self.active_workspace_destination();
        self.durable
            .kept_chat_drafts
            .keys()
            .filter_map(|id| self.kept_chat_entry(*id))
            .filter(|entry| self.can_reopen_kept_chat_here(entry, scope))
            .max_by_key(|entry| (entry.updated_at_unix_ms, entry.card))
            .map(|entry| entry.card)
    }

    /// Whether the terminal the chat `card` was switched to is still open. It
    /// gives back what the chat kept once it is switched back.
    pub(super) fn kept_beside_open_terminal(&self, card: CardId) -> bool {
        self.durable
            .kept_chat_drafts
            .get(&card)
            .and_then(|draft| draft.returned_terminal)
            .is_some_and(|returned| {
                self.durable.cards.iter().any(|card| {
                    card.existence.is_open()
                        && matches!(&card.kind, CardKind::Terminal(terminal) if terminal.id == returned)
                })
            })
    }

    fn can_reopen_kept_chat_here(
        &self,
        entry: &crate::persistence::SavedConversation,
        scope: Option<WorkspaceDestination>,
    ) -> bool {
        if self.kept_beside_open_terminal(entry.card) {
            return false;
        }
        let directory = &entry.session.launch.recipe.working_directory;
        if self.kept_chat_lost_checkout(entry) {
            return true;
        }
        use channel_ui::ClosedCardHome;
        match self.closed_card_home(entry.card) {
            Some(ClosedCardHome::Channel(id) | ClosedCardHome::Pending(id)) => {
                scope == Some(WorkspaceDestination::Channel(id))
            }
            Some(ClosedCardHome::Retired(id)) => self.closed_channel_reopens_from(id, scope),
            Some(ClosedCardHome::Strip) | None => {
                self.active_workspace.as_deref().is_none_or(|path| {
                    path == self
                        .worktree_scope_for(directory)
                        .as_deref()
                        .unwrap_or(directory)
                })
            }
        }
    }

    pub(super) fn run_workspace_command(
        &mut self,
        command: Command,
        modifiers: keyboard::Modifiers,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        match command {
            Command::ChatAccount | Command::ChatModel | Command::ChatPermissions => {
                self.open_chat_control(command)
            }
            Command::Dictate => self.dictate_focused(None),
            Command::ToggleProjects => self.update_chrome(chrome_ui::Action::ToggleProjects),
            Command::FilterAttention => self.toggle_attention_filter(),
            Command::ToggleCheckouts if !self.has_git_project() => Task::none(),
            Command::ToggleCheckouts => {
                self.dispatch(Message::Sidebar(SidebarAction::ToggleCheckouts))
            }
            Command::OpenProject => {
                self.dispatch(Message::Sidebar(SidebarAction::OpenRepositoryPicker))
            }
            Command::RenamePane => self.workspace.focused().map_or_else(Task::none, |id| {
                self.update_chrome(chrome_ui::Action::Rename(id))
            }),
            Command::CommandPalette => self.update_palette(Action::Open),
            Command::NewThread => {
                self.update_chrome(chrome_ui::Action::Launch(chrome_ui::NewTab::Thread))
            }
            Command::QuickChat => self.open_quick_chat(),
            Command::ToggleInspector => self.dispatch(Message::ToggleContextInspector),
            Command::ToggleAllInspectors => self.dispatch(Message::ToggleAllInspectors),
            Command::OpenSettings => self.dispatch(Message::Sidebar(SidebarAction::OpenSettings)),
            Command::OpenCandidates | Command::OpenWorktrees => self.open_candidates(None),
            Command::NextDecision => {
                self.dispatch(Message::DecisionInbox(super::decision_inbox::Way::Next))
            }
            Command::PreviousDecision => {
                self.dispatch(Message::DecisionInbox(super::decision_inbox::Way::Previous))
            }
            Command::RunSavedCommand => self.update_palette(Action::OpenCommands),
            Command::NewTerminal => self.dispatch(Message::NewTerminal),
            Command::NewEditor => self.dispatch(Message::NewEditor),
            Command::NewChannel => self.new_project_channel(),
            Command::ClonePane => self.clone_focused_pane(),
            // In the workspace, the focused pane leaves its slot and keeps
            // its session.
            Command::CloseFocusedCard => close_focused_message(&self.workspace)
                .map(|message| match message {
                    Message::CloseCard(card) => self.close_control_message(card),
                    message => message,
                })
                .map_or_else(Task::none, |message| self.dispatch(message)),
            Command::EndChat => match self.workspace.focused() {
                Some(card) if self.holds_agent(card) => self.dispatch(Message::EndCard(card)),
                _ => Task::none(),
            },
            Command::FocusProjectSearch => self.dispatch(Message::FocusProjectSearch),
            // As in a browser, the shortcut searches something everywhere.
            Command::FindInPane if !self.focused_pane_can_find() => {
                self.dispatch(Message::FocusProjectSearch)
            }
            Command::FindInPane => {
                if self.settings_card_focused() {
                    return iced::widget::operation::focus(crate::settings_widgets::search_id())
                        .map(cosmic::Action::App);
                }
                if self.work_card_focused() {
                    return self.update_candidates_ui(crate::candidates_ui::Action::Find);
                }
                match self.focused_findable_repository_card() {
                    Some(card) => {
                        self.dispatch(Message::Repository(RepositoryAction::OpenFind { card }))
                    }
                    None => {
                        if let Some(task) = self.open_chat_find() {
                            return task;
                        }
                        if let Some(card) = self.workspace.focused()
                            && matches!(self.cards.get(&card), Some(CardRuntime::Terminal(_)))
                        {
                            return self.handle_terminal_find(terminal_ui::Action::Open(card));
                        }
                        #[cfg(target_os = "linux")]
                        if let Some(card) = self.workspace.focused() {
                            return self.update_browser_view(card, browser_view::Action::OpenFind);
                        }
                        Task::none()
                    }
                }
            }
            Command::FocusAdjacent(direction) => self.dispatch(Message::FocusAdjacent(direction)),
            Command::CyclePaneWidth => self.dispatch(Message::CyclePaneWidth),
            Command::FitPanes => self.dispatch(Message::FitPanes),
            Command::ToggleWorkspace if self.slots_enabled() => {
                self.dispatch(Message::Slots(super::slots::Action::Toggle))
            }
            Command::ToggleWorkspace => Task::none(),
            Command::ToggleTabFocus => self.toggle_tab_focus(),
            Command::GoBack => self.travel(repository_widget::Travel::Back),
            Command::GoForward => self.travel(repository_widget::Travel::Forward),
            Command::GoToLine => self.update_palette(Action::OpenGoToLine),
            Command::SearchFiles => self.search_files(),
            Command::AssignSlot1
            | Command::AssignSlot2
            | Command::AssignSlot3
            | Command::AssignSlot4
            | Command::AssignSlot5
            | Command::AssignSlot6
            | Command::AssignSlot7
            | Command::AssignSlot8
            | Command::AssignSlot9 => command
                .assigned_slot()
                .map_or_else(Task::none, |slot| self.begin_assign_slot(slot)),
            Command::CycleWorkspace(direction) => self.cycle_workspace(direction, modifiers),
            Command::MovePaneLeft | Command::MovePaneRight => {
                let Some(id) = self.workspace.focused() else {
                    return Task::none();
                };
                let order: Vec<_> = self.workspace.shown().collect();
                let Some(index) = order.iter().position(|candidate| *candidate == id) else {
                    return Task::none();
                };
                let destination = if command == Command::MovePaneLeft {
                    index.saturating_sub(1)
                } else {
                    (index + 1).min(order.len().saturating_sub(1))
                };
                if destination == index {
                    return Task::none();
                }
                let before = if destination < index {
                    order.get(destination).copied()
                } else {
                    order.get(destination + 1).copied()
                };
                self.reorder_pane(id, before)
            }
            Command::ReopenPane => self
                .latest_reopen_candidate()
                .map_or_else(Task::none, |card| self.reopen_closed_pane(card)),
            Command::FocusPane1
            | Command::FocusPane2
            | Command::FocusPane3
            | Command::FocusPane4
            | Command::FocusPane5
            | Command::FocusPane6
            | Command::FocusPane7
            | Command::FocusPane8
            | Command::FocusPane9 => self
                .pane_named_by(command)
                .map_or_else(Task::none, |id| self.dispatch(Message::FocusCard(id))),
            Command::ReviewToggleViewed
            | Command::ReviewNextFile
            | Command::ReviewPreviousFile
            | Command::ReviewNextUnviewed
            | Command::ReviewNextChange
            | Command::ReviewPreviousChange
            | Command::ReviewNextPullRequest
            | Command::ReviewPreviousPullRequest => {
                let Some(card) = self.workspace.focused() else {
                    return Task::none();
                };
                if matches!(self.cards.get(&card), Some(CardRuntime::Repository(_))) {
                    return self.navigate_local_diff(card, command);
                }
                if !matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(_))) {
                    return Task::none();
                }
                let action = match command {
                    Command::ReviewNextPullRequest => return self.step_pull_request(card, true),
                    Command::ReviewPreviousPullRequest => {
                        return self.step_pull_request(card, false);
                    }
                    Command::ReviewToggleViewed => {
                        pull_request_review::Action::MarkViewedAndAdvance
                    }
                    Command::ReviewNextFile => pull_request_review::Action::NextFile,
                    Command::ReviewNextUnviewed => pull_request_review::Action::NextUnviewed,
                    Command::ReviewNextChange => pull_request_review::Action::NextChange,
                    Command::ReviewPreviousChange => pull_request_review::Action::PreviousChange,
                    _ => pull_request_review::Action::PreviousFile,
                };
                self.handle_pull_request_review(card, action)
            }
        }
    }
}

impl Cagents {
    /// What the sidebar's attention filter does when pressed: narrows the
    /// list to the projects needing attention, or shows them all again.
    /// Without projects the sidebar offers no filter, so neither does its
    /// shortcut.
    fn toggle_attention_filter(&mut self) -> Task<Message> {
        if self.sidebar_model.projects.is_empty() {
            return Task::none();
        }
        let next = match self.sidebar_state.filter() {
            sidebar::SidebarFilter::Attention => sidebar::SidebarFilter::All,
            _ => sidebar::SidebarFilter::Attention,
        };
        self.dispatch(Message::Sidebar(SidebarAction::SetFilter(next)))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod settings_recorder_tests;
