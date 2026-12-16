use super::*;
use sidebar::{
    SelectionRow,
    navigation::{Activation, Current},
};
use workspace_widget::GlobalShortcut as Command;

pub(super) mod command_run;
mod row;

#[derive(Debug, Default)]
pub(super) struct State {
    recording: Option<SettingsField>,
    recording_error: Option<String>,
    reassign: Option<(SettingsField, String, usize)>,
    /// The shortcut whose Record button gave up keyboard focus to a pending
    /// Reassign, and gets it back once that offer goes away.
    focus_return: Option<SettingsField>,
    filtering_key: bool,
    pressed_key_filter: Option<keyboard::Event>,
    query: Option<String>,
    selected: Option<EntryIdentity>,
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
    /// A saved command's run whose argument was being typed as the palette
    /// closed or went to another page, as its shortcut sends it: the
    /// commands' page opens on it again, as it was left.
    run_aside: Option<command_run::Flow>,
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
        self.refusal = None;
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

    pub(super) fn pressed_key_filter(&self) -> Option<&keyboard::Event> {
        self.pressed_key_filter.as_ref()
    }

    pub(super) fn clear_pressed_key_filter(&mut self) {
        self.pressed_key_filter = None;
    }

    pub(super) fn is_open(&self) -> bool {
        self.query.is_some() || self.recording.is_some() || self.filtering_key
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
    /// What a query is matched against: the label without its kind's prefix,
    /// lowercased.
    search: String,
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
    Record(SettingsField),
    Reassign,
    FilterKey,
    Open,
    /// Opens on the saved commands, as Ctrl+P and the header's Commands do.
    OpenCommands,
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
    /// Enter pressed in the search field; see [`State::query_entered`].
    QueryEntered,
    Run(MessageBox),
    Submit,
    /// Ctrl+Enter, Cmd+Enter on macOS: opens the selected channel or pane
    /// in a new slot of the workspace, as it does on a sidebar row.
    SubmitInNewSlot,
    FocusPane(CardId),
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
    Workboard,
    MovePane(CardId, crate::model::ChannelId),
    SlotPane(slots::Pick, CardId),
    Diagnostic(CardId, bool),
    SavedCommand(uuid::Uuid),
    NewCommand,
    ManageCommands,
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
            Message::Sidebar(SidebarAction::OpenWork) => Self::Workboard,
            Message::MovePaneToChannel { card, channel } => Self::MovePane(*card, *channel),
            Message::Slots(slots::Action::Choose { pick, card }) => Self::SlotPane(*pick, *card),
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
            (Self::Workboard, Message::Sidebar(SidebarAction::OpenWork)) => true,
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
            ) => true,
            _ => false,
        }
    }
}

/// How long after the keyboard leaves the window, or the palette's surface,
/// it may take to arrive in the other.
const KEYBOARD_SETTLES: Duration = Duration::from_millis(150);

const ROW_HEIGHT: f32 = 40.0;
/// The widths of the palette and of the shortcut recorder it becomes.
const PALETTE_WIDTH: f32 = 560.0;
const RECORDER_WIDTH: f32 = 480.0;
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

/// How many results PageUp and PageDown move by: a view of them, less the
/// one kept in view from the page before.
const PAGE: usize = (RESULTS_HEIGHT / (ROW_HEIGHT + ROW_SPACING)) as usize - 1;

/// Where a key other than Up or Down moves the selection.
#[derive(Clone, Copy, Debug)]
enum Jump {
    First,
    Last,
    Page { backwards: bool },
}

/// The results' list box, which the search field controls.
fn results_id() -> widget::Id {
    crate::ui_controls::listbox::option_id("palette.results")
}
const REASSIGN_BUTTON: &str = "palette.recording.reassign";

fn palette_query(query: &str) -> (Option<char>, &str) {
    let query = query.trim();
    match query.chars().next() {
        Some(prefix @ ('>' | '@' | '#' | '/')) => (Some(prefix), query[1..].trim_start()),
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

fn search_label(label: &str, moving: bool) -> &str {
    if moving {
        return label
            .strip_prefix("Move pane to channel: ")
            .unwrap_or(label);
    }
    ["Focus pane: ", "Open workspace: ", "Open channel: "]
        .into_iter()
        .find_map(|prefix| label.strip_prefix(prefix))
        .unwrap_or(label)
}

fn entry_category(message: &Message) -> char {
    match message {
        Message::Palette(Action::FocusPane(_)) | Message::Slots(slots::Action::Choose { .. }) => {
            '@'
        }
        Message::Sidebar(SidebarAction::ActivateRow(_)) => '#',
        Message::Palette(Action::SavedCommand(_)) => '/',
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
        SelectionRow::Card(_) => None,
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
    OpenWork,
    SavedCommand(uuid::Uuid),
    NewSavedCommand,
    ManageSavedCommands,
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
            Self::OpenWork => "command:open_work".into(),
            Self::SavedCommand(id) => format!("saved-command:{id}"),
            Self::NewSavedCommand => "command:new_saved_command".into(),
            Self::ManageSavedCommands => "command:manage_saved_commands".into(),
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
                SelectionRow::Card(_) => None,
            },
            Message::ResumeConversation(resume_ui::Action::Open) => Some(Self::ResumeConversation),
            Message::Sidebar(SidebarAction::OpenWork) => Some(Self::OpenWork),
            Message::Palette(Action::SavedCommand(command_run::Action::Choose(id))) => {
                Some(Self::SavedCommand(*id))
            }
            Message::Palette(Action::SavedCommand(command_run::Action::New)) => {
                Some(Self::NewSavedCommand)
            }
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)) => {
                Some(Self::ManageSavedCommands)
            }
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
                "open_work" => Some(Self::OpenWork),
                "new_saved_command" => Some(Self::NewSavedCommand),
                "manage_saved_commands" => Some(Self::ManageSavedCommands),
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

mod matching;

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

/// How well an entry's lowercased search text matches a compiled lowercased query.
fn score_prepared(
    lowered_label: &str,
    query: &crate::search_match::PreparedQuery<'_>,
) -> Option<usize> {
    #[cfg(test)]
    SCORES.with(|scores| scores.set(scores.get() + 1));
    query.score(lowered_label)
}

/// A result's label: what choosing it does, such as "Focus pane: ", and
/// where its pane or channel is, after the last " · ", are muted, so the
/// name reads first; the query's matches are marked wherever they fall.
fn highlighted_label(
    label: &str,
    query: &str,
    moving: bool,
    placed: bool,
) -> Element<'static, Message> {
    let marks = label_marks(label, query, moving, placed);
    let mut text = crate::ui_controls::fade_text(label.to_owned()).width(Length::Fill);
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

/// The stretches of `label` [`highlighted_label`] sets apart, in order:
/// `true` for a match of `query`, `false` for a muted verb or place.
fn label_marks(
    label: &str,
    query: &str,
    moving: bool,
    placed: bool,
) -> Vec<(std::ops::Range<usize>, bool)> {
    let searchable = search_label(label, moving);
    let offset = label.len() - searchable.len();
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
        .then(|| label.rfind(" · "))
        .flatten()
        .filter(|start| *start >= offset)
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
        Command::ToggleCheckouts | Command::OpenWorktrees => Icon::Worktree,
        Command::OpenProject => Icon::OpenFolder,
        Command::RenamePane => Icon::Rename,
        Command::NewThread => Icon::Chat,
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
        Command::NewChannel => Icon::ChannelAdd,
        Command::ClonePane => Icon::Copy,
        Command::CloseFocusedCard => Icon::Close,
        Command::FocusProjectSearch | Command::FindInPane => Icon::Search,
        Command::FitPanes | Command::CyclePaneWidth => Icon::ZoomFit,
        Command::CycleWorkspace(_) => Icon::Repeat,
        Command::ReviewToggleViewed => Icon::Check,
        command if command.assigned_slot().is_some() => Icon::Grid,
        Command::ToggleWorkspace => Icon::Grid,
        _ => Icon::Jump,
    }
}

/// The palette's and the rename field's card. A `Card`'s fill is
/// translucent, which let the pane beneath show through the overlay's text, so
/// the same fill is laid over the window's own here.
pub(super) fn overlay_card() -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(|theme| {
        let window: iced::Color = theme.cosmic().bg_color().into();
        let component = &theme.current_container().component;
        let fill: iced::Color = component.base.into();
        let over = |under: f32, above: f32| under + (above - under) * fill.a;
        widget::container::Style {
            background: Some(iced::Background::Color(iced::Color {
                r: over(window.r, fill.r),
                g: over(window.g, fill.g),
                b: over(window.b, fill.b),
                a: 1.0,
            })),
            text_color: Some(component.on.into()),
            icon_color: Some(component.on.into()),
            border: iced::Border {
                color: design::component_rule(theme),
                width: design::BORDER_WIDTH,
                radius: design::RADIUS_M.into(),
            },
            shadow: design::ELEVATION,
            ..Default::default()
        }
    })
}

/// A result row: filled when it is the selection, more faintly under the
/// pointer, and ringed if it ever holds keyboard focus, as an assistive
/// technology can give it. Tab keeps to the search field (see
/// `palette_owns_keyboard`), so the fill is the one current row.
fn palette_row_style(selected: bool) -> cosmic::theme::Button {
    // The row Enter takes is filled with the text's ink at a selected
    // control's strength, and the pointer's row at half that, so in the
    // light theme too the hovered row never reads as a second selection.
    sidebar::highlighted_row_style(selected)
}

impl Cagents {
    pub(super) fn update_palette(&mut self, action: Action) -> Task<Message> {
        // Every palette action is user input; none is a lifecycle completion.
        if self.update_prepared || self.exit.is_some() {
            return Task::none();
        }
        match action {
            Action::Record(field) => {
                self.palette.recording = Some(field);
                self.palette.reset_mode();
                self.palette.focus_return = None;
                self.palette.filtering_key = false;
                self.palette.query = None;
                self.palette.command_run = None;
                self.palette.recording_error = None;
                self.palette.reassign = None;
                self.refresh_palette();
                Task::none()
            }
            Action::FilterKey => {
                self.palette.filtering_key = true;
                self.palette.reset_mode();
                self.palette.focus_return = None;
                self.palette.recording = None;
                self.palette.query = None;
                self.palette.command_run = None;
                self.palette.reassign = None;
                self.palette.recording_error = None;
                self.refresh_palette();
                Task::none()
            }
            Action::Reassign => {
                let Some((field, chord, owner)) = self.palette.reassign.take() else {
                    return Task::none();
                };
                if self.palette.recording != Some(field) {
                    return Task::none();
                }
                let binding = settings::parse_shortcut(&chord).expect("recorded chord");
                let mut next = self.settings.clone();
                let drafts = self.settings_draft.shortcut_values();
                let owner_action = SettingsField::SHORTCUTS[owner]
                    .shortcut_action()
                    .expect("shortcut action");
                let remaining = drafts
                    .iter()
                    .find(|(action, _)| *action == owner_action)
                    .expect("owner draft")
                    .1;
                let mut remaining = settings::parse_chords(remaining);
                remaining.retain(|chord| settings::parse_shortcut(chord).ok() != Some(binding));
                next.keyboard_shortcuts.set_action(owner, remaining.clone());
                let index = SettingsField::SHORTCUTS
                    .iter()
                    .position(|candidate| *candidate == field)
                    .expect("shortcut");
                let action = field.shortcut_action().expect("shortcut action");
                let mine = drafts
                    .iter()
                    .find(|(candidate, _)| *candidate == action)
                    .expect("edited draft")
                    .1;
                let mut mine = settings::parse_chords(mine);
                if !mine
                    .iter()
                    .any(|chord| settings::parse_shortcut(chord).ok() == Some(binding))
                {
                    mine.push(chord);
                }
                next.keyboard_shortcuts.set_action(index, mine.clone());
                let attempted = next.clone();
                match next.validate() {
                    Ok(next) => {
                        let previous = std::mem::replace(&mut self.settings, next);
                        self.settings_draft.set(
                            SettingsField::SHORTCUTS[owner],
                            settings::format_chords(&remaining),
                        );
                        self.settings_draft
                            .set(field, settings::format_chords(&mine));
                        self.settings_pending.remove(&field);
                        self.settings_pending
                            .remove(&SettingsField::SHORTCUTS[owner]);
                        self.settings_invalid.remove(&field);
                        self.settings_invalid
                            .remove(&SettingsField::SHORTCUTS[owner]);
                        self.retry_shortcut_drafts();
                        self.palette.recording = None;
                        self.palette.recording_error = None;
                        self.refresh_settings_feedback();
                        Task::batch([
                            self.save_settings_task(false),
                            self.synchronize_settings(&previous),
                            self.return_recorder_focus(),
                        ])
                    }
                    Err(_) => {
                        self.palette.recording_error = if remaining.is_empty()
                            && settings::shortcut_required(owner)
                        {
                            Some(format!(
                                "{} requires at least one shortcut. Record another shortcut there before reassigning this one.",
                                SettingsField::SHORTCUTS[owner].label()
                            ))
                        } else {
                            refusal(field, &attempted).or_else(|| refusal(SettingsField::SHORTCUTS[owner], &attempted)).or_else(|| Some("Reassignment could not be saved. Check the other settings.".into()))
                        };
                        self.return_recorder_focus()
                    }
                }
            }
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
                if let Some(resumed) = self.resume_command_run() {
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
                if self.workspace_inputs_blocked() || !self.slots_shown() {
                    return Task::none();
                }
                self.show_palette_page_with_mode(String::new(), |palette| {
                    palette.slot_pick = Some(pick);
                })
            }
            Action::Close => {
                self.set_command_run_aside();
                self.palette.recording = None;
                self.palette.focus_return = None;
                self.palette.filtering_key = false;
                self.palette.query = None;
                self.palette.reassign = None;
                self.palette.recording_error = None;
                self.palette.reset_mode();
                self.palette.selected = None;
                self.palette.command_run = None;
                self.palette.query_entered = false;
                self.refresh_palette();
                self.workspace
                    .focused()
                    .map_or_else(Task::none, |card| self.focus_pane_keyboard(card))
            }
            Action::Dismiss => {
                if self.palette_records_keys() {
                    self.cancel_palette_recording()
                } else if self.palette.is_open() {
                    self.update_palette(Action::Close)
                } else {
                    Task::none()
                }
            }
            Action::KeyboardLeft => {
                // A saved command's argument being typed stays for the
                // reader's return, as from copying what to type into it.
                // Nor does a shortcut being recorded end, as when the chord
                // was one the desktop answers by taking the keyboard.
                if !self.palette.is_open()
                    || self.palette.command_run.is_some()
                    || self.palette_records_keys()
                {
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
            Action::Run(MessageBox(message)) => self.run_palette_command(*message),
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

    fn run_palette_command(&mut self, message: Message) -> Task<Message> {
        // A saved command runs inside the palette, which shows how it went.
        if let Message::Palette(Action::SavedCommand(action @ command_run::Action::Choose(_))) =
            message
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
            let Some(placement) = self.slot_pick_placement(pick, card) else {
                if self.status.is_none() {
                    drop(self.unavailable_palette_result());
                }
                self.refuse_in_palette();
                return Task::none();
            };
            return self.open_palette_pane_in_slot(card, placement);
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
        let save = if self.settings_path.is_some() {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        let command = Task::batch([command, save]);
        // A command can move focus to another pane synchronously. Restore
        // that current pane before running the command's explicit focus
        // effects, which may instead land in a dialog or another control.
        let restore = self
            .workspace
            .focused()
            .map_or_else(Task::none, |card| self.focus_pane_keyboard(card));
        restore.chain(command)
    }

    fn palette_workspace_hold_reason(&self, message: &Message) -> Option<&'static str> {
        let reason = self.workspace_write_hold_reason()?;
        match message {
            Message::RunCommand(Command::NewTerminal | Command::NewChannel)
            | Message::MovePaneToChannel { .. } => Some(reason),
            Message::RunCommand(Command::ReopenPane) => self
                .latest_reopen_candidate()
                .filter(|&card| !self.closed_pane_reopen_admitted(card))
                .map(|_| reason),
            _ => None,
        }
    }

    /// Whether the next key press is a shortcut being recorded or a key to
    /// filter the palette by, rather than anything the shell acts on.
    pub(super) fn palette_records_keys(&self) -> bool {
        self.palette.recording.is_some() || self.palette.filtering_key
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
                return Some((self.cancel_palette_recording(), self.palette_projection()));
            }
            // A pending Reassign is reached with the keyboard: Tab and
            // Shift+Tab move focus to it rather than being recorded, which
            // would withdraw the offer the user is navigating to. It is the
            // recorder's only control, so either direction lands on it.
            if let Some((field, _, _)) = &self.palette.reassign
                && is_tab_press(event).is_some()
            {
                self.palette.focus_return = Some(*field);
                return Some((
                    iced::widget::operation::focus(widget::Id::new(REASSIGN_BUTTON))
                        .map(cosmic::Action::App),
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
                let name = match key {
                    keyboard::Key::Character(value) if value.as_str() == " " => {
                        Some("Space".into())
                    }
                    keyboard::Key::Character(value) if value.chars().count() == 1 => {
                        workspace_widget::recordable_shortcut_character(key, *physical_key)
                            .map(|character| character.to_ascii_uppercase().to_string())
                            .or_else(|| self.palette.filtering_key.then(|| value.to_uppercase()))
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
                    if self.palette.filtering_key {
                        self.palette.filtering_key = false;
                        let task = self.dispatch(Message::SettingsSearchChanged(chord));
                        // Match the event, rather than one spelling: a shifted
                        // number key can trigger both digit and symbol chords.
                        self.palette.pressed_key_filter = Some(event.clone());
                        return Some((task, Projection::Full));
                    }
                    return Some((
                        self.record_shortcut(
                            self.palette.recording.expect("recording field"),
                            chord,
                        ),
                        Projection::Full,
                    ));
                }
                if matches!(key, keyboard::Key::Character(_)) {
                    self.palette.recording_error = Some(
                        "This key cannot trigger a shortcut. Use the number row for digit bindings."
                            .into(),
                    );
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
                self.step_palette_selection(modifiers.shift()),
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
        // PageUp and PageDown move a page of results at a time; Home and End
        // go to the first and last, while the field has no text for its
        // caret to move through, and with Ctrl (Cmd on macOS) always.
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modifiers,
            ..
        } = event
        {
            use keyboard::key::Named;
            let typed = self
                .palette
                .query
                .as_deref()
                .is_some_and(|query| !query.is_empty());
            let jump = match (key, *modifiers) {
                (Named::PageUp, keyboard::Modifiers::NONE) => Some(Jump::Page { backwards: true }),
                (Named::PageDown, keyboard::Modifiers::NONE) => {
                    Some(Jump::Page { backwards: false })
                }
                (Named::Home, keyboard::Modifiers::COMMAND) => Some(Jump::First),
                (Named::End, keyboard::Modifiers::COMMAND) => Some(Jump::Last),
                (Named::Home, keyboard::Modifiers::NONE) if !typed => Some(Jump::First),
                (Named::End, keyboard::Modifiers::NONE) if !typed => Some(Jump::Last),
                _ => None,
            };
            if let Some(jump) = jump {
                return Some((self.jump_palette_selection(jump), Projection::Unchanged));
            }
        }
        if let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modifiers,
            ..
        } = event
            && modifiers.is_empty()
        {
            match key {
                keyboard::key::Named::ArrowDown => {
                    return Some((self.step_palette_selection(false), Projection::Unchanged));
                }
                keyboard::key::Named::ArrowUp => {
                    return Some((self.step_palette_selection(true), Projection::Unchanged));
                }
                keyboard::key::Named::Enter => {
                    return Some((self.update_palette(Action::Submit), Projection::Full));
                }
                _ => {}
            }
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

    /// Stops recording a shortcut, or waiting for a key to filter by, and
    /// gives the keyboard back to the control that started it.
    fn cancel_palette_recording(&mut self) -> Task<Message> {
        self.palette.recording = None;
        self.palette.filtering_key = false;
        self.palette.reassign = None;
        self.palette.recording_error = None;
        self.return_recorder_focus()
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
        self.chrome_ui.close();
        self.set_command_run_aside();
        self.palette.open_page(query);
        self.palette.reset_mode();
        configure(&mut self.palette);
        self.refresh_palette();
        self.capture_first_palette_entry();
        let field = widget::Id::new("palette.query");
        iced::widget::operation::focus(field.clone())
            .chain(widget::text_input::move_cursor_to_end(field))
            .map(cosmic::Action::App)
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

    /// Moves the selection to the next result, or the previous one,
    /// wrapping around, and scrolls it into view.
    fn step_palette_selection(&mut self, backwards: bool) -> Task<Message> {
        let count = self.palette.matches.len();
        if count == 0 {
            return Task::none();
        }
        let next = match (self.selected_palette_index(), backwards) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(index), false) => (index + 1) % count,
            (Some(index), true) => (index + count - 1) % count,
        };
        let selected = self
            .palette
            .results()
            .nth(next)
            .and_then(|entry| entry.identity.clone());
        self.palette.selected = selected;
        self.reveal_palette_selection()
    }

    /// Moves the selection by a page of results, or to the first or the
    /// last, without wrapping, and scrolls it into view.
    fn jump_palette_selection(&mut self, jump: Jump) -> Task<Message> {
        let count = self.palette.matches.len();
        if count == 0 {
            return Task::none();
        }
        let current = self.selected_palette_index();
        let next = match jump {
            Jump::First => 0,
            Jump::Last => count - 1,
            Jump::Page { backwards: true } => current.map_or(0, |index| index.saturating_sub(PAGE)),
            Jump::Page { backwards: false } => {
                current.map_or(0, |index| (index + PAGE).min(count - 1))
            }
        };
        let selected = self
            .palette
            .results()
            .nth(next)
            .and_then(|entry| entry.identity.clone());
        self.palette.selected = selected;
        self.reveal_palette_selection()
    }

    fn record_shortcut(&mut self, field: SettingsField, chord: String) -> Task<Message> {
        self.palette.reassign = None;
        let action = field.shortcut_action().expect("shortcut field");
        let value = self
            .settings_draft
            .shortcut_values()
            .into_iter()
            .find(|(candidate, _)| *candidate == action)
            .expect("shortcut draft")
            .1;
        let mut chords = settings::parse_chords(value);
        if !chords.iter().any(|existing| {
            settings::parse_shortcut(existing).ok() == settings::parse_shortcut(&chord).ok()
        }) {
            chords.push(chord.clone());
        }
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
                    self.palette.reassign = Some((field, chord, owner));
                }
                if self.palette.reassign.is_some() {
                    Task::none()
                } else {
                    self.return_recorder_focus()
                }
            }
            _ => {
                self.palette.recording = None;
                self.palette.recording_error = None;
                Task::batch([
                    self.apply_setting_input(field, value),
                    self.return_recorder_focus(),
                ])
            }
        }
    }

    /// Gives keyboard focus back to the Record button that handed it to a
    /// Reassign offer which is no longer shown, so the user keeps their
    /// place in the shortcut list.
    fn return_recorder_focus(&mut self) -> Task<Message> {
        self.palette
            .focus_return
            .take()
            .map_or_else(Task::none, |field| {
                iced::widget::operation::focus(settings_ui::record_shortcut_button(field))
                    .map(cosmic::Action::App)
            })
    }

    fn capture_first_palette_entry(&mut self) {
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
        self.filter_palette();
    }

    /// Matches the results already built against the query.
    fn filter_palette(&mut self) {
        let matches = self.palette_matches(&self.palette.entries);
        // With nothing to list, the results' scrollable goes, and comes back
        // at the top.
        if matches.is_empty() {
            self.palette.results.reset();
        }
        self.palette.matches = matches;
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
        Entry {
            search: matching::lowercase(search_label(&label, moving)),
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

    /// The indices of the `entries` the query matches, best first; equal
    /// matches keep their order.
    fn palette_matches(&self, entries: &[Entry]) -> Vec<usize> {
        let moving = self.palette_is_picker();
        let (category, query) =
            palette_mode_query(self.palette.query.as_deref().unwrap_or(""), moving);
        let query = matching::lowercase(query);
        let prepared = crate::search_match::PreparedQuery::new(&query);
        let mut scored: Vec<_> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                if category.is_some_and(|category| entry.category != category) {
                    return None;
                }
                let score = score_prepared(&entry.search, &prepared)?;
                Some(((score, entry.rank.0, entry.rank.1), index))
            })
            .collect();
        scored.sort_by_key(|(key, _)| *key);
        scored.into_iter().map(|(_, index)| index).collect()
    }

    fn palette_detail<'a>(&self, detail: &'a Detail) -> &'a str {
        match detail {
            Detail::Text(text) | Detail::Shortcut { text, .. } => text,
            Detail::PaneStatus(card) => self.palette_pane_status(*card),
        }
    }

    /// How wide the palette or rename open over the window is drawn.
    #[cfg(target_os = "linux")]
    pub(super) fn window_overlay_width(&self) -> f32 {
        if self.palette.recording.is_some() || self.palette.filtering_key {
            RECORDER_WIDTH
        } else if self.palette.query.is_some() {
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
        if self.palette.is_open() {
            // A shortcut being recorded is read from every key, not a field.
            return Task::none();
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
        let channel_places: Vec<_> = self
            .durable
            .channels
            .iter()
            .map(|channel| {
                projects.get(&channel.project_id).map_or_else(
                    || channel.title.clone(),
                    |project| format!("{} · {}", channel.title, project.name),
                )
            })
            .collect();
        let mut pane_channels = HashMap::new();
        for (channel, place) in self.durable.channels.iter().zip(&channel_places) {
            let primary = if channel.title_source == crate::model::ChannelTitleSource::Manual {
                channel.cards.iter().copied().find(|id| {
                    cards.get(id).is_some_and(|card| {
                        card.existence.is_open() && matches!(card.kind, CardKind::Chat(_))
                    })
                })
            } else {
                None
            };
            for id in &channel.cards {
                let entry = pane_channels.entry(*id).or_insert((place.as_str(), None));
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
                let title = self.card_display_title_with_chat_title(card, || {
                    let CardKind::Chat(session) = &card.kind else {
                        return None;
                    };
                    let (channel, primary) = pane_channels.get(&card.id)?.1?;
                    (card.title == session.launch.provider.chat_title()
                        || (channel.title_source == crate::model::ChannelTitleSource::Manual
                            && primary == Some(card.id)))
                    .then_some(channel.title.as_str())
                });
                let checkout = (!pane_channels.contains_key(&card.id))
                    .then(|| self.unchanneled_card_worktree_indexed(card, &roots))
                    .flatten();
                let place = pane_channels
                    .get(&card.id)
                    .map(|(place, _)| Cow::Owned((*place).to_owned()))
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
                // A checkout names where a shell is, so its title need not.
                let title = self.titled_beside_place(card, title, checkout).to_owned();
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

    fn palette_pane_status(&self, card: CardId) -> &'static str {
        let unread = self.sidebar_state.has_card_update(card);
        match self
            .sidebar_state
            .card_activity(card)
            .map(|activity| activity.state)
        {
            Some(crate::agent::ActivityState::Working) if unread => "● Working · Unread",
            Some(crate::agent::ActivityState::Working) => "● Working",
            Some(crate::agent::ActivityState::Approval) if unread => {
                "◌ Waiting for permission · Unread"
            }
            Some(crate::agent::ActivityState::Approval) => "◌ Waiting for permission",
            Some(crate::agent::ActivityState::Plan) if unread => {
                "◌ Waiting for you to review a plan · Unread"
            }
            Some(crate::agent::ActivityState::Plan) => "◌ Waiting for you to review a plan",
            Some(crate::agent::ActivityState::Question) if unread => {
                "◌ Waiting for an answer · Unread"
            }
            Some(crate::agent::ActivityState::Question) => "◌ Waiting for an answer",
            Some(crate::agent::ActivityState::Waiting) if unread => "◌ Waiting · Unread",
            Some(crate::agent::ActivityState::Waiting) => "◌ Waiting",
            _ if unread => "• Unread",
            // An idle pane says nothing, so the panes doing something, or
            // waiting on the reader, stand out among the rest.
            _ => "",
        }
    }

    /// The results the query matches, best first, built afresh from the
    /// workspace rather than read from what the palette keeps.
    pub(super) fn palette_entries(&self) -> Vec<(String, String, Message)> {
        self.filter_palette_entries(self.palette_candidates(false))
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
            // Offered only where some pane has an inspector, and named for
            // what it would do now.
            .filter_map(|descriptor| {
                let label = match descriptor.action {
                    Command::ToggleAllInspectors => match self.strip_inspectors_state() {
                        None => return None,
                        Some(true) => "Hide all inspectors",
                        Some(false) => "Show all inspectors",
                    },
                    Command::ToggleWorkspace if !self.slots_enabled() => return None,
                    Command::ToggleCheckouts if !self.sidebar_checkouts_enabled() => return None,
                    Command::OpenCandidates if !self.candidates_enabled() => return None,
                    Command::ToggleWorkspace if self.slots_shown() => "Leave workspace",
                    Command::ToggleWorkspace => "Enter workspace",
                    command if command.assigned_slot().is_some() && !self.slots_shown() => {
                        return None;
                    }
                    _ => descriptor.label,
                };
                Some((descriptor, label))
            })
            .map(|(descriptor, label)| {
                (
                    label.to_owned(),
                    Detail::shortcut(workspace_widget::shortcut_keys(
                        descriptor.action,
                        &self.settings.keyboard_shortcuts,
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
        entries.push((
            "Resume conversation".into(),
            "Search saved native chats".into(),
            Message::ResumeConversation(resume_ui::Action::Open),
        ));
        entries.push((
            "Open Work board".into(),
            "Every worktree and branch in progress".into(),
            Message::Sidebar(SidebarAction::OpenWork),
        ));
        let context = self.command_context();
        entries.extend(self.commands.rows.iter().map(|command| {
            (
                command.name.clone(),
                command_run::detail(command, &context).into(),
                Message::Palette(Action::SavedCommand(command_run::Action::Choose(
                    command.id,
                ))),
            )
        }));
        entries.push((
            "New command…".into(),
            "Save instructions to run again".into(),
            Message::Palette(Action::SavedCommand(command_run::Action::New)),
        ));
        entries.push((
            "Manage commands".into(),
            "Edit, remove and approve commands".into(),
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)),
        ));
        entries.extend(self.palette_pane_entries(live_status));
        if let Some(card) = self.workspace.focused() {
            entries.extend(self.pane_move_palette_entries(card));
        }
        let open =
            |current| Message::Sidebar(SidebarAction::ActivateRow(Activation::open(current)));
        for project in &self.sidebar_model.projects {
            if project.kind == ProjectKind::Folder {
                entries.push((
                    format!("Open workspace: {}", project.name),
                    String::new().into(),
                    open(Current::Project(project)),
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
                    format!("Open workspace: {} · {}", worktree.label(), project.name),
                    String::new().into(),
                    open(Current::Worktree(project, worktree)),
                ));
            }
        }
        entries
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
                if self.slots.contains(card) || self.closes_out_of_sight(card) {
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
                        self.slots.cards().len(),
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
                    cells.push(design::heading(format!("Swap slot {}", slot + 1)).into());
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
                let detail = self.palette_detail(&entry.detail).to_owned();
                (entry.label, detail, entry.message)
            })
            .collect()
    }

    pub(super) fn palette_surface(&self) -> Option<Element<'_, Message>> {
        if self.palette.recording.is_some() || self.palette.filtering_key {
            let mut children: Vec<Element<'_, Message>> = vec![
                widget::row::with_children(vec![
                    design::body("Press a shortcut").width(Length::Fill).into(),
                    crate::interaction::key_hints([(&["Escape"][..], "cancel")]),
                ])
                .spacing(space::M)
                .align_y(Alignment::Center)
                .into(),
            ];
            if let Some(reason) = &self.palette.recording_error {
                children.push(
                    design::body(reason)
                        .class(cosmic::theme::Text::Custom(design::destructive_text))
                        .into(),
                );
            }
            if let Some((_, _, owner)) = &self.palette.reassign {
                children.push(
                    widget::button::text(format!(
                        "Reassign from {}",
                        SettingsField::SHORTCUTS[*owner].label()
                    ))
                    .id(widget::Id::new(REASSIGN_BUTTON))
                    .on_press(Message::Palette(Action::Reassign))
                    .into(),
                );
            }
            return Some(
                widget::container(widget::column::with_children(children).spacing(space::S))
                    .class(overlay_card())
                    .padding(20)
                    .width(RECORDER_WIDTH)
                    .into(),
            );
        }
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
            Some(slots::Pick::Add) => "Filter open panes for a new slot…".into(),
            Some(pick) => match self.picked_slot(pick) {
                Some(slot) => format!("Filter open panes for slot {}…", slot + 1).into(),
                None => "That slot has left the workspace. Press Escape to close.".into(),
            },
            None if self.palette.move_pane.is_some() && self.palette.move_elsewhere => {
                "Move pane to another project's channel…".into()
            }
            None if self.palette.move_pane.is_some() => "Move pane to channel…".into(),
            None => "Search everything: / commands, > actions, @ panes, # workspaces".into(),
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
        let keys = if selected_is_saved_command {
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
            crate::interaction::key_hints([
                (&["Up", "Down"][..], "choose"),
                (&["Enter"][..], "run"),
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
                        design::component_base,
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
            (None, detail) => Some(self.palette_detail(detail))
                .filter(|text| !text.is_empty())
                .map(|text| {
                    design::caption(text)
                        .wrapping(iced::widget::text::Wrapping::None)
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
        let button: Element<'_, Message> =
            widget::button::custom(
                widget::container(row)
                    .height(Length::Fill)
                    .align_y(Alignment::Center),
            )
            .id(identity.widget_id())
            .name(label)
            .class(palette_row_style(is_selected))
            // A row's highlight spans the search field's width, its glyph sits
            // in the column the field's own takes and its label starts on the
            // field's text column, while its shortcut ends the row's inset from
            // the trailing edge; see `design::list`.
            .padding([0.0, design::list::INSET])
            .width(Length::Fill)
            .height(ROW_HEIGHT)
            .on_press_maybe(hold.is_none().then(|| {
                Message::Palette(Action::Run(MessageBox(Box::new(entry.message.clone()))))
            }))
            .into();
        // Shift+Enter on a row an assistive technology focused edits its
        // saved command, as it does from the field.
        let edit = match &entry.message {
            Message::Palette(Action::SavedCommand(command_run::Action::Choose(id))) => Some(
                Message::Palette(Action::SavedCommand(command_run::Action::EditCommand(*id))),
            ),
            _ => None,
        };
        row::owned(
            identity,
            crate::ui_controls::listbox::option_of(button, is_selected, index, count),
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
            Message::Palette(Action::SavedCommand(command_run::Action::New)) => Icon::Plus,
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)) => Icon::Edit,
            Message::Palette(Action::SavedCommand(_)) => Icon::Command,
            Message::ResumeConversation(_) => Icon::History,
            Message::Sidebar(SidebarAction::OpenWork) => Icon::Board,
            Message::Repository(_) => Icon::Warning,
            Message::RunCommand(command) => command_icon(*command),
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
        } else {
            "No matching results"
        }
    }

    /// In `/` mode, a command list not read yet, or that could not be.
    fn command_catalog_caption(&self, query: &str) -> Option<String> {
        if self.palette_is_picker() || palette_query(query).0 != Some('/') {
            return None;
        }
        match &self.commands.catalog {
            crate::command_ui::Catalog::Reading if self.commands.rows.is_empty() => {
                Some("Reading your commands…".into())
            }
            crate::command_ui::Catalog::Failed(error) => {
                Some(format!("Your commands couldn't be read. {error}"))
            }
            _ => None,
        }
    }

    /// Reopens this exact closed pane, including after its channel's retirement
    /// settles. A later close must never change the intent being replayed.
    pub(super) fn reopen_closed_pane(&mut self, id: CardId) -> Task<Message> {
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
            self.recently_closed.remove(index);
            return self.open_utility_card(card.kind);
        }
        if let Some(entry) = self.kept_chat_entry(id)
            && self.kept_chat_lost_checkout(&entry)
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
            self.recently_closed.remove(index);
            return self.open_utility_card(card.kind);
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

    fn latest_reopen_candidate(&self) -> Option<CardId> {
        let scope = self.active_workspace_destination();
        // The latest pane closed here, or in a channel that retired when it
        // closed, which reopening brings back.
        let recent = self.recently_closed.iter().rfind(|(_, saved_scope)| {
            *saved_scope == scope
                || matches!(saved_scope, Some(WorkspaceDestination::Channel(id))
                    if self.closed_channel_reopens_from(*id, scope))
        });
        recent
            .map(|(card, _)| match &card.kind {
                CardKind::Terminal(terminal) => self
                    .terminal_return_draft(terminal.id, None)
                    .filter(|origin| self.kept_chat_entry(*origin).is_some())
                    .unwrap_or(card.id),
                _ => card.id,
            })
            .or_else(|| {
                self.durable
                    .kept_chat_drafts
                    .keys()
                    .filter_map(|id| self.kept_chat_entry(*id))
                    .filter(|entry| self.can_reopen_kept_chat_here(entry, scope))
                    .max_by_key(|entry| (entry.updated_at_unix_ms, entry.card))
                    .map(|entry| entry.card)
            })
    }

    fn can_reopen_kept_chat_here(
        &self,
        entry: &crate::persistence::SavedConversation,
        scope: Option<WorkspaceDestination>,
    ) -> bool {
        if let Some(returned) = self.durable.kept_chat_drafts[&entry.card].returned_terminal
            && self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Terminal(terminal) if terminal.id == returned)
            })
        {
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
            Command::ToggleCheckouts if self.sidebar_model.projects.is_empty() => Task::none(),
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
            Command::ToggleInspector => self.dispatch(Message::ToggleContextInspector),
            Command::ToggleAllInspectors => self.dispatch(Message::ToggleAllInspectors),
            Command::OpenSettings => self.dispatch(Message::Sidebar(SidebarAction::OpenSettings)),
            Command::OpenWorktrees => self.open_worktrees(),
            Command::OpenCandidates => self.open_candidates(None),
            Command::RunSavedCommand => self.update_palette(Action::OpenCommands),
            Command::NewTerminal => self.dispatch(Message::NewTerminal),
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
            Command::FocusProjectSearch => self.dispatch(Message::FocusProjectSearch),
            Command::FindInPane => {
                if self.settings_card_focused() {
                    return iced::widget::operation::focus(crate::settings_widgets::search_id())
                        .map(cosmic::Action::App);
                }
                if self.work_card_focused() {
                    let open = crate::ui_controls::search_toggle::Event::Open;
                    return if self.work_ui.shows_worktrees() {
                        self.update_worktrees_ui(crate::worktrees_ui::Action::Filter(open))
                    } else if self.work_ui.shows_candidates() {
                        self.update_candidates_ui(crate::candidates_ui::Action::Filter(open))
                    } else {
                        self.update_work_ui(crate::work_ui::Action::Filter(open))
                    };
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
            | Command::FocusPane9 => {
                let index = match command {
                    Command::FocusPane1 => 0,
                    Command::FocusPane2 => 1,
                    Command::FocusPane3 => 2,
                    Command::FocusPane4 => 3,
                    Command::FocusPane5 => 4,
                    Command::FocusPane6 => 5,
                    Command::FocusPane7 => 6,
                    Command::FocusPane8 => 7,
                    _ => 8,
                };
                let card = self.workspace.shown().nth(index);
                card.map_or_else(Task::none, |id| self.dispatch(Message::FocusCard(id)))
            }
            Command::ReviewToggleViewed
            | Command::ReviewNextFile
            | Command::ReviewPreviousFile
            | Command::ReviewNextUnviewed
            | Command::ReviewNextChange
            | Command::ReviewPreviousChange => {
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
                    Command::ReviewToggleViewed => {
                        pull_request_review::Action::ToggleViewedAndAdvance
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
mod tests {
    use super::*;
    use crate::sidebar::SidebarChannel;

    /// Presses `event` in the open palette as the window does: the palette's
    /// widgets answer it first, with keyboard focus on `focus`, and then the
    /// window hears the key, captured or not, after their messages.
    pub(super) fn press_in_palette(app: &mut Cagents, focus: widget::Id, event: keyboard::Event) {
        use iced::{
            Size,
            advanced::{clipboard, widget::operation::Outcome},
            futures::{StreamExt, executor::block_on},
            mouse,
            runtime::user_interface::{Cache, UserInterface},
        };

        let mut renderer = super::super::tests::headless_renderer();
        let (messages, statuses) = {
            let surface = app.palette_surface().expect("the palette is open");
            let mut ui = UserInterface::build(
                surface,
                Size::new(800.0, 600.0),
                Cache::default(),
                &mut renderer,
            );
            let mut stream =
                iced::runtime::task::into_stream(iced::widget::operation::focus::<Message>(focus))
                    .expect("a focus operation");
            while let Some(action) = block_on(stream.next()) {
                if let iced::runtime::Action::Widget(mut operation) = action {
                    loop {
                        ui.operate(&renderer, operation.as_mut());
                        match operation.finish() {
                            Outcome::Chain(next) => operation = next,
                            _ => break,
                        }
                    }
                }
            }
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &[iced::Event::Keyboard(event.clone())],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            (messages, statuses)
        };
        for message in messages {
            drop(app.update(message));
        }
        drop(app.update(Message::KeyEvent {
            event,
            captured: statuses == [iced::event::Status::Captured],
        }));
    }

    #[test]
    fn a_dialog_a_palette_entry_opens_hands_tab_back_when_it_closes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.core.set_keyboard_nav(true);
        drop(app.update(Message::Palette(Action::Open)));
        assert!(!app.core.keyboard_nav(), "the results own Tab");
        // The entry runs as the palette closes, while its Tab is still
        // suppressed: the dialog must not keep that as the reader's choice.
        drop(app.update(Message::Palette(Action::Run(MessageBox(Box::new(
            Message::ResumeConversation(resume_ui::Action::Open),
        ))))));
        assert!(!app.palette.is_open());
        assert!(app.resume_ui.open);
        assert!(!app.core.keyboard_nav(), "the picker owns Tab");
        drop(app.update(Message::ResumeConversation(resume_ui::Action::Close)));
        assert!(!app.resume_ui.open);
        assert!(app.core.keyboard_nav(), "the reader's choice is restored");
    }

    /// The row Enter takes stands off the row under the pointer: it is
    /// tinted with the accent, the hovered row only with the text color, so
    /// the two differ in hue and the hovered one is nearer a plain row, in
    /// the light theme as in the dark, where neutral shades sit close.
    #[test]
    fn the_selected_row_stands_off_a_hovered_one() {
        let fill = |style: cosmic::widget::button::Style| match style.background {
            Some(cosmic::iced::Background::Color(color)) => color,
            _ => cosmic::iced::Color::TRANSPARENT,
        };
        for theme in [cosmic::Theme::light(), cosmic::Theme::dark()] {
            let cosmic::theme::Button::Custom { active, .. } = palette_row_style(true) else {
                unreachable!("palette rows are custom styled");
            };
            let cosmic::theme::Button::Custom { hovered, .. } = palette_row_style(false) else {
                unreachable!("palette rows are custom styled");
            };
            // Over the palette's surface, as drawn.
            let ground = crate::design::component_base(&theme);
            let over = |fill: cosmic::iced::Color| crate::design::mix(ground, fill, fill.a);
            let chroma = |color: cosmic::iced::Color| {
                color.r.max(color.g).max(color.b) - color.r.min(color.g).min(color.b)
            };
            let plain = over(cosmic::iced::Color::TRANSPARENT);
            let hovered = over(fill(hovered(false, &theme)));
            let selected = over(fill(active(false, &theme)));
            assert!(
                chroma(selected) > chroma(hovered) + 0.04,
                "the selected row is tinted, the hovered one neutral: {selected:?}, {hovered:?}"
            );
            let distance = |a: cosmic::iced::Color, b: cosmic::iced::Color| {
                ((a.r - b.r).powi(2) + (a.g - b.g).powi(2) + (a.b - b.b).powi(2)).sqrt()
            };
            assert!(
                distance(hovered, plain) < distance(selected, hovered),
                "plain {plain:?}, hovered {hovered:?}, selected {selected:?}"
            );
        }
    }

    #[test]
    fn a_focused_row_draws_the_focus_ring_apart_from_its_selection_fill() {
        let theme = cosmic::Theme::dark();
        for selected in [false, true] {
            let cosmic::theme::Button::Custom {
                active, hovered, ..
            } = palette_row_style(selected)
            else {
                unreachable!("palette rows are custom styled");
            };
            let resting = active(false, &theme);
            let focused = active(true, &theme);
            assert_eq!(resting.outline_width, 0.0, "selected: {selected}");
            assert!(focused.outline_width > 0.0, "selected: {selected}");
            assert!(hovered(true, &theme).outline_width > 0.0);
            assert_eq!(
                focused.background, resting.background,
                "focus is a ring, not the selection's fill"
            );
        }
    }

    #[test]
    fn enter_on_a_focused_row_that_cannot_open_chooses_nothing_else() {
        let (mut app, _, ids) = super::super::sidebar_selection_ui::tests::fixture();
        drop(app.update(Message::Palette(Action::Query("#Channel".into()))));
        let row = |app: &Cagents, channel| {
            app.palette
                .results()
                .find_map(|entry| match &entry.message {
                    Message::Sidebar(SidebarAction::ActivateRow(activation))
                        if activation.row() == SelectionRow::Channel(channel) =>
                    {
                        entry.identity.clone()
                    }
                    _ => None,
                })
                .expect("the channel is a palette result")
        };
        let selected = app.palette.selected.clone().expect("a selection");
        let (focused, other) = if selected == row(&app, ids[0]) {
            (ids[1], ids[0])
        } else {
            (ids[0], ids[1])
        };
        assert_eq!(selected, row(&app, other));
        let focus = row(&app, focused).widget_id();
        // The focused row's channel moved to another checkout since the
        // palette listed it, so its activation is refused and the palette
        // stays open on the selection, another channel.
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == focused)
            .unwrap()
            .checkout = Some("/selection-project/new-checkout".into());
        app.refresh_sidebar_channels();
        press_in_palette(
            &mut app,
            focus,
            crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
                .code(keyboard::key::Code::Enter)
                .event(),
        );
        assert!(app.palette.is_open(), "the refused row keeps the palette");
        assert_eq!(
            app.durable.active_channel,
            Some(ids[2]),
            "the Enter the row answered did not also open the selection"
        );
    }

    #[test]
    fn a_held_reopen_leaves_the_palette_and_closed_pane_intact() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut closed = app.durable.cards[0].clone();
        closed.id = CardId::new();
        let card = closed.id;
        let scope = app.active_workspace_destination();
        app.recently_closed.push((closed, scope));
        drop(app.update_palette(Action::Open));
        let recents = app.settings.palette_recents.clone();
        let state = app.durable.clone();
        let open = app.workspace.focused();
        app.set_workspace_reopening(Some(
            super::super::shared_views::WorkspaceReopening::Unverified,
        ));
        let message = Message::RunCommand(Command::ReopenPane);
        assert_eq!(app.latest_reopen_candidate(), Some(card));
        assert_eq!(
            app.palette_workspace_hold_reason(&message),
            app.workspace_write_hold_reason()
        );
        drop(app.run_palette_command(message));
        drop(app.reopen_closed_pane(card)); // A keyboard or stale palette row can still dispatch.
        assert!(app.palette.is_open());
        assert_eq!(app.settings.palette_recents, recents);
        assert_eq!(app.recently_closed[0].0.id, card);
        assert_eq!(app.workspace.focused(), open);
        assert!(Arc::ptr_eq(&state, &app.durable));

        app.set_workspace_reopening(None);
        assert!(app.closed_pane_reopen_admitted(card));
    }

    /// Run a real scroll operation against the retained native widget tree.
    fn scroll_fixture_step(
        app: &Cagents,
        tree: &mut iced::advanced::widget::Tree,
        palette: bool,
        task: Task<Message>,
    ) -> f32 {
        use iced::advanced::{Layout, layout, widget::Operation};
        use iced::{Size, futures::StreamExt};
        struct Probe {
            id: widget::Id,
            offset: Option<f32>,
        }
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
                if id == Some(&self.id) {
                    self.offset = Some(translation.y);
                }
            }
        }
        let renderer = super::super::tests::headless_renderer();
        let mut view = if palette {
            app.palette_surface().unwrap()
        } else {
            app.card_view(app.workspace.focused().unwrap(), true, false)
        };
        tree.diff(view.as_widget_mut());
        let node = view.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(800.0, 300.0)),
        );
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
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
        let mut probe = Probe {
            id: if palette {
                widget::Id::new("palette.commands")
            } else {
                crate::settings_widgets::content_id()
            },
            offset: None,
        };
        view.as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut probe);
        probe.offset.expect("the results scrollable is mounted")
    }

    #[test]
    fn palette_query_and_reopen_reveal_the_first_selected_result() {
        use iced::advanced::widget::Tree;
        let mut app = settings_focus_fixture();
        let _ = app.update_palette(Action::Open);
        let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
        let scroll = || {
            iced::widget::operation::scroll_to(
                widget::Id::new("palette.commands"),
                iced::widget::operation::AbsoluteOffset { x: 0.0, y: 300.0 },
            )
        };
        assert!(scroll_fixture_step(&app, &mut tree, true, scroll()) > 0.0);
        // A space keeps every result, so clamping a shorter result set cannot
        // accidentally make this pass without applying the reveal operation.
        let query = app.update_palette(Action::Query(" ".into()));
        assert_eq!(scroll_fixture_step(&app, &mut tree, true, query), 0.0);
        assert!(scroll_fixture_step(&app, &mut tree, true, scroll()) > 0.0);
        let _ = app.update_palette(Action::Close);
        let reopen = app.update_palette(Action::Open);
        assert_eq!(scroll_fixture_step(&app, &mut tree, true, reopen), 0.0);
    }

    #[test]
    fn settings_category_and_query_changes_reveal_the_new_content_start() {
        use iced::advanced::widget::Tree;
        let mut app = settings_focus_fixture();
        app.settings_category = SettingsCategory::Keyboard;
        let mut tree = Tree::new(
            app.card_view(app.workspace.focused().unwrap(), true, false)
                .as_widget(),
        );
        let scroll = || {
            iced::widget::operation::scroll_to(
                crate::settings_widgets::content_id(),
                iced::widget::operation::AbsoluteOffset { x: 0.0, y: 300.0 },
            )
        };
        assert!(scroll_fixture_step(&app, &mut tree, false, scroll()) > 0.0);
        let category = app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard));
        assert_eq!(scroll_fixture_step(&app, &mut tree, false, category), 0.0);
        assert!(scroll_fixture_step(&app, &mut tree, false, scroll()) > 0.0);
        let query = app.update(Message::SettingsSearchChanged("keyboard".into()));
        assert_eq!(scroll_fixture_step(&app, &mut tree, false, query), 0.0);
    }

    /// Keep the real Settings pane mounted while the real palette comes and
    /// goes. Both controls must receive the same runtime focus operation.
    fn focus_fixture_view(app: &Cagents) -> Element<'_, Message> {
        widget::column::with_children(vec![
            app.card_view(app.workspace.focused().unwrap(), true, false),
            app.palette_surface()
                .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
            app.pane_rename_surface()
                .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
        ])
        .into()
    }

    fn focus_fixture_step(
        app: &Cagents,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        task: Task<Message>,
        type_text: bool,
    ) -> Vec<Message> {
        use iced::advanced::{Layout, Shell, clipboard, layout, mouse};
        use iced::{Event, Rectangle, Size, futures::StreamExt};

        let mut element = focus_fixture_view(app);
        tree.diff(element.as_widget_mut());
        let viewport = Rectangle::with_size(Size::new(1000.0, 1600.0));
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut messages = Vec::new();
        executor.block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                // Apply actual immediate runtime effects. Destination changes
                // also schedule maintenance timers; they are not the focus
                // contract and need not finish before typing into the widget.
                while let Ok(Some(action)) =
                    tokio::time::timeout(Duration::from_millis(250), stream.next()).await
                {
                    match action {
                        iced::runtime::Action::Widget(operation) => {
                            let mut next = Some(operation);
                            while let Some(mut operation) = next.take() {
                                element.as_widget_mut().operate(
                                    tree,
                                    Layout::new(&node),
                                    renderer,
                                    operation.as_mut(),
                                );
                                if let iced::advanced::widget::operation::Outcome::Chain(chained) =
                                    operation.finish()
                                {
                                    next = Some(chained);
                                }
                            }
                        }
                        iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                            messages.push(message);
                        }
                        iced::runtime::Action::Window(_) => {}
                        _ => panic!("unexpected runtime action in focus fixture"),
                    }
                }
            }
        });
        executor.shutdown_background();
        if type_text {
            element.as_widget_mut().update(
                tree,
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character("x".into()),
                    modified_key: keyboard::Key::Character("x".into()),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyX),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: Some("x".into()),
                    repeat: false,
                }),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        messages
    }

    #[test]
    fn empty_palette_enter_restores_retained_settings_input_like_escape() {
        use iced::advanced::widget::Tree;

        // Enter on nothing, Escape, and a press beyond it or the window
        // losing the keyboard, all give the keyboard back alike.
        for dismiss in [Action::Submit, Action::Close, Action::Dismiss] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let card = app.workspace.focused().unwrap();
            app.cards.insert(card, CardRuntime::Settings);
            app.card_state_mut(card).unwrap().kind = CardKind::Settings;
            let renderer = super::super::tests::headless_renderer();
            let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
            let focus = iced::widget::operation::focus(crate::settings_widgets::search_id())
                .map(cosmic::Action::App);
            let initial = focus_fixture_step(&app, &mut tree, &renderer, focus, true);
            assert!(initial.iter().any(|message| matches!(
                message, Message::SettingsSearchChanged(value) if value == "x"
            )));

            let open = app.update_palette(Action::Open);
            let _ = app.update_palette(Action::Query("zzqxv978unmatched".into()));
            assert!(app.palette_entries().is_empty());
            let while_open = focus_fixture_step(&app, &mut tree, &renderer, open, true);
            assert!(
                !while_open
                    .iter()
                    .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
            );
            assert!(
                while_open
                    .iter()
                    .any(|message| matches!(message, Message::Palette(Action::Query(_))))
            );

            let dismiss = app.update_palette(dismiss);
            assert!(!app.palette.is_open());
            let after = focus_fixture_step(&app, &mut tree, &renderer, dismiss, true);
            assert!(after.iter().any(|message| matches!(
                message, Message::SettingsSearchChanged(value) if value == "x"
            )));
        }
    }

    fn palette_shortcut(character: &str, shift: bool) -> Message {
        let mut modifiers = keyboard::Modifiers::CTRL;
        if shift {
            modifiers |= keyboard::Modifiers::SHIFT;
        }
        let code = match character {
            "p" => keyboard::key::Code::KeyP,
            other => panic!("no code for {other}"),
        };
        super::super::tests::KeyPress::character(character)
            .modified(&if shift {
                character.to_uppercase()
            } else {
                character.to_owned()
            })
            .code(code)
            .modifiers(modifiers)
            .message(false)
    }

    /// The window's whole view, laid out at 1200 by 900, takes one press of
    /// `button` at `at`; what the press and its release publish is
    /// returned, leaving out the hover that moving there reports.
    fn press_in_window(
        app: &Cagents,
        at: iced::Point,
        button: iced::mouse::Button,
    ) -> Vec<Message> {
        use iced::{
            Size,
            advanced::clipboard,
            mouse,
            runtime::user_interface::{Cache, UserInterface},
        };
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            app.view(),
            Size::new(1200.0, 900.0),
            Cache::default(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let cursor = mouse::Cursor::Available(at);
        let _ = ui.update(
            &[iced::Event::Mouse(mouse::Event::CursorMoved {
                position: at,
            })],
            cursor,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages.clear();
        let _ = ui.update(
            &[
                iced::Event::Mouse(mouse::Event::ButtonPressed(button)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            cursor,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    }

    #[test]
    fn a_press_beyond_the_palette_only_closes_it() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let left = iced::mouse::Button::Left;
        let closed = press_in_window(&app, iced::Point::new(600.0, 450.0), left);
        drop(app.update(Message::Palette(Action::Open)));
        assert!(app.palette.is_open());
        // On its search field, near the window's top, a press is its own.
        let field = iced::Point::new(600.0, 2.0 * design::HEADER_HEIGHT + 20.0);
        let inside = press_in_window(&app, field, left);
        assert!(
            !inside
                .iter()
                .any(|message| matches!(message, Message::Palette(Action::Dismiss))),
            "{inside:?}"
        );
        // Over the pane below it, the sidebar and the status bar, it closes
        // the palette and does nothing else, whatever it was over.
        for at in [
            iced::Point::new(600.0, 750.0),
            iced::Point::new(20.0, 450.0),
            iced::Point::new(600.0, 890.0),
        ] {
            // Whichever button: a right press asks nothing beneath for its
            // menu, nor does a middle one paste there.
            for button in [
                left,
                iced::mouse::Button::Right,
                iced::mouse::Button::Middle,
            ] {
                let outside = press_in_window(&app, at, button);
                assert!(
                    matches!(outside.as_slice(), [Message::Palette(Action::Dismiss)]),
                    "{button:?} at {at:?}: {outside:?}, with the palette closed: {closed:?}"
                );
            }
        }
        let card = app.workspace.focused();
        drop(app.update(Message::Palette(Action::Dismiss)));
        assert!(!app.palette.is_open());
        assert_eq!(app.workspace.focused(), card, "the pane in use stays so");
        // Closed, the window answers presses as it did.
        assert!(
            !press_in_window(&app, iced::Point::new(600.0, 450.0), left)
                .iter()
                .any(|message| matches!(message, Message::Palette(_)))
        );
    }

    #[test]
    fn a_dismissal_cancels_a_shortcut_being_recorded() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let before = app.settings.keyboard_shortcuts.clone();
        drop(app.update(Message::Palette(Action::Record(
            SettingsField::ShortcutCommandPalette,
        ))));
        assert!(app.palette.is_open() && app.palette_records_keys());
        drop(app.update(Message::Palette(Action::Dismiss)));
        assert!(!app.palette.is_open() && !app.palette_records_keys());
        assert_eq!(app.settings.keyboard_shortcuts, before);
        // Nothing open, a stray dismissal changes nothing.
        drop(app.update(Message::Palette(Action::Dismiss)));
        assert!(!app.palette.is_open());
    }

    #[test]
    fn the_palette_shortcut_closes_its_own_page_and_switches_from_another() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let everything = |app: &Cagents| app.palette.query.as_deref() == Some("");
        drop(app.update(palette_shortcut("p", true)));
        assert!(everything(&app));
        // Held, it repeats nothing.
        drop(
            app.update(
                super::super::tests::KeyPress::character("p")
                    .modified("P")
                    .code(keyboard::key::Code::KeyP)
                    .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT)
                    .repeat(true)
                    .message(false),
            ),
        );
        assert!(everything(&app));
        drop(app.update(palette_shortcut("p", true)));
        assert!(!app.palette.is_open(), "pressed again, it closes");

        // A typed query is still the palette's own page.
        drop(app.update(palette_shortcut("p", true)));
        drop(app.update(Message::Palette(Action::Query("@pane".into()))));
        drop(app.update(palette_shortcut("p", true)));
        assert!(!app.palette.is_open());

        // From the saved commands, it goes to everything; their own
        // shortcut goes back to them, and pressed there closes them.
        drop(app.update(palette_shortcut("p", false)));
        assert!(app.palette_shows_commands());
        drop(app.update(palette_shortcut("p", true)));
        assert!(everything(&app) && !app.palette_shows_commands());
        drop(app.update(palette_shortcut("p", false)));
        assert!(app.palette_shows_commands());
        drop(app.update(palette_shortcut("p", false)));
        assert!(!app.palette.is_open());
    }

    #[test]
    fn losing_the_keyboard_closes_the_palette_unless_it_comes_back() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        drop(app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(main, true),
        )));
        drop(app.update(Message::Palette(Action::Open)));
        // The keyboard leaves and comes straight back, as it does through a
        // passing compositor surface: the palette stays.
        drop(app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(main, false),
        )));
        assert!(
            app.palette.is_open(),
            "it waits to see where the keyboard goes"
        );
        drop(app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(main, true),
        )));
        drop(app.update(Message::Palette(Action::KeyboardLeft)));
        assert!(app.palette.is_open());
        // Gone to another application, it closes.
        drop(app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(main, false),
        )));
        drop(app.update(Message::Palette(Action::KeyboardLeft)));
        assert!(!app.palette.is_open());
    }

    #[test]
    fn page_home_and_end_move_the_selection_without_wrapping() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        drop(app.update(Message::Palette(Action::Open)));
        let count = app.palette.matches.len();
        assert!(count > 2 * PAGE, "the fixture offers pages of results");
        let press =
            |app: &mut Cagents, key: keyboard::key::Named, modifiers: keyboard::Modifiers| {
                let event = super::super::tests::KeyPress::named(key)
                    .modifiers(modifiers)
                    .event();
                drop(app.palette_key_event(&event).expect("the palette's key"));
                app.selected_palette_index()
            };
        use keyboard::key::Named;
        let none = keyboard::Modifiers::empty();
        assert_eq!(app.selected_palette_index(), Some(0));
        assert_eq!(press(&mut app, Named::PageDown, none), Some(PAGE));
        assert_eq!(press(&mut app, Named::PageDown, none), Some(2 * PAGE));
        assert_eq!(press(&mut app, Named::PageUp, none), Some(PAGE));
        assert_eq!(press(&mut app, Named::End, none), Some(count - 1));
        assert_eq!(
            press(&mut app, Named::PageDown, none),
            Some(count - 1),
            "a page step stops at the end rather than wrapping"
        );
        assert_eq!(
            press(&mut app, Named::ArrowDown, none),
            Some(0),
            "Down wraps"
        );
        assert_eq!(
            press(&mut app, Named::ArrowUp, none),
            Some(count - 1),
            "Up wraps"
        );
        assert_eq!(press(&mut app, Named::Home, none), Some(0));
        assert_eq!(press(&mut app, Named::PageUp, none), Some(0));
        // With text in the field, Home and End move its caret, and Ctrl
        // reaches the ends of the results.
        drop(app.update(Message::Palette(Action::Query("e".into()))));
        let count = app.palette.matches.len();
        assert_eq!(press(&mut app, Named::End, none), Some(0));
        let command = keyboard::Modifiers::COMMAND;
        assert_eq!(press(&mut app, Named::End, command), Some(count - 1));
        assert_eq!(press(&mut app, Named::Home, none), Some(count - 1));
        assert_eq!(press(&mut app, Named::Home, command), Some(0));
    }

    /// The keys reveal the result they move to in the frame they move, from
    /// the view the results last reported, so the rows built are the ones
    /// scrolled to rather than blank room until the scroll reports.
    #[test]
    fn the_keyboard_scrolls_the_results_it_builds_to_the_selection() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        drop(app.update(Message::Palette(Action::Open)));
        let recents = RecentRanks::from_recents(&app.settings.palette_recents);
        let entries: Vec<_> = (0..600)
            .map(|index| {
                app.palette_entry(
                    (
                        format!("Open workspace: {index}"),
                        Detail::Text(String::new()),
                        // Each its own result, as panes are.
                        Message::Palette(Action::FocusPane(CardId::new())),
                    ),
                    false,
                    false,
                    &recents,
                )
            })
            .collect();
        app.palette.entries = entries;
        app.palette.matches = (0..600).collect();
        // The results stand in for the workspace's, which a projection
        // would build again, so they are told of their view directly.
        drop(app.update_palette(Action::Scrolled {
            offset: 0.0,
            viewport: RESULTS_HEIGHT,
        }));
        let key = |app: &mut Cagents, key: keyboard::key::Named| {
            let event = super::super::tests::KeyPress::named(key).event();
            drop(app.palette_key_event(&event).expect("the palette's key"));
        };
        let shows = |app: &Cagents| {
            let selected = app.selected_palette_index().unwrap();
            let scroll = app.palette.results.offset();
            let top = ROWS.top(selected);
            assert!(
                top >= scroll && top + ROWS.height <= scroll + RESULTS_HEIGHT,
                "result {selected} at {top} is outside {scroll}..{}",
                scroll + RESULTS_HEIGHT
            );
            let built = ROWS.built(scroll, RESULTS_HEIGHT, 600);
            assert!(built.contains(&selected), "{built:?}");
            assert!(built.len() < 40, "only the rows near view: {built:?}");
            selected
        };
        for _ in 0..40 {
            key(&mut app, keyboard::key::Named::PageDown);
        }
        assert!(shows(&app) > 100);
        // Up from the first wraps to the last, a long way down.
        key(&mut app, keyboard::key::Named::Home);
        assert_eq!(shows(&app), 0);
        key(&mut app, keyboard::key::Named::ArrowUp);
        assert_eq!(shows(&app), 599);
        key(&mut app, keyboard::key::Named::ArrowDown);
        assert_eq!(shows(&app), 0);
        // A new page of the palette starts from the top again.
        drop(app.update(Message::Palette(Action::Open)));
        assert_eq!(app.palette.results.offset(), 0.0);
    }

    #[test]
    fn a_label_mutes_its_verb_and_place_around_the_matches() {
        let label = "Focus pane: Build · cagents";
        fn text<'a>(label: &'a str, query: &str, placed: bool) -> Vec<(&'a str, bool)> {
            label_marks(label, query, false, placed)
                .into_iter()
                .map(|(range, matched)| (&label[range], matched))
                .collect()
        }
        assert_eq!(
            text(label, "", true),
            [("Focus pane: ", false), (" · cagents", false)]
        );
        assert_eq!(
            text(label, "cag", true),
            [
                ("Focus pane: ", false),
                (" · ", false),
                ("cag", true),
                ("ents", false)
            ]
        );
        assert_eq!(
            text(label, "bui", true),
            [
                ("Focus pane: ", false),
                ("Bui", true),
                (" · cagents", false)
            ]
        );
        // A command has no place to mute, and its matches stand alone.
        assert_eq!(text("New terminal", "term", false), [("term", true)]);
    }

    #[test]
    fn many_results_build_only_the_rows_in_and_near_view() {
        use iced::advanced::{Layout, layout, widget::Operation, widget::Tree};
        use iced::{Rectangle, Size};
        struct Rows(usize);
        impl Operation for Rows {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                _id: Option<&widget::Id>,
                _bounds: Rectangle,
                _state: &mut dyn iced::advanced::widget::operation::Focusable,
            ) {
                self.0 += 1;
            }
        }
        let mut app = super::super::tests::context_inspector_test_app(true);
        drop(app.update(Message::Palette(Action::Open)));
        let recents = RecentRanks::from_recents(&app.settings.palette_recents);
        let entries: Vec<_> = (0..5_000)
            .map(|index| {
                app.palette_entry(
                    (
                        format!("Open workspace: {index}"),
                        Detail::Text(String::new()),
                        Message::RunCommand(Command::NewTerminal),
                    ),
                    false,
                    false,
                    &recents,
                )
            })
            .collect();
        app.palette.entries = entries;
        app.palette.matches = (0..5_000).collect();
        let renderer = super::super::tests::headless_renderer();
        let mut element = app.palette_surface().unwrap();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
        );
        let mut rows = Rows(0);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut rows);
        // The field, and three views of rows at most.
        let view = (RESULTS_HEIGHT / (ROW_HEIGHT + ROW_SPACING)).ceil() as usize;
        assert!(rows.0 <= 1 + 3 * view + 2, "{} focusable controls", rows.0);
        assert!(rows.0 > view, "{} focusable controls", rows.0);
    }

    fn settings_focus_fixture() -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards.insert(card, CardRuntime::Settings);
        app.card_state_mut(card).unwrap().kind = CardKind::Settings;
        app
    }

    #[test]
    fn selected_no_op_command_restores_retained_settings_input() {
        use iced::advanced::widget::Tree;

        let mut app = settings_focus_fixture();
        let before = app.workspace.order().collect::<Vec<_>>();
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
        let open = app.update_palette(Action::Open);
        let _ = app.update_palette(Action::Query("move pane left".into()));
        assert_eq!(app.palette_entries().len(), 1);
        let _ = focus_fixture_step(&app, &mut tree, &renderer, open, false);
        let submit = app.update_palette(Action::Submit);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
        assert!(!app.palette.is_open());
        let after = focus_fixture_step(&app, &mut tree, &renderer, submit, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));
    }

    #[test]
    fn palette_command_uses_new_settings_destination_for_restoration() {
        use iced::advanced::widget::Tree;

        let mut app = super::super::tests::context_inspector_test_app(true);
        let original = app.workspace.focused().unwrap();
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
        let open = app.update_palette(Action::Open);
        let _ = app.update_palette(Action::Query("open settings".into()));
        assert_eq!(app.palette_entries().len(), 1);
        let _ = focus_fixture_step(&app, &mut tree, &renderer, open, false);
        let submit = app.update_palette(Action::Submit);
        let destination = app.workspace.focused().unwrap();
        assert_ne!(destination, original);
        assert!(matches!(
            app.cards.get(&destination),
            Some(CardRuntime::Settings)
        ));
        let after = focus_fixture_step(&app, &mut tree, &renderer, submit, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));
    }

    #[test]
    fn palette_command_explicit_rename_focus_wins_over_pane_restoration() {
        use iced::advanced::widget::Tree;

        for click in [false, true] {
            let mut app = settings_focus_fixture();
            let renderer = super::super::tests::headless_renderer();
            let mut tree = Tree::new(focus_fixture_view(&app).as_widget());
            let open = app.update_palette(Action::Open);
            let _ = app.update_palette(Action::Query("rename pane".into()));
            assert_eq!(app.palette_entries().len(), 1);
            let _ = focus_fixture_step(&app, &mut tree, &renderer, open, false);
            let run = if click {
                let (_, _, message) = app.palette_entries().pop().unwrap();
                app.update_palette(Action::Run(MessageBox(Box::new(message))))
            } else {
                app.update_palette(Action::Submit)
            };
            assert!(app.pane_rename_surface().is_some());
            let after = focus_fixture_step(&app, &mut tree, &renderer, run, true);
            assert!(after.iter().any(|message| matches!(
                message, Message::ChromeUi(chrome_ui::Action::RenameChanged(value)) if value == "x"
            )));
            assert!(
                !after
                    .iter()
                    .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
            );
        }
    }

    #[test]
    fn captured_new_tab_shortcut_creates_a_thread_once_and_respects_modals() {
        for captured in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let press = |repeat| keyboard::Event::KeyPressed {
                key: keyboard::Key::Character("t".into()),
                modified_key: keyboard::Key::Character("t".into()),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyT),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::COMMAND,
                text: None,
                repeat,
            };
            let before = app.workspace.order().count();
            let _ = app.update(Message::KeyEvent {
                event: press(false),
                captured,
            });
            assert_eq!(app.workspace.order().count(), before + 1);
            let card = app.workspace.focused().unwrap();
            assert!(matches!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(_)
            ));
            let _ = app.update(Message::KeyEvent {
                event: press(true),
                captured,
            });
            assert_eq!(app.workspace.order().count(), before + 1);

            let _ = app.update_palette(Action::Open);
            let _ = app.update(Message::KeyEvent {
                event: press(false),
                captured,
            });
            assert_eq!(app.workspace.order().count(), before + 1);
        }
    }

    #[test]
    fn closing_shortcut_recording_dismisses_the_modal_and_preserves_the_binding() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let before = app
            .settings_draft
            .shortcut_value(Command::CommandPalette)
            .unwrap()
            .to_owned();
        let _ = app.update_palette(Action::Record(SettingsField::ShortcutCommandPalette));
        assert!(app.palette.is_open());
        let _ = app.update_palette(Action::Close);
        assert!(!app.palette.is_open());
        assert_eq!(
            app.settings_draft
                .shortcut_value(Command::CommandPalette)
                .unwrap(),
            before
        );
    }
    /// An application page has no inspector, so the palette offers no
    /// command to toggle one there.
    #[test]
    fn palette_offers_the_inspector_only_where_the_focused_pane_has_one() {
        let offers = |app: &Cagents| {
            app.palette_entries().iter().any(|(_, _, message)| {
                matches!(message, Message::RunCommand(Command::ToggleInspector))
            })
        };
        let mut app = super::super::tests::context_inspector_test_app(true);
        assert!(offers(&app), "a terminal has an inspector");
        for page in [
            CardKind::Settings,
            CardKind::Accounts,
            CardKind::Automations,
            CardKind::Work,
        ] {
            drop(app.open_utility_card(page.clone()));
            assert!(!offers(&app), "{page:?} has no inspector");
        }
        assert!(
            !offers(&super::super::tests::context_inspector_test_app(false)),
            "nor does a window with no pane"
        );
    }
    #[test]
    fn palette_filters_commands_without_changing_workspace() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let before = app.workspace.order().collect::<Vec<_>>();
        let _ = app.update_palette(Action::Open);
        let _ = app.update_palette(Action::Query("newthr".into()));
        let entries = app.palette_entries();
        assert!(
            entries
                .iter()
                .any(|(label, _, message)| label == "New thread"
                    && matches!(message, Message::RunCommand(Command::NewThread)))
        );
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
        let _ = app.update_palette(Action::Close);
        assert!(!app.palette.is_open());
    }
    #[test]
    fn palette_filter_scores_each_entry_once() {
        let mut app = settings_focus_fixture();
        drop(app.update_palette(Action::Open));
        app.palette.query = Some("se".into());
        let entry = |label: &str| {
            (
                label.into(),
                String::new().into(),
                Message::RunCommand(Command::OpenSettings),
            )
        };
        let entries = vec![entry("Settings"), entry("New session"), entry("Unmatched")];
        let count = entries.len();
        SCORES.with(|scores| scores.set(0));
        let filtered = app.filter_palette_entries(entries);
        assert_eq!(SCORES.with(|scores| scores.get()), count);
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn typing_and_drawing_reuse_the_entries_the_palette_built() {
        super::super::projection_oracle::disable_settling();
        let mut app = settings_focus_fixture();
        drop(app.project_workspace(false));
        drop(app.update(Message::Palette(Action::Open)));
        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        for query in ["s", "se", "set", "se"] {
            drop(app.update(Message::Palette(Action::Query(query.into()))));
            drop(app.palette_surface());
        }
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);
        let fresh = app.palette_entries();
        let cached: Vec<_> = app
            .palette
            .results()
            .map(|entry| (entry.label.clone(), entry.message.clone()))
            .collect();
        assert!(!cached.is_empty());
        assert_eq!(
            format!("{cached:?}"),
            format!(
                "{:?}",
                fresh
                    .into_iter()
                    .map(|(label, _, message)| (label, message))
                    .collect::<Vec<_>>()
            ),
            "a refiltered query shows what a fresh build would"
        );
    }

    #[test]
    fn palette_filter_order_is_unchanged() {
        let mut app = settings_focus_fixture();
        let card = app.workspace.focused().unwrap();
        let other = CardId::new();
        let channel = crate::model::ChannelId::new();
        let other_channel = crate::model::ChannelId::new();
        let entry = |label: &str, message| (label.to_owned(), String::new().into(), message);
        let project = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "Fixture".into(),
            "/fixture".into(),
            Vec::new(),
            Vec::new(),
        );
        let channel_message = |id| {
            let entry = SidebarChannel::new(id, "release".into(), false, None, false, 0, false, 1);
            Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
                Current::Channel(&project, &entry),
            )))
        };
        let entries = vec![
            entry("Settings", Message::RunCommand(Command::OpenSettings)),
            entry("Settings", Message::RunCommand(Command::ToggleInspector)),
            entry("Settings", Message::RunCommand(Command::CommandPalette)),
            entry("Settings", Message::RunCommand(Command::NewThread)),
            entry("Settings", Message::RunCommand(Command::NewTerminal)),
            entry(
                "Focus pane: Settings",
                Message::Palette(Action::FocusPane(card)),
            ),
            entry(
                "Focus pane: Settings",
                Message::Palette(Action::FocusPane(other)),
            ),
            entry("Open channel: release", channel_message(channel)),
            entry("Open channel: release", channel_message(other_channel)),
            entry(
                "Move pane to channel: #release",
                Message::MovePaneToChannel { card, channel },
            ),
            entry("ΟΣ", Message::RunCommand(Command::ReopenPane)),
            entry("ΟΣ extra", Message::RunCommand(Command::MovePaneLeft)),
            entry("ΟΣΑ", Message::RunCommand(Command::MovePaneRight)),
        ];
        app.settings.palette_recents = [8, 6, 3]
            .map(|index| entry_key(&entries[index].2).unwrap())
            .into();
        let identities = |entries: Vec<(String, String, Message)>| {
            entries
                .into_iter()
                .map(|(label, hint, message)| (label, hint, EntryIdentity::capture(&message)))
                .collect::<Vec<_>>()
        };
        for move_pane in [None, Some(card)] {
            app.palette.move_pane = move_pane;
            for raw_query in ["", "set", ">set", "@", "#rel", "ΟΣ"] {
                app.palette.query = Some(raw_query.into());
                let moving = move_pane.is_some();
                let (category, query) = palette_mode_query(raw_query, moving);
                // Reference the previous retain + cached-key sort, including both scores.
                let mut expected = entries.clone();
                expected.retain(|(label, _, message)| {
                    category.is_none_or(|category| entry_category(message) == category)
                        && match_score(search_label(label, moving), query).is_some()
                });
                expected.sort_by_cached_key(|(label, _, message)| {
                    let recent = entry_key(message)
                        .and_then(|key| {
                            app.settings
                                .palette_recents
                                .iter()
                                .position(|recent| *recent == key)
                        })
                        .unwrap_or(usize::MAX);
                    let common = match message {
                        Message::RunCommand(Command::NewTerminal) => 0,
                        Message::RunCommand(Command::NewThread) => 1,
                        Message::RunCommand(Command::OpenSettings) => 2,
                        _ => 3,
                    };
                    (
                        match_score(search_label(label, moving), query).unwrap_or(usize::MAX),
                        recent,
                        common,
                    )
                });
                assert_eq!(
                    identities(app.filter_palette_entries(entries.clone())),
                    identities(
                        expected
                            .into_iter()
                            .map(|(label, hint, message)| {
                                (label, app.palette_detail(&hint).to_owned(), message)
                            })
                            .collect()
                    ),
                    "query {raw_query:?}, moving {moving}"
                );
            }
        }
    }

    #[test]
    fn palette_ranks_useful_matches_and_restores_bounded_recent_commands() {
        assert!(match_score("feature login", "feat") < match_score("alpha-wt-feat", "feat"));
        assert!(match_score("alpha-wt-feat", "feat") < match_score("defeated", "feat"));
        let mut labels = [
            "Investigate task in alpha-wt-refactor-ui",
            "refactor ui · alpha",
            "prepare follow-on refactoring",
        ];
        labels.sort_by_cached_key(|label| match_score(label, "refactor"));
        assert_eq!(labels[0], "refactor ui · alpha");
        let mut app = settings_focus_fixture();
        app.settings.palette_recents = (0..30).map(|i| format!("retired:{i}")).collect();
        for command in [
            Command::NewTerminal,
            Command::OpenSettings,
            Command::OpenSettings,
        ] {
            drop(app.run_palette_command(Message::RunCommand(command)));
        }
        let selected = entry_key(&Message::RunCommand(Command::OpenSettings)).unwrap();
        assert_eq!(app.settings.palette_recents.len(), 24);
        assert_eq!(
            app.settings
                .palette_recents
                .iter()
                .filter(|key| **key == selected)
                .count(),
            1
        );
        drop(app.update_palette(Action::Open));
        let entries = app.palette_entries();
        assert!(matches!(
            entries[0].2,
            Message::RunCommand(Command::OpenSettings)
        ));
        assert!(matches!(
            entries[1].2,
            Message::RunCommand(Command::NewTerminal)
        ));
        for prefix in ['>', '@', '#'] {
            app.palette.query = Some(prefix.to_string());
            assert!(
                app.palette_entries()
                    .iter()
                    .all(|entry| entry_category(&entry.2) == prefix)
            );
        }
    }

    #[test]
    fn palette_finds_inactive_panes_with_workspace_and_unread_status_then_navigates() {
        let mut app = settings_focus_fixture();
        let original = app.workspace.focused().unwrap();
        let mut other = app.card_state(original).unwrap().clone();
        other.id = CardId::new();
        other.title = "Migration agent".into();
        let path = PathBuf::from("/palette-inactive-worktree");
        app.worktree_owners.insert(other.id, path.clone());
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(other.id, path.clone());
        Arc::make_mut(&mut app.durable).cards.push(other.clone());
        app.sidebar_state.observe_agent_update(
            other.id,
            ProjectId::new(),
            crate::model::WorktreeId::new(),
        );
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query("@migration".into())));
        let mut entries = app.palette_entries();
        assert_eq!(entries.len(), 1);
        let (label, status, message) = entries.pop().unwrap();
        assert!(label.contains("palette-inactive-worktree"));
        assert_eq!(status, "• Unread");
        drop(app.run_palette_command(message));
        assert_eq!(app.active_workspace, Some(path));
        assert_eq!(app.workspace.focused(), Some(other.id));
    }

    fn inactive_palette_pane(channel: bool) -> (Cagents, CardId, PathBuf) {
        let mut app = settings_focus_fixture();
        let mut card = app
            .card_state(app.workspace.focused().unwrap())
            .unwrap()
            .clone();
        card.id = CardId::new();
        card.title = "Held pane".into();
        let path = PathBuf::from("/palette-held-workspace");
        let project = ProjectId::new();
        app.sidebar_model.projects.push(
            SidebarProject::new(
                project,
                RepositoryId::new(),
                "Held workspace".into(),
                path.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        if channel {
            Arc::make_mut(&mut app.durable)
                .channels
                .push(crate::model::ProjectChannel {
                    id: crate::model::ChannelId::new(),
                    project_id: project,
                    title: "Held channel".into(),
                    title_source: Default::default(),
                    ordinal: 0,
                    shared: false,
                    cards: vec![card.id],
                    focused: Some(card.id),
                    checkout: None,
                });
        } else {
            app.worktree_owners.insert(card.id, path.clone());
            Arc::make_mut(&mut app.durable)
                .card_scopes
                .insert(card.id, path.clone());
        }
        let id = card.id;
        Arc::make_mut(&mut app.durable).cards.push(card);
        (app, id, path)
    }

    #[test]
    fn held_palette_pane_action_cannot_change_scope_after_actual_update_prepare() {
        for channel in [false, true] {
            let (mut app, target, path) = inactive_palette_pane(channel);
            drop(app.update(Message::Palette(Action::Open)));
            drop(app.update(Message::Palette(Action::Query("@held pane".into()))));
            let (_, _, selected) = app.palette_entries().into_iter().find(|entry| {
                matches!(entry.2, Message::Palette(Action::FocusPane(id)) if id == target)
            }).unwrap();
            let held = Message::Palette(Action::Run(MessageBox(Box::new(selected))));
            let before = (
                app.active_workspace.clone(),
                app.durable.active_channel,
                app.workspace.order().collect::<Vec<_>>(),
                app.workspace.focused(),
                app.settings.palette_recents.clone(),
            );
            let (response, _) = std::sync::mpsc::sync_channel(1);
            drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
                action: instance::UiUpdateAction::Prepare,
                response,
            })));
            assert!(
                app.update_prepared,
                "real Prepare admitted the palette-open window"
            );
            drop(app.update(held.clone()));
            assert_eq!(
                (
                    app.active_workspace.clone(),
                    app.durable.active_channel,
                    app.workspace.order().collect::<Vec<_>>(),
                    app.workspace.focused(),
                    app.settings.palette_recents.clone()
                ),
                before
            );
            assert_eq!(app.palette.query.as_deref(), Some("@held pane"));
            let (response, receiver) = std::sync::mpsc::sync_channel(1);
            drop(app.update(Message::UiUpdate(instance::UiUpdateRequest {
                action: instance::UiUpdateAction::Cancel,
                response,
            })));
            assert_eq!(receiver.try_recv().unwrap(), "ok");
            drop(app.update(held));
            assert_eq!(app.active_workspace.as_ref(), Some(&path));
            assert_eq!(app.workspace.focused(), Some(target));
        }
    }

    #[test]
    fn held_palette_pane_action_refuses_deleting_workspaces_and_closing_projects() {
        for channel in [false, true] {
            for closing in [false, true] {
                let (mut app, target, path) = inactive_palette_pane(channel);
                let before = (
                    app.active_workspace.clone(),
                    app.durable.active_channel,
                    app.workspace.order().collect::<Vec<_>>(),
                    app.workspace.focused(),
                );
                if closing {
                    let project = app.sidebar_model.projects.last().unwrap().id;
                    app.project_ui.closing.insert(project, path.clone());
                } else {
                    app.project_ui.begin_deleting(path);
                }
                drop(app.update(Message::Palette(Action::Run(MessageBox(Box::new(
                    Message::Palette(Action::FocusPane(target)),
                ))))));
                assert_eq!(
                    (
                        app.active_workspace.clone(),
                        app.durable.active_channel,
                        app.workspace.order().collect::<Vec<_>>(),
                        app.workspace.focused()
                    ),
                    before
                );
                let warning = TransientNotice::warning(if closing {
                    "That project is being removed."
                } else {
                    "That worktree is being deleted."
                });
                assert!(app.status.is_none(), "actual update drained the warning");
                assert!(app.notices.recent().any(|entry| entry.notice == warning));
            }
        }
    }

    #[test]
    fn captured_pane_focus_refuses_a_closed_target_and_a_modal() {
        let mut app = settings_focus_fixture();
        let focused = app.workspace.focused();
        let mut other = app.card_state(focused.unwrap()).unwrap().clone();
        other.id = CardId::new();
        Arc::make_mut(&mut app.durable).cards.push(other.clone());
        app.resume_ui.open = true;
        drop(app.update_palette(Action::FocusPane(other.id)));
        assert_eq!(app.workspace.focused(), focused);
        app.resume_ui.open = false;
        app.card_state_mut(other.id).unwrap().existence = project_ui::removed_existence("closed");
        drop(app.update_palette(Action::FocusPane(other.id)));
        assert_eq!(app.workspace.focused(), focused);
    }

    #[test]
    fn pane_rename_survives_runtime_title_updates() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        let _ = app.update_chrome(chrome_ui::Action::Rename(id));
        let _ = app.update_chrome(chrome_ui::Action::RenameChanged("Migration agent".into()));
        let _ = app.update_chrome(chrome_ui::Action::RenameSubmit);
        // The card's own title follows its runtime beneath the name.
        assert!(app.apply_reported_title(id, "fish /some/path".into()));
        assert_eq!(app.card_state(id).unwrap().title, "fish /some/path");
        assert_eq!(
            app.card_display_title(app.card_state(id).unwrap()),
            "Migration agent"
        );
    }

    #[test]
    fn an_open_palette_shows_a_pane_renamed_through_an_update() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        drop(app.update(Message::Palette(Action::Open)));
        drop(app.update(Message::Palette(Action::Query("@".into()))));
        let renamed = |app: &Cagents| app.palette.projection_view().contains("Migration agent");
        assert!(!renamed(&app));
        for action in [
            chrome_ui::Action::Rename(id),
            chrome_ui::Action::RenameChanged("Migration agent".into()),
            chrome_ui::Action::RenameSubmit,
        ] {
            drop(app.update(Message::ChromeUi(action)));
        }
        assert_eq!(
            app.card_display_title(app.card_state(id).unwrap()),
            "Migration agent"
        );
        assert!(renamed(&app), "{}", app.palette.projection_view());
    }
    #[test]
    fn card_index_tolerates_insertions_before_the_cached_position() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        let _ = app.sync_chrome();
        let mut other = app.card_state(id).unwrap().clone();
        other.id = CardId::new();
        Arc::make_mut(&mut app.durable).cards.insert(0, other);
        assert_eq!(app.card_state(id).unwrap().id, id);
        assert_eq!(app.card_state_mut(id).unwrap().id, id);
    }
    #[test]
    fn move_picker_ranks_destinations_and_keeps_category_prefixes_literal() {
        let mut app = settings_focus_fixture();
        let card = app.workspace.focused().unwrap();
        app.palette.move_pane = Some(card);
        let first = crate::model::ChannelId::new();
        let exact = crate::model::ChannelId::new();
        let entry = |label: &str, channel| {
            (
                format!("Move pane to channel: {label}"),
                String::new().into(),
                Message::MovePaneToChannel { card, channel },
            )
        };
        app.palette.query = Some("refactor".into());
        let entries = app.filter_palette_entries(vec![
            entry("alpha-wt-refactor-ui", first),
            entry("refactor", exact),
        ]);
        assert_eq!(entries.len(), 2);
        assert!(
            matches!(entries[0].2, Message::MovePaneToChannel { card: id, channel }
            if id == card && channel == exact)
        );
        app.palette.query = Some("#release".into());
        let entries =
            app.filter_palette_entries(vec![entry("#release", exact), entry("release", first)]);
        assert_eq!(entries.len(), 1);
        assert!(
            matches!(entries[0].2, Message::MovePaneToChannel { card: id, channel }
            if id == card && channel == exact)
        );
        assert_eq!(
            palette_mode_query("#release", false),
            (Some('#'), "release")
        );
        assert_eq!(palette_mode_query("#release", true), (None, "#release"));
        app.palette.move_pane = None;
        app.palette.query = Some(">move".into());
        let entries = app.filter_palette_entries(vec![entry("refactor", exact)]);
        assert_eq!(
            entries.len(),
            1,
            "normal command search must retain the move verb"
        );
        assert!(
            matches!(entries[0].2, Message::MovePaneToChannel { card: id, channel }
            if id == card && channel == exact)
        );
    }

    #[test]
    fn palette_pane_labels_preserve_channel_title_precedence_across_live_renames() {
        let (mut app, primary, path) = inactive_palette_pane(true);
        let provider = crate::agent::Provider::Omp;
        let session = crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider,
                recipe: crate::model::LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: Vec::new(),
                    working_directory: path.clone(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let mut secondary = app.card_state(primary).unwrap().clone();
        secondary.id = CardId::new();
        secondary.title = provider.chat_title().into();
        secondary.kind = CardKind::Chat(session.clone());
        let utility = app.workspace.focused().unwrap();
        let durable = Arc::make_mut(&mut app.durable);
        let card = durable
            .cards
            .iter_mut()
            .find(|card| card.id == primary)
            .unwrap();
        card.title = "Provider suggestion".into();
        card.kind = CardKind::Chat(session);
        durable.cards.push(secondary.clone());
        // The empty first channel owns the place label; the first nonempty
        // channel supplies the primary manual title and the secondary default.
        durable.channels[0].title.clear();
        durable.channels[0].cards.push(secondary.id);
        let mut named = durable.channels[0].clone();
        named.id = crate::model::ChannelId::new();
        named.title = "Investigation".into();
        named.title_source = crate::model::ChannelTitleSource::Manual;
        named.cards = vec![utility, primary, secondary.id];
        durable.channels.push(named.clone());
        named.id = crate::model::ChannelId::new();
        named.title = "Later membership".into();
        durable.channels.push(named);
        app.worktree_owners.insert(primary, "/ignored-owner".into());
        let labels = |app: &Cagents| {
            app.palette_pane_entries(false)
                .into_iter()
                .filter_map(|(label, _, message)| match message {
                    Message::Palette(Action::FocusPane(id))
                        if id == primary || id == secondary.id =>
                    {
                        Some((id, label))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(&app),
            vec![
                (
                    primary,
                    "Focus pane: Investigation ·  · Held workspace".into()
                ),
                (
                    secondary.id,
                    "Focus pane: Investigation ·  · Held workspace".into(),
                ),
            ]
        );
        Arc::make_mut(&mut app.durable).channels[1].title = "Renamed".into();
        app.chrome_ui
            .user_titles
            .insert(secondary.id, "Local title".into());
        assert_eq!(
            labels(&app),
            vec![
                (primary, "Focus pane: Renamed ·  · Held workspace".into()),
                (
                    secondary.id,
                    "Focus pane: Local title ·  · Held workspace".into(),
                ),
            ]
        );
    }

    fn palette_pointer_step(
        app: &Cagents,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        target: &EntryIdentity,
        event: iced::mouse::Event,
        point: Option<iced::Point>,
    ) -> (iced::Point, Vec<Message>) {
        use iced::advanced::{Layout, Shell, clipboard, layout, widget::Operation};
        use iced::{Event, Rectangle, Size, mouse};
        struct Bounds {
            id: widget::Id,
            found: Option<Rectangle>,
        }
        impl Operation for Bounds {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: Rectangle,
                _state: &mut dyn iced::advanced::widget::operation::Focusable,
            ) {
                if id == Some(&self.id) {
                    self.found = Some(bounds);
                }
            }
        }
        let mut element = app.palette_surface().unwrap();
        tree.diff(element.as_widget_mut());
        let viewport = Rectangle::with_size(Size::new(1000.0, 1600.0));
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut bounds = Bounds {
            id: target.widget_id(),
            found: None,
        };
        element
            .as_widget_mut()
            .operate(tree, Layout::new(&node), renderer, &mut bounds);
        let bounds = bounds
            .found
            .expect("actual production row is a native focusable button");
        assert!((bounds.height - ROW_HEIGHT).abs() < 0.5);
        let point = point.unwrap_or_else(|| bounds.center());
        assert!(
            bounds.contains(point),
            "held pointer must remain at the same row position"
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        (point, messages)
    }

    #[test]
    fn palette_row_accessibility_keeps_actionable_full_labels_after_target_reset() {
        use iced::advanced::{Layout, layout, widget::Tree};
        use iced::{Size, mouse};
        use iced_accessibility::accesskit::{Action as A11yAction, Role};
        fn accessible(
            app: &Cagents,
            tree: &mut Tree,
            renderer: &cosmic::Renderer,
        ) -> iced_accessibility::A11yTree {
            let mut element = app.palette_surface().unwrap();
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                renderer,
                &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
            );
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable)
        }
        fn assert_button(tree: &iced_accessibility::A11yTree, card: CardId, label: &str) {
            let expected: iced_accessibility::A11yId = EntryIdentity::Pane(card).widget_id().into();
            let node = tree
                .root()
                .iter()
                .chain(tree.children())
                .find(|node| iced_accessibility::IdEq::eq(node.id(), &expected))
                .expect("actual result button remains accessible");
            assert_eq!(node.node().role(), Role::ListBoxOption);
            assert!(node.node().supports_action(A11yAction::Click));
            assert!(node.node().supports_action(A11yAction::Focus));
            assert!(
                node.node()
                    .label()
                    .is_some_and(|actual| actual.contains(label))
            );
        }
        let (mut app, original, path) = inactive_palette_pane(false);
        app.card_state_mut(original).unwrap().title =
            "Archive held agent with a complete accessible name".into();
        let mut other = app.card_state(original).unwrap().clone();
        other.id = CardId::new();
        other.title = "Unrelated archive held agent".into();
        let replacement = other.id;
        app.worktree_owners.insert(replacement, path.clone());
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(replacement, path);
        Arc::make_mut(&mut app.durable).cards.push(other);
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query("@held".into())));
        assert!(
            matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == original)
        );
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
        let before = accessible(&app, &mut tree, &renderer);
        assert_button(
            &before,
            original,
            "Archive held agent with a complete accessible name",
        );
        assert_button(&before, replacement, "Unrelated archive held agent");
        app.card_state_mut(replacement).unwrap().title = "Held new agent".into();
        // As the projection after the rename rebuilds them.
        app.refresh_palette();
        assert_eq!(app.palette_entries().len(), 2);
        assert!(
            matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == replacement)
        );
        let after = accessible(&app, &mut tree, &renderer);
        assert_button(
            &after,
            original,
            "Archive held agent with a complete accessible name",
        );
        assert_button(&after, replacement, "Held new agent");
    }

    #[test]
    fn native_palette_press_cannot_transfer_to_another_target_at_the_same_row() {
        use iced::advanced::widget::Tree;
        use iced::mouse::{Button, Event};
        let (mut app, original, path) = inactive_palette_pane(false);
        app.card_state_mut(original).unwrap().title = "Archive held agent".into();
        let mut other = app.card_state(original).unwrap().clone();
        other.id = CardId::new();
        other.title = "Unrelated archive held agent".into();
        let replacement = other.id;
        app.worktree_owners.insert(replacement, path.clone());
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(replacement, path);
        Arc::make_mut(&mut app.durable).cards.push(other);
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query("@held".into())));
        assert!(
            matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == original)
        );
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
        let (point, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Pane(original),
            Event::ButtonPressed(Button::Left),
            None,
        );
        assert!(messages.is_empty());
        app.card_state_mut(replacement).unwrap().title = "Held new agent".into();
        // As the projection after the rename rebuilds them.
        app.refresh_palette();
        assert_eq!(
            app.palette_entries().len(),
            2,
            "equal child count must exercise positional reuse"
        );
        assert!(
            matches!(app.palette_entries()[0].2, Message::Palette(Action::FocusPane(id)) if id == replacement)
        );
        let (_, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Pane(replacement),
            Event::ButtonReleased(Button::Left),
            Some(point),
        );
        assert!(
            messages.is_empty(),
            "old press must not activate the rebuilt replacement callback"
        );
        let (_, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Pane(replacement),
            Event::ButtonPressed(Button::Left),
            Some(point),
        );
        assert!(messages.is_empty());
        let (_, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Pane(replacement),
            Event::ButtonReleased(Button::Left),
            Some(point),
        );
        assert!(
            matches!(messages.as_slice(), [Message::Palette(Action::Run(MessageBox(message)))]
            if matches!(message.as_ref(), Message::Palette(Action::FocusPane(id)) if *id == replacement))
        );
    }

    #[test]
    fn native_palette_press_survives_status_refresh_of_the_same_target() {
        use iced::advanced::widget::Tree;
        use iced::mouse::{Button, Event};
        let (mut app, target, _) = inactive_palette_pane(false);
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query("@held".into())));
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
        let (point, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Pane(target),
            Event::ButtonPressed(Button::Left),
            None,
        );
        assert!(messages.is_empty());
        app.sidebar_state.observe_agent_update(
            target,
            ProjectId::new(),
            crate::model::WorktreeId::new(),
        );
        assert_eq!(app.palette_entries()[0].1, "• Unread");
        // The row already built reads the new status when it draws, without
        // a projection building the entries again.
        let shown = app
            .palette
            .results()
            .find(|entry| entry.identity == Some(EntryIdentity::Pane(target)))
            .map(|entry| app.palette_detail(&entry.detail));
        assert_eq!(shown, Some("• Unread"));
        let (_, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Pane(target),
            Event::ButtonReleased(Button::Left),
            Some(point),
        );
        assert!(
            matches!(messages.as_slice(), [Message::Palette(Action::Run(MessageBox(message)))]
            if matches!(message.as_ref(), Message::Palette(Action::FocusPane(id)) if *id == target))
        );
    }

    #[test]
    fn keyboard_selection_keeps_its_pane_when_live_results_rank_ahead() {
        let (mut app, target, path) = inactive_palette_pane(false);
        app.card_state_mut(target).unwrap().title = "Archive held agent".into();
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query("@held".into())));
        assert_eq!(app.palette.selected, Some(EntryIdentity::Pane(target)));
        let mut fresh = app.card_state(target).unwrap().clone();
        fresh.id = CardId::new();
        fresh.title = "Held new agent".into();
        let fresh_id = fresh.id;
        app.worktree_owners.insert(fresh_id, path.clone());
        let durable = Arc::make_mut(&mut app.durable);
        durable.card_scopes.insert(fresh_id, path.clone());
        durable.cards.push(fresh);
        let entries = app.palette_entries();
        assert!(matches!(entries[0].2, Message::Palette(Action::FocusPane(id)) if id == fresh_id));
        // As the projection after the workspace changed builds them.
        app.refresh_palette();
        assert_eq!(app.selected_palette_index(), Some(1));
        drop(app.update(Message::Palette(Action::Submit)));
        assert_eq!(app.active_workspace.as_ref(), Some(&path));
        assert_eq!(app.workspace.focused(), Some(target));
        assert_eq!(app.settings.palette_recents[0], format!("pane:{target}"));
    }

    #[test]
    fn keyboard_selection_refuses_a_removed_pane_and_a_replaced_workspace_path() {
        for workspace_path_changed in [false, true] {
            let (mut app, target, _) = inactive_palette_pane(false);
            drop(app.update_palette(Action::Open));
            drop(app.update_palette(Action::Query(if workspace_path_changed {
                "#heldworkspace".into()
            } else {
                "@held".into()
            })));
            assert!(app.palette.selected.is_some());
            let before = (
                app.active_workspace.clone(),
                app.workspace.focused(),
                app.settings.palette_recents.clone(),
            );
            if workspace_path_changed {
                app.sidebar_model.projects.last_mut().unwrap().repository =
                    PathBuf::from("/replacement-held-workspace");
            } else {
                let mut fresh = app.card_state(target).unwrap().clone();
                fresh.id = CardId::new();
                Arc::make_mut(&mut app.durable)
                    .cards
                    .retain(|card| card.id != target);
                Arc::make_mut(&mut app.durable).cards.push(fresh);
            }
            assert!(
                !app.palette_entries().is_empty(),
                "another live row must not inherit selection"
            );
            drop(app.update(Message::Palette(Action::Submit)));
            assert_eq!(
                (
                    app.active_workspace.clone(),
                    app.workspace.focused(),
                    app.settings.palette_recents.clone()
                ),
                before
            );
            assert!(app.palette.is_open());
            assert_eq!(
                app.palette_refusal(),
                Some("That palette result is no longer available. Choose another result.")
            );
        }
    }

    #[test]
    fn a_queued_palette_workspace_result_refuses_a_retargeted_channel() {
        for keyboard in [false, true] {
            let (mut app, _, ids) = super::super::sidebar_selection_ui::tests::fixture();
            let choice = Message::Palette(Action::Query("#Channel 0".into()));
            drop(app.update(choice.clone()));
            let run = |app: &Cagents| {
                let entry = app.palette.results().find(|entry| {
                    matches!(&entry.message, Message::Sidebar(SidebarAction::ActivateRow(activation))
                        if activation.row() == SelectionRow::Channel(ids[0]))
                }).expect("the channel is a palette result");
                Message::Palette(Action::Run(MessageBox(Box::new(entry.message.clone()))))
            };
            let activate = |app: &Cagents| -> Message {
                if keyboard {
                    Message::Palette(Action::Submit)
                } else {
                    run(app)
                }
            };
            let held = activate(&app);
            let before = app.settings.palette_recents.clone();
            Arc::make_mut(&mut app.durable).channels[0].checkout =
                Some("/selection-project/new-checkout".into());
            app.refresh_sidebar_channels();
            app.refresh_palette();

            drop(app.update(held));

            assert_eq!(app.durable.active_channel, Some(ids[2]));
            assert_eq!(app.settings.palette_recents, before);
            assert!(app.palette.is_open());
            assert_eq!(
                app.palette_refusal(),
                Some("That palette result is no longer available. Choose another result.")
            );

            // A new selection can still open the workspace shown now.
            drop(app.update(choice));
            let current = activate(&app);
            drop(app.update(current));
            assert_eq!(app.durable.active_channel, Some(ids[0]));
            assert_eq!(
                app.settings.palette_recents.first(),
                Some(&format!("channel:{}", ids[0]))
            );
        }
    }

    #[test]
    fn palette_pane_navigation_preserves_scope_when_original_protection_is_refused() {
        for blocked in [true, false] {
            let destination = tempfile::tempdir().unwrap();
            let runtime = tempfile::tempdir().unwrap();
            let path = destination.path().canonicalize().unwrap();
            let (mut app, target, _) = inactive_palette_pane(false);
            app.sidebar_model.projects.last_mut().unwrap().repository = path.clone();
            app.worktree_owners.insert(target, path.clone());
            Arc::make_mut(&mut app.durable)
                .card_scopes
                .insert(target, path.clone());
            app.worktree_protections
                .use_fixture_runtime(runtime.path().into());
            let exclusive = blocked.then(|| {
                crate::worktree_cleanup::fixture_protection(runtime.path(), &path, true).unwrap()
            });
            let before = (
                app.active_workspace.clone(),
                app.durable.active_channel,
                app.workspace.order().collect::<Vec<_>>(),
                app.workspace.focused(),
            );
            drop(app.update(Message::Palette(Action::FocusPane(target))));
            if blocked {
                assert_eq!(
                    (
                        app.active_workspace.clone(),
                        app.durable.active_channel,
                        app.workspace.order().collect::<Vec<_>>(),
                        app.workspace.focused()
                    ),
                    before
                );
                assert!(
                    app.notices
                        .recent()
                        .any(|entry| entry.notice.message.contains("Cannot open this worktree"))
                );
            } else {
                assert_eq!(app.active_workspace.as_ref(), Some(&path));
                assert_eq!(app.workspace.focused(), Some(target));
                assert!(
                    crate::worktree_cleanup::fixture_protection(runtime.path(), &path, true)
                        .is_err(),
                    "the admitted destination keeps its actual shared protection"
                );
            }
            drop(exclusive);
        }
    }

    fn diagnostic_palette_fixture() -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        // Diagnostics are already-delivered fixture metadata. No server is
        // configured and every returned Task is dropped.
        app.settings.language_servers.clear();
        app.lsp = LspManager::new(Vec::new());
        let card = app.workspace.focused().unwrap();
        let (mut runtime, _) = repository_widget::RepositoryRuntime::open_fixture(
            card,
            "notes.txt",
            "first\nsecond\nthird\n",
        );
        runtime.set_editor_diagnostics(
            [1, 2]
                .into_iter()
                .map(|line| {
                    crate::lsp::LspDiagnostic::new(
                        crate::lsp::LspRange::new(
                            crate::lsp::LspPosition::new(line, 0),
                            crate::lsp::LspPosition::new(line, 3),
                        ),
                        crate::lsp::LspSeverity::Warning,
                        "Fixture diagnostic".into(),
                        None,
                        None,
                    )
                })
                .collect(),
        );
        assert!(runtime.move_cursor_to(crate::lsp::LspPosition::new(0, 0)));
        app.card_state_mut(card).unwrap().kind = CardKind::Repository(runtime.descriptor.clone());
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        (app, card)
    }

    fn diagnostic_cursor(app: &Cagents, card: CardId) -> Option<crate::lsp::LspPosition> {
        crate::app::tests::repository_runtime(app, card).cursor_position()
    }

    fn click_diagnostic_palette_row(app: &Cagents, card: CardId, forward: bool) -> Message {
        use iced::advanced::widget::Tree;
        use iced::mouse::{Button, Event};
        let renderer = crate::app::tests::headless_renderer();
        let identity = EntryIdentity::Diagnostic(card, forward);
        let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
        let (point, messages) = palette_pointer_step(
            app,
            &mut tree,
            &renderer,
            &identity,
            Event::ButtonPressed(Button::Left),
            None,
        );
        assert!(messages.is_empty());
        let (_, mut messages) = palette_pointer_step(
            app,
            &mut tree,
            &renderer,
            &identity,
            Event::ButtonReleased(Button::Left),
            Some(point),
        );
        assert!(matches!(messages.as_slice(),
            [Message::Palette(Action::Run(MessageBox(message)))]
            if matches!(message.as_ref(), Message::Repository(RepositoryAction::Language {
                card: actual,
                action: repository_widget::EditorLspAction::Diagnostic(direction),
            }) if *actual == card && *direction == forward)));
        messages.pop().unwrap()
    }

    #[test]
    fn diagnostic_palette_rows_mount_and_pointer_and_submit_navigate_the_exact_editor_direction() {
        let (mut app, card) = diagnostic_palette_fixture();
        for (query, forward, line) in [
            ("Next diagnostic", true, 1),
            ("Previous diagnostic", false, 2),
        ] {
            drop(app.update_palette(Action::Open));
            drop(app.update_palette(Action::Query(format!(">{query}"))));
            assert_eq!(
                app.palette.selected,
                Some(EntryIdentity::Diagnostic(card, forward))
            );
            let message = click_diagnostic_palette_row(&app, card, forward);
            drop(app.update(message));
            assert!(!app.palette.is_open());
            assert_eq!(
                diagnostic_cursor(&app, card),
                Some(crate::lsp::LspPosition::new(line, 0))
            );
        }
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query(">Next diagnostic".into())));
        drop(app.update(Message::Palette(Action::Submit)));
        assert!(!app.palette.is_open());
        assert_eq!(
            diagnostic_cursor(&app, card),
            Some(crate::lsp::LspPosition::new(1, 0))
        );
    }

    #[test]
    fn work_board_entry_remains_an_actionable_typed_palette_row() {
        use iced::advanced::widget::Tree;
        use iced::mouse::{Button, Event};
        let mut app = settings_focus_fixture();
        drop(app.update_palette(Action::Open));
        drop(app.update_palette(Action::Query(">work board".into())));
        let entries = app.palette_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "Open Work board");
        assert!(EntryIdentity::Workboard.matches(&entries[0].2));
        assert_eq!(app.palette.selected, Some(EntryIdentity::Workboard));
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(app.palette_surface().unwrap().as_widget());
        let (point, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Workboard,
            Event::ButtonPressed(Button::Left),
            None,
        );
        assert!(messages.is_empty());
        let (_, messages) = palette_pointer_step(
            &app,
            &mut tree,
            &renderer,
            &EntryIdentity::Workboard,
            Event::ButtonReleased(Button::Left),
            Some(point),
        );
        assert!(matches!(messages.as_slice(),
            [Message::Palette(Action::Run(MessageBox(message)))]
            if matches!(message.as_ref(), Message::Sidebar(SidebarAction::OpenWork))));
        drop(app.update(messages.into_iter().next().unwrap()));
        assert!(!app.palette.is_open());
        assert_eq!(
            app.settings.palette_recents.first().map(String::as_str),
            Some("command:open_work"),
        );
        drop(app.update_palette(Action::Open));
        let entries = app.palette_entries();
        assert!(EntryIdentity::Workboard.matches(&entries[0].2));
        assert_eq!(app.palette.selected, Some(EntryIdentity::Workboard));
    }

    #[test]
    fn opening_and_closing_palette_builds_candidates_once_without_full_projection() {
        super::super::projection_oracle::disable_settling();
        let mut app = settings_focus_fixture();
        drop(app.project_workspace(false));

        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        drop(app.update(Message::Palette(Action::OpenCommands)));
        assert_eq!(
            CANDIDATE_BUILDS.with(|builds| builds.get()),
            1,
            "OpenCommands builds palette candidates exactly once"
        );
        assert_eq!(app.palette.query.as_deref(), Some("/"));

        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        for query in ["", "a", "open", ""] {
            drop(app.update(Message::Palette(Action::Query(query.into()))));
        }
        assert_eq!(
            CANDIDATE_BUILDS.with(|builds| builds.get()),
            0,
            "deleting '/' or typing queries reuses cached palette entries"
        );

        drop(app.update(Message::Palette(Action::Dismiss)));
        assert!(!app.palette.is_open());
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);

        drop(app.update(Message::Palette(Action::Open)));
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);

        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        let escape = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::NONE,
            text: None,
            repeat: false,
        };
        drop(app.update(Message::KeyEvent {
            event: escape,
            captured: false,
        }));
        assert!(!app.palette.is_open());
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);

        // RunCommand shortcuts also build candidates once without full projection.
        drop(app.update(Message::RunCommand(Command::CommandPalette)));
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);
        drop(app.update(Message::Palette(Action::Close)));
        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        drop(app.update(Message::RunCommand(Command::RunSavedCommand)));
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);
        assert_eq!(app.palette.query.as_deref(), Some("/"));
    }

    #[test]
    fn recent_ranks_match_entry_key_for_every_entry_kind() {
        let card = CardId::new();
        let project = ProjectId::new();
        let repository = RepositoryId::new();
        let worktree = crate::model::WorktreeId::new();
        let channel = crate::model::ChannelId::new();
        let saved = uuid::Uuid::new_v4();
        let mut sidebar_project = SidebarProject::new(
            project,
            repository,
            "Repo".into(),
            PathBuf::from("/tmp/recent-ranks-repo"),
            Vec::new(),
            Vec::new(),
        );
        sidebar_project.kind = ProjectKind::Folder;
        let sidebar_worktree = SidebarWorktree::new(
            worktree,
            PathBuf::from("/tmp/recent-ranks-repo"),
            Some("main".into()),
            true,
            false,
            None,
            None,
            None,
        );
        let sidebar_channel =
            SidebarChannel::new(channel, "Main".into(), false, None, false, 0, false, 1);
        let messages = vec![
            Message::RunCommand(Command::NewTerminal),
            Message::RunCommand(Command::OpenSettings),
            Message::Palette(Action::FocusPane(card)),
            Message::Slots(slots::Action::Choose {
                pick: slots::Pick::Add,
                card,
            }),
            Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
                Current::Project(&sidebar_project),
            ))),
            Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
                Current::Worktree(&sidebar_project, &sidebar_worktree),
            ))),
            Message::Sidebar(SidebarAction::ActivateRow(Activation::open(
                Current::Channel(&sidebar_project, &sidebar_channel),
            ))),
            Message::ResumeConversation(resume_ui::Action::Open),
            Message::Sidebar(SidebarAction::OpenWork),
            Message::Palette(Action::SavedCommand(command_run::Action::Choose(saved))),
            Message::Palette(Action::SavedCommand(command_run::Action::New)),
            Message::Palette(Action::SavedCommand(command_run::Action::Manage)),
        ];
        let recents: Vec<String> = messages.iter().filter_map(entry_key).collect();
        let ranks = RecentRanks::from_recents(&recents);
        for message in &messages {
            let key = entry_key(message).expect("every message has an entry key");
            let expected = recents.iter().position(|recent| recent == &key).unwrap();
            assert_eq!(
                ranks.rank(message),
                expected,
                "RecentRanks must match entry_key for {key}"
            );
        }
        let uppercase = format!("pane:{}", card.to_string().to_uppercase());
        assert_eq!(RecentKey::parse(&uppercase), None);
        let simple = format!("pane:{}", card.as_uuid().simple());
        assert_eq!(RecentKey::parse(&simple), None);
        // Unknown or duplicate entries preserve first-occurrence indices.
        let mut with_noise = vec!["unknown:entry".to_owned(), "pane:not-a-uuid".to_owned()];
        with_noise.extend(recents.iter().cloned());
        with_noise.push(recents[0].clone());
        let noisy_ranks = RecentRanks::from_recents(&with_noise);
        for message in &messages {
            let key = entry_key(message).unwrap();
            let expected = with_noise.iter().position(|recent| recent == &key).unwrap();
            assert_eq!(noisy_ranks.rank(message), expected);
        }
    }

    #[test]
    fn pane_move_labeled_destinations_matches_per_channel_labels() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().expect("focused pane");
        let card_kind = app
            .card_state(card)
            .expect("focused card state")
            .kind
            .clone();
        let repo_a = PathBuf::from("/tmp/palette-move-a");
        let repo_b = PathBuf::from("/tmp/palette-move-b");
        let ch_source = crate::model::ChannelId::new();
        let ch_dup_1 = crate::model::ChannelId::new();
        let ch_dup_2 = crate::model::ChannelId::new();
        let ch_empty = crate::model::ChannelId::new();
        let ch_other_1 = crate::model::ChannelId::new();
        let ch_other_2 = crate::model::ChannelId::new();
        app.workspace_model
            .projects
            .push(crate::workspace_model::ModelProject {
                name: "Project A".into(),
                repository: repo_a.clone(),
                kind: ProjectKind::Git,
                ordinal: 1,
            });
        app.workspace_model
            .projects
            .push(crate::workspace_model::ModelProject {
                name: "Project B".into(),
                repository: repo_b.clone(),
                kind: ProjectKind::Git,
                ordinal: 2,
            });
        for (id, repository, title, ordinal) in [
            (ch_source, &repo_a, "Source", 1),
            (ch_dup_1, &repo_a, "Shared", 2),
            (ch_dup_2, &repo_a, "Shared", 3),
            (ch_empty, &repo_a, "", 4),
            (ch_other_1, &repo_b, "Feature", 1),
            (ch_other_2, &repo_b, "Feature", 2),
        ] {
            app.workspace_model
                .channels
                .push(crate::workspace_model::ModelChannel {
                    id,
                    repository: repository.clone(),
                    title: title.into(),
                    ordinal,
                    checkout: None,
                    internal: false,
                    title_source: crate::model::ChannelTitleSource::default(),
                    agent_title: None,
                });
        }
        app.workspace_model
            .views
            .push(crate::workspace_model::views::View {
                scope: crate::workspace_model::views::Scope::Channel(ch_source),
                revision: 1,
                panes: vec![crate::workspace_model::views::Pane {
                    id: card,
                    title: "Shell".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: card_kind,
                    scope: Some(repo_a.clone()),
                }],
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            });

        let shown_in = app.pane_move_shown_in(card);
        for elsewhere in [false, true] {
            let expected: Vec<_> = app
                .pane_move_destinations(card)
                .into_iter()
                .filter(|channel| !elsewhere || Some(channel.repository.as_path()) != shown_in)
                .map(|channel| {
                    (
                        channel.id,
                        app.pane_move_destination_label(card, channel).into_owned(),
                    )
                })
                .collect();
            let actual: Vec<_> = app
                .pane_move_labeled_destinations(card, elsewhere)
                .into_iter()
                .map(|(channel, label)| (channel.id, label.into_owned()))
                .collect();
            assert_eq!(actual, expected, "elsewhere={elsewhere}");
            assert!(!actual.is_empty());
        }
    }

    #[test]
    fn deleting_slash_on_large_workspace_virtualizes_results_without_rebuilding_candidates() {
        super::super::projection_oracle::disable_settling();
        let mut app = settings_focus_fixture();
        let project_id = ProjectId::new();
        let mut project = SidebarProject::new(
            project_id,
            RepositoryId::new(),
            "LargeRepo".into(),
            PathBuf::from("/tmp/palette-large-repo"),
            Vec::new(),
            Vec::new(),
        );
        for index in 0..600 {
            project.worktrees.push(SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                PathBuf::from(format!("/tmp/palette-large-repo/.worktrees/wt-{index:04}")),
                Some(format!("branch-{index:04}")),
                false,
                false,
                None,
                None,
                None,
            ));
        }
        app.sidebar_model.projects.push(project);
        drop(app.project_workspace(false));

        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        drop(app.update(Message::Palette(Action::OpenCommands)));
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 1);
        let slash_count = app.palette.matches.len();
        assert!(
            slash_count < 20,
            "expected few '/' commands, got {slash_count}"
        );

        CANDIDATE_BUILDS.with(|builds| builds.set(0));
        drop(app.update(Message::Palette(Action::Query(String::new()))));
        assert_eq!(CANDIDATE_BUILDS.with(|builds| builds.get()), 0);
        assert!(
            app.palette.matches.len() >= 600,
            "expected >= 600 matches on empty query, got {}",
            app.palette.matches.len()
        );

        let built = ROWS.built(0.0, RESULTS_HEIGHT, app.palette.matches.len());
        assert!(
            built.len() <= 24,
            "virtualized palette should build a bounded window of rows, built {}",
            built.len()
        );
        let mut surface = app.palette_surface().expect("open palette surface");
        let renderer = super::super::tests::headless_renderer();
        use iced::{Size, advanced::widget::Tree};
        let mut tree = Tree::new(surface.as_widget());
        let _layout = surface.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &iced::advanced::layout::Limits::new(Size::ZERO, Size::new(PALETTE_WIDTH, 600.0)),
        );
        let mut buttons = 0usize;
        fn count_row_widgets(tree: &Tree, buttons: &mut usize) {
            if tree.tag == iced::advanced::widget::tree::Tag::of::<EntryIdentity>() {
                *buttons += 1;
            }
            for child in &tree.children {
                count_row_widgets(child, buttons);
            }
        }
        count_row_widgets(&tree, &mut buttons);
        assert_eq!(
            buttons,
            built.len(),
            "only the virtualized viewport window of rows should mount"
        );
    }
}

#[cfg(test)]
mod settings_recorder_tests {
    use super::*;

    #[test]
    fn settings_palette_release_commits_recent_panes_before_modal_capture() {
        for release_key in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let first = app.durable.cards[0].clone();
            let mut second = first.clone();
            second.id = CardId::new();
            let mut third = first.clone();
            third.id = CardId::new();
            let ids = [first.id, second.id, third.id];
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards = vec![first, second, third].into();
            durable.focused = Some(ids[2]);
            app.workspace = Cagents::rebuild_workspace(&app.durable);
            app.tab_history = crate::tab_history::TabHistory::from_recent([ids[2], ids[1], ids[0]]);
            let press = |key: keyboard::Key, physical, modifiers| Message::KeyEvent {
                event: keyboard::Event::KeyPressed {
                    modified_key: key.clone(),
                    key,
                    physical_key: keyboard::key::Physical::Code(physical),
                    location: keyboard::Location::Standard,
                    modifiers,
                    text: None,
                    repeat: false,
                },
                captured: true,
            };
            let tab = || {
                press(
                    keyboard::Key::Named(keyboard::key::Named::Tab),
                    keyboard::key::Code::Tab,
                    keyboard::Modifiers::CTRL,
                )
            };
            drop(app.update(tab()));
            assert_eq!(app.workspace.focused(), Some(ids[1]));
            assert!(app.tab_history.cycle_order().is_some());
            drop(app.update(press(
                keyboard::Key::Character("p".into()),
                keyboard::key::Code::KeyP,
                keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            )));
            assert!(app.palette.is_open());
            let event = if release_key {
                keyboard::Event::KeyReleased {
                    key: keyboard::Key::Named(keyboard::key::Named::Control),
                    modified_key: keyboard::Key::Named(keyboard::key::Named::Control),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ControlLeft),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                }
            } else {
                keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty())
            };
            drop(app.update(Message::KeyEvent {
                event,
                captured: true,
            }));
            assert!(app.palette.is_open());
            assert!(app.tab_history.cycle_order().is_none());
            drop(app.update(press(
                keyboard::Key::Named(keyboard::key::Named::Escape),
                keyboard::key::Code::Escape,
                keyboard::Modifiers::empty(),
            )));
            assert!(!app.palette.is_open());
            drop(app.update(tab()));
            assert_eq!(app.workspace.focused(), Some(ids[2]));
        }
    }

    #[test]
    fn settings_capture_yields_to_a_current_form_dialog_and_resumes_after_escape() {
        let names = settings::ModifierNames::CURRENT;
        let recorded = format!("{}+{}+F8", names.control, names.alt);
        for filtering in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let field = SettingsField::ShortcutToggleProjects;
            drop(app.update_palette(if filtering {
                Action::FilterKey
            } else {
                Action::Record(field)
            }));
            let settings = app.settings.clone();
            let draft = app
                .settings_draft
                .shortcut_value(Command::ToggleProjects)
                .unwrap()
                .to_owned();
            app.device_ui.open = true;
            let event = keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::F8),
                modified_key: keyboard::Key::Named(keyboard::key::Named::F8),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::F8),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT,
                text: None,
                repeat: false,
            };
            drop(app.update(Message::KeyEvent {
                event: event.clone(),
                captured: false,
            }));
            assert!(app.device_ui.open);
            assert_eq!(app.palette.filtering_key, filtering);
            assert_eq!(app.palette.recording, (!filtering).then_some(field));
            assert!(app.palette.recording_error.is_none());
            assert_eq!(app.settings, settings);
            assert_eq!(
                app.settings_draft
                    .shortcut_value(Command::ToggleProjects)
                    .unwrap(),
                draft
            );
            assert!(app.settings_search.is_empty());
            drop(app.update(Message::KeyEvent {
                event: keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                },
                captured: false,
            }));
            assert!(!app.device_ui.open, "the visible form owns Escape");
            assert!(app.palette.is_open(), "covered capture was not cancelled");
            drop(app.update(Message::KeyEvent {
                event,
                captured: false,
            }));
            assert!(
                !app.palette.is_open(),
                "exposed capture accepts the fresh chord"
            );
            if filtering {
                assert_eq!(app.settings_search, recorded);
                assert_eq!(app.settings, settings);
            } else {
                assert!(
                    app.settings
                        .keyboard_shortcuts
                        .toggle_projects
                        .contains(&recorded)
                );
                assert!(app.settings_invalid.is_empty());
            }
        }
    }

    #[test]
    fn settings_recorder_and_key_filter_share_dispatch_character_normalization() {
        let event = |value: &str, physical, modifiers| keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(value.into()),
            modified_key: keyboard::Key::Character(value.into()),
            physical_key: keyboard::key::Physical::Code(physical),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        };
        let modifiers =
            keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT | keyboard::Modifiers::SHIFT;
        let names = settings::ModifierNames::CURRENT;
        let held = format!("{}+{}+{}", names.control, names.alt, names.shift);
        for (value, physical, key) in [
            ("л", keyboard::key::Code::KeyK, "K"),
            ("!", keyboard::key::Code::Digit1, "1"),
            (",", keyboard::key::Code::Comma, "Comma"),
            ("+", keyboard::key::Code::Equal, "Plus"),
        ] {
            let chord = format!("{held}+{key}");
            let chord = chord.as_str();
            let mut app = super::super::tests::context_inspector_test_app(false);
            let field = SettingsField::ShortcutToggleProjects;
            let pressed = event(value, physical, modifiers);
            let binding = settings::parse_shortcut(chord).unwrap();
            assert!(workspace_widget::shortcut_event_matches(binding, &pressed));
            drop(app.update_palette(Action::Record(field)));
            drop(
                app.palette_key_event(&pressed)
                    .expect("recorder owns the key")
                    .0,
            );
            assert!(app.palette.recording_error.is_none());
            assert!(
                app.settings
                    .keyboard_shortcuts
                    .toggle_projects
                    .iter()
                    .any(|chord| settings::parse_shortcut(chord).ok() == Some(binding))
            );
            drop(app.update_palette(Action::FilterKey));
            drop(
                app.palette_key_event(&pressed)
                    .expect("pressed-key filter owns the key")
                    .0,
            );
            assert_eq!(app.settings_search, chord);
            assert!(!app.palette.filtering_key);
        }
        let mut app = super::super::tests::context_inspector_test_app(false);
        let field = SettingsField::ShortcutToggleProjects;
        let before = app.settings.keyboard_shortcuts.clone();
        drop(app.update_palette(Action::Record(field)));
        let numpad = event("1", keyboard::key::Code::Numpad1, modifiers);
        drop(app.palette_key_event(&numpad));
        assert!(
            app.palette
                .recording_error
                .as_ref()
                .is_some_and(|reason| reason.contains("number row"))
        );
        assert_eq!(app.settings.keyboard_shortcuts, before);
        assert_eq!(app.palette.recording, Some(field));
        let interrupt = event("с", keyboard::key::Code::KeyC, keyboard::Modifiers::CTRL);
        drop(
            app.palette_key_event(&interrupt)
                .expect("recorder owns the key")
                .0,
        );
        assert!(
            app.palette
                .recording_error
                .as_ref()
                .is_some_and(|reason| reason.contains("interrupts"))
        );
        assert_eq!(app.settings.keyboard_shortcuts, before);
        assert_eq!(app.palette.recording, Some(field));
    }

    #[test]
    fn recorder_refuses_shell_controls_and_fixed_chords_before_editing_the_draft() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let field = SettingsField::ShortcutToggleProjects;
        let original = app
            .settings_draft
            .shortcut_value(Command::ToggleProjects)
            .unwrap()
            .to_owned();
        let primary = settings::ModifierNames::CURRENT.primary;
        for (chord, reason) in [
            ("Ctrl+C".to_owned(), "interrupts"),
            ("Ctrl+Tab".to_owned(), "Cycle recent panes"),
            (format!("{primary}+="), "Increase font size"),
        ] {
            drop(app.update_palette(Action::Record(field)));
            drop(app.record_shortcut(field, chord.clone()));
            assert!(
                app.palette
                    .recording_error
                    .as_ref()
                    .is_some_and(|error| error.contains(reason)),
                "{chord}"
            );
            assert_eq!(app.palette.recording, Some(field));
            assert_eq!(
                app.settings_draft
                    .shortcut_value(Command::ToggleProjects)
                    .unwrap(),
                original
            );
        }
    }

    #[test]
    fn cancelling_a_recording_cannot_reassign_its_conflict_from_key_filter_mode() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let original = app.settings.keyboard_shortcuts.clone();
        let field = SettingsField::ShortcutToggleProjects;
        let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
        drop(app.update_palette(Action::Record(field)));
        drop(app.record_shortcut(field, chord));
        assert!(app.palette.reassign.is_some());
        let escape = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        };
        drop(app.palette_key_event(&escape));
        assert!(app.palette.reassign.is_none());
        drop(app.update_palette(Action::FilterKey));
        assert!(app.palette.recording.is_none());
        assert!(app.palette.reassign.is_none());
        drop(app.update_palette(Action::Reassign));
        assert_eq!(app.settings.keyboard_shortcuts, original);
    }

    #[test]
    fn reassign_preserves_chord_drafts_still_waiting_for_autosave() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let field = SettingsField::ShortcutToggleProjects;
        let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
        drop(app.queue_setting_input(field, String::new()));
        drop(app.queue_setting_input(
            SettingsField::ShortcutCommandPalette,
            format!("{chord}, Ctrl+Alt+Shift+P"),
        ));
        drop(app.update_palette(Action::Record(field)));
        drop(app.record_shortcut(field, chord.clone()));
        drop(app.update_palette(Action::Reassign));
        assert_eq!(app.settings.keyboard_shortcuts.toggle_projects, [chord]);
        assert_eq!(
            app.settings.keyboard_shortcuts.command_palette,
            ["Ctrl+Alt+Shift+P"]
        );
        assert!(app.settings_pending.is_empty());
        assert!(app.settings_invalid.is_empty());
    }

    #[test]
    fn keyboard_reaches_and_activates_a_pending_reassign() {
        use iced::{
            Size,
            advanced::clipboard,
            mouse,
            runtime::user_interface::{Cache, UserInterface},
        };

        let mut app = super::super::tests::context_inspector_test_app(false);
        app.core.set_keyboard_nav(true);
        let field = SettingsField::ShortcutToggleProjects;
        let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
        drop(app.update(Message::Palette(Action::Record(field))));
        assert!(
            !app.core.keyboard_nav(),
            "the shell's own Tab traversal would move focus out of the recorder"
        );
        drop(app.record_shortcut(field, chord.clone()));
        assert!(app.palette.reassign.is_some());

        let press = |key: keyboard::key::Named, code, modifiers| keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        };
        let enter = press(
            keyboard::key::Named::Enter,
            keyboard::key::Code::Enter,
            keyboard::Modifiers::empty(),
        );
        let mut messages = Vec::new();
        for modifiers in [keyboard::Modifiers::empty(), keyboard::Modifiers::SHIFT] {
            let tab = press(
                keyboard::key::Named::Tab,
                keyboard::key::Code::Tab,
                modifiers,
            );
            let (task, _) = app.palette_key_event(&tab).expect("the recorder owns Tab");
            assert!(
                app.palette.reassign.is_some(),
                "Tab moves toward Reassign instead of being recorded"
            );
            assert_eq!(app.palette.recording, Some(field));

            // Nothing is focused until the Tab's own task runs on the
            // recorder; Enter then reaches Reassign only if that task put
            // focus there.
            messages.clear();
            let surface = app.palette_surface().expect("recording surface");
            let mut renderer = super::super::tests::headless_renderer();
            let mut ui = UserInterface::build(
                surface,
                Size::new(600.0, 300.0),
                Cache::default(),
                &mut renderer,
            );
            apply_widget_operations(task, &mut ui, &renderer);
            ui.update(
                &[iced::Event::Keyboard(enter.clone())],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(messages.as_slice(), [Message::Palette(Action::Reassign)]),
                "Tab with {modifiers:?} then Enter requests the reassignment: {}",
                messages.len()
            );
        }
        assert!(app.palette_key_event(&enter).is_some());
        assert!(app.palette.reassign.is_some(), "Enter is not recorded");
        assert_eq!(app.palette.focus_return, Some(field));
        for message in messages {
            drop(app.update(message));
        }
        assert_eq!(
            app.palette.focus_return, None,
            "focus goes back to the row's Record button"
        );
        assert!(app.palette.recording.is_none());
        assert!(
            app.core.keyboard_nav(),
            "traversal returns once recording ends"
        );
        assert!(app.settings.keyboard_shortcuts.command_palette.is_empty());
        assert!(
            app.settings
                .keyboard_shortcuts
                .toggle_projects
                .contains(&chord)
        );
    }

    /// Runs the widget operations of `task`, as the runtime would, on `ui`.
    fn apply_widget_operations(
        task: Task<Message>,
        ui: &mut iced::runtime::user_interface::UserInterface<
            '_,
            Message,
            cosmic::Theme,
            cosmic::Renderer,
        >,
        renderer: &cosmic::Renderer,
    ) {
        use iced::{advanced::widget::operation::Outcome, futures::StreamExt};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut stream = iced::runtime::task::into_stream(task).expect("a focus task");
        while let Some(action) = runtime.block_on(stream.next()) {
            if let iced::runtime::Action::Widget(operation) = action {
                let mut next = Some(operation);
                while let Some(mut operation) = next.take() {
                    ui.operate(renderer, operation.as_mut());
                    if let Outcome::Chain(chained) = operation.finish() {
                        next = Some(chained);
                    }
                }
            }
        }
    }

    #[test]
    fn cancelling_a_focused_reassign_returns_focus_to_its_record_button() {
        use iced::{
            Size,
            advanced::clipboard,
            mouse,
            runtime::user_interface::{Cache, UserInterface},
        };

        let mut app = super::super::tests::context_inspector_test_app(false);
        let field = SettingsField::ShortcutToggleProjects;
        let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
        drop(app.update(Message::Palette(Action::Record(field))));
        drop(app.record_shortcut(field, chord));
        let key = |key: keyboard::key::Named, code| keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        };
        drop(app.palette_key_event(&key(keyboard::key::Named::Tab, keyboard::key::Code::Tab)));
        let (task, _) = app
            .palette_key_event(&key(
                keyboard::key::Named::Escape,
                keyboard::key::Code::Escape,
            ))
            .expect("the recorder owns Escape");
        assert!(app.palette.recording.is_none());

        // A list of Record buttons stands in for the settings page: only
        // the one for the cancelled row receives focus.
        let list: Element<'_, Message> = widget::column::with_children(
            [SettingsField::ShortcutCommandPalette, field]
                .into_iter()
                .map(|candidate| {
                    widget::button::text("Record")
                        .id(settings_ui::record_shortcut_button(candidate))
                        .on_press(Message::Palette(Action::Record(candidate)))
                        .into()
                })
                .collect::<Vec<_>>(),
        )
        .into();
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            list,
            Size::new(600.0, 300.0),
            Cache::default(),
            &mut renderer,
        );
        apply_widget_operations(task, &mut ui, &renderer);
        let mut messages = Vec::new();
        ui.update(
            &[iced::Event::Keyboard(key(
                keyboard::key::Named::Enter,
                keyboard::key::Code::Enter,
            ))],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Message::Palette(Action::Record(candidate))] if *candidate == field),
            "Enter activates the cancelled row's Record button"
        );
    }

    #[test]
    fn recorder_reassigns_a_conflicting_optional_chord_atomically() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let field = SettingsField::ShortcutToggleProjects;
        let chord = app.settings.keyboard_shortcuts.command_palette[0].clone();
        drop(app.update_palette(Action::Record(field)));
        drop(app.record_shortcut(field, chord.clone()));
        assert!(app.palette.reassign.is_some());
        drop(app.update_palette(Action::Reassign));
        assert!(app.palette.recording.is_none());
        assert!(app.settings.keyboard_shortcuts.command_palette.is_empty());
        assert!(
            app.settings
                .keyboard_shortcuts
                .toggle_projects
                .contains(&chord)
        );
        assert!(app.settings_invalid.is_empty());
        assert!(app.settings.clone().validate().is_ok());
    }
}
