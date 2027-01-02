use super::notice_row::Source;
use super::*;

/// A tab's status line and the mark it shows in place of the card's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TabStatus {
    pub(super) label: Cow<'static, str>,
    pub(super) mark: TabMark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TabMark {
    /// Work is under way.
    Spinner,
    /// The pane can't show what it holds.
    Warning,
    /// The card's own mark: the status is news, not trouble.
    Own,
}

/// The mark `status` puts in the place of a tab's own. A page can ask
/// something before it has loaded, and goes no further until it is answered,
/// so on a shrunk tab, which has room for one mark, what it asks comes before
/// a spinner.
fn status_mark(
    status: Option<&TabStatus>,
    marked: sidebar::AttentionSummary,
    compact: bool,
) -> Option<TabMark> {
    status
        .map(|status| status.mark)
        .filter(|mark| !(compact && marked.pages != 0 && *mark == TabMark::Spinner))
}

mod kept;
mod notice_visibility;

/// What a tab spends beside its title at its natural width: its frame,
/// leading provider/card icon, and optional trailing state mark. Hover
/// actions (`switch`, `×`) overlay the trailing end on pointer hover or
/// keyboard focus and take no resting room.
const TAB_CHROME_WIDTH: f32 = 144.0;

/// The room a page's title asks for, whatever it says: a page may change its
/// title every second, and the tabs share the width of the longest.
pub(super) const PAGE_TITLE_WIDTH: f32 = 180.0;

/// The id of the scrolling row of tabs in the title bar.
pub(super) fn tabs_id() -> widget::Id {
    widget::Id::new("workspace.tabs")
}

/// The id of the whole tab strip: the tabs and the new tab control pinned
/// after them.
pub(super) fn tab_strip_id() -> widget::Id {
    widget::Id::new("workspace.tab-strip")
}

/// Shape once when cached chrome changes, with the same font and size as the tab.
pub(super) fn measure_tab_title(title: &str) -> f32 {
    use iced::{
        Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };
    let paragraph = <cosmic::Renderer as text::Renderer>::Paragraph::with_text(text::Text {
        content: title,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(design::text_body()),
        line_height: text::LineHeight::Absolute(Pixels(design::line_body())),
        font: cosmic::font::default(),
        align_x: text::Alignment::Left,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::default(),
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_bounds().width
}

/// What an agent's chat is called, and what that was made of.
#[derive(Debug)]
pub(super) struct AgentChatTitle {
    pub(super) label: String,
    /// The title its pane keeps, which is its conversation's.
    pub(super) own: String,
    pub(super) title: String,
}

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) hovered_tab: Option<CardId>,
    /// Where `hovered_tab` sits in the strip, so the tab that takes its
    /// place under the pointer when it closes can be hovered in its stead.
    hovered_slot: Option<usize>,
    pub(super) closing_group: Vec<CardId>,
    pub(super) user_titles: crate::revision::Revisioned<HashMap<CardId, String>>,
    /// Panes whose name the registry has held while this window watched. A
    /// registry pane without a name then had it cleared, which this window
    /// takes, rather than never received it, which this window publishes
    /// again (#3032, #3085).
    pub(super) published_titles: HashSet<CardId>,
    /// Open, non-utility panes whose legacy `card.title == user_title` copy
    /// was cleared during the one-time `titles_separated` migration (#7854).
    /// Consumed when admitting or rebasing shared views so the cleared title
    /// is published once instead of overwritten back from the registry.
    pub(super) forgotten_titles: HashSet<CardId>,
    /// Names agents gave panes, as the registry holds them. A person's name
    /// in `user_titles` shows over one; the pane's own title shows without
    /// either. Never saved: the registry gives them back on every start.
    pub(super) agent_names: crate::revision::Revisioned<HashMap<CardId, String>>,
    /// Accepted spawn labels, read without loading a provider conversation.
    pub(super) agent_labels: HashMap<crate::model::AgentId, String>,
    /// Only the exact managed process is called by its spawn label.
    pub(super) agent_title_sources: HashMap<CardId, crate::agent_execution::HostedSession>,
    /// What each agent's chat is called with its conversation's own title, by
    /// [`crate::agent_execution::agent_title`].
    pub(super) agent_chat_titles: HashMap<CardId, AgentChatTitle>,
    pub(super) terminal_ordinals: HashMap<CardId, u32>,
    pub(super) terminal_next_ordinals: HashMap<PathBuf, u32>,
    /// Structural revision for which terminal numbers are assigned and pruned.
    pub(super) terminal_ordinals_revision: Option<u64>,
    /// What each terminal tab whose number could show is titled, from
    /// which `ambiguous_terminals` is found.
    pub(super) terminal_titles: HashMap<CardId, super::TerminalTabTitle>,
    /// Terminal tabs titled as another in their scope is, which alone show
    /// their number: on a tab whose title tells it apart, a number reads as
    /// a count ("4 fish") rather than which one it is.
    pub(super) ambiguous_terminals: HashSet<CardId>,
    /// The numbers that tell apart chats titled alike in one channel or
    /// checkout.
    pub(super) chat_names: super::same_names::SameNames<ChatPlace, CardId>,
    /// Tab visibility follows pane focus even when a creation path already
    /// updated durable focus before applying its viewport changes.
    pub(super) tabs_focus: Option<CardId>,
    rename: Option<(RenameTarget, String)>,
    pub(super) workspace_preview: Option<SidebarAction>,
    /// When the hold that opened the workspace switcher began, which names
    /// the hold to the messages and timers that belong to it.
    pub(super) workspace_preview_since: Option<Instant>,
    /// When the held switcher's panel came up: see
    /// [`workspace_switcher::SHOW_DELAY`].
    pub(super) workspace_switcher_shown: Option<Instant>,
    /// Where the switcher's list is scrolled, so following the selection
    /// moves it no further than the selection requires.
    pub(super) workspace_switcher_scroll: crate::interaction::ListScroll,
    pub(super) workspace_switcher_rows: Vec<workspace_switcher::Row>,
    /// The panes of the workspace the switcher highlights.
    pub(super) workspace_switcher_panes: workspace_switcher::Panes,
    /// The highlighted workspace, once the selection has rested on it long
    /// enough to bring its pane up for the preview.
    pub(super) workspace_switcher_rested: Option<WorkspaceDestination>,
    /// When the selection last moved, while a timer waits to see it rest.
    pub(super) workspace_switcher_moved: Option<Instant>,
    /// Where the pointer was first found over the switcher, until it is
    /// seen to move: see [`workspace_switcher::Pointer`].
    pub(super) workspace_switcher_pointer: workspace_switcher::Pointer,
    /// The switcher's row the pointer is over.
    pub(super) workspace_switcher_hovered: Option<usize>,
    /// The pane brought up to be shown live in the switcher, whose
    /// visibility is put back once the switcher no longer shows it.
    pub(super) workspace_switcher_preview: Option<CardId>,
    pub(super) projects_collapsed: bool,
    popup: Option<Popup>,
    /// The open popup opened by itself, such as the phone's for a pairing
    /// that arrived, and so never took the keyboard from wherever the
    /// reader is: their keys, Escape and Tab included, still go there.
    popup_opened_itself: bool,
    /// The pane the open popup was opened for, rather than from its control,
    /// where dismissing it returns the keyboard.
    opened_for: Option<CardId>,
    focus_index: usize,
    /// The shell's own Tab traversal, set aside while a popup owns Tab: the
    /// two would each move focus on one key press, and whichever landed last
    /// won.
    restore_keyboard_nav: Option<bool>,
    /// Last reported horizontal offset of the tab strip.
    ///
    /// The native scrollable only accepts absolute offsets, so revealing a tab
    /// without knowing where the strip already sits means every reveal snaps
    /// the tab to the viewport edge - including a reveal triggered by merely
    /// hovering an already-visible tab under focus-follows-mouse.
    tabs_offset: f32,
    /// How wide the header last laid the strip out, for revealing a tab and
    /// for holding the tabs' width under the pointer. The tabs themselves are
    /// sized as the strip is laid out, which this trails by a frame.
    tabs_strip_width: Option<f32>,
    /// The width the tabs shared when the pointer came over the strip, and
    /// which tabs shared it. A close or a retitle under the pointer keeps it,
    /// so the next tab's close control comes to rest where the pointer is,
    /// until the pointer leaves the strip.
    tabs_hold: crate::interaction::hover_hold::Hold<
        crate::interaction::hover_hold::HeldWidth<crate::model::CardId>,
    >,
    /// The notices control kept on screen, at this severity, for the frame
    /// after the last notice went: long enough to learn whether it held the
    /// keyboard, which would otherwise go nowhere with it.
    retiring_notice_control: Option<NoticeSeverity>,
    /// Which notices' details are shown whole.
    pub(super) notice_details: super::notice_details::State,
}

#[cfg(test)]
mod tests;

impl State {
    /// Finds the terminal tabs titled alike from `terminal_titles`, and
    /// whether that changed which tabs show their number.
    pub(super) fn find_ambiguous_terminals(&mut self) -> bool {
        let mut seen = HashMap::<(&Path, &str), CardId>::new();
        let mut ambiguous = HashSet::new();
        for (id, title) in &self.terminal_titles {
            if let Some(first) = seen.insert((title.scope.as_path(), title.key.as_str()), *id) {
                ambiguous.insert(first);
                ambiguous.insert(*id);
            }
        }
        let changed = ambiguous != self.ambiguous_terminals;
        self.ambiguous_terminals = ambiguous;
        changed
    }

    pub(super) fn with_user_titles(
        mut self,
        titles: HashMap<CardId, String>,
        published: HashSet<CardId>,
    ) -> Self {
        self.user_titles = titles.into();
        self.published_titles = published;
        self
    }
    pub(super) fn with_projects_collapsed(mut self, collapsed: bool) -> Self {
        self.projects_collapsed = collapsed;
        self
    }
    /// Whether a popup or a rename holds the keyboard. A popup that opened
    /// by itself doesn't.
    pub(super) fn is_open(&self) -> bool {
        (self.popup.is_some() && !self.popup_opened_itself) || self.rename.is_some()
    }

    /// Whether the open popup opened by itself and never took the keyboard.
    pub(super) fn popup_opened_itself(&self) -> bool {
        self.popup.is_some() && self.popup_opened_itself
    }

    /// The rename open now and its draft, if one is.
    #[cfg(target_os = "linux")]
    pub(super) fn rename_draft(&self) -> Option<&str> {
        self.rename.as_ref().map(|(_, draft)| draft.as_str())
    }

    /// The chrome popup open now, if one is.
    pub(super) fn open_popup(&self) -> Option<Popup> {
        self.popup
    }

    /// Whether a pane or channel is being renamed.
    pub(super) fn is_renaming(&self) -> bool {
        self.rename.is_some()
    }

    pub(super) fn close(&mut self) {
        self.popup = None;
        self.popup_opened_itself = false;
        self.opened_for = None;
    }

    /// Has `popup`, if it opened, return the keyboard to `card`, the pane it
    /// was opened for.
    pub(super) fn note_opened_for(&mut self, popup: Popup, card: CardId) {
        if self.popup == Some(popup) {
            self.opened_for = Some(card);
        }
    }

    /// Closes `popup` if it is the one open.
    pub(super) fn close_popup(&mut self, popup: Popup) {
        if self.popup == Some(popup) {
            self.close();
        }
    }

    /// Whether something other than pane `card` is being renamed: another
    /// pane or a channel. A click elsewhere does not end a rename.
    pub(super) fn renaming_other_than(&self, card: CardId) -> bool {
        self.rename
            .as_ref()
            .is_some_and(|(target, _)| *target != RenameTarget::Pane(card))
    }

    /// Drops a rename without applying it.
    pub(super) fn cancel_rename(&mut self) {
        self.rename = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Popup {
    NewTab,
    TitleBarOverflow,
    Notices,
    /// The waiting update's list of who it waits for.
    Update,
    /// The status bar's device chooser.
    Device,
    /// The status bar's phone pairing and connections.
    Phone,
    /// The status bar's accounts popup on some of the accounts, beside the
    /// control in the bar for them: their list, or the details of one.
    Accounts(super::account_ui::PopupScope),
}

impl Popup {
    /// The control that opens the popup, where Escape returns.
    pub(super) fn opener(self) -> widget::Id {
        widget::Id::new(match self {
            Self::NewTab => TOOLBAR_FOCUS_ID,
            Self::TitleBarOverflow => TITLEBAR_OVERFLOW_CONTROL_ID,
            Self::Notices => NOTICES_CONTROL_ID,
            Self::Update => super::update_ui::WAITING_CONTROL_ID,
            Self::Device => super::device_ui::MENU_CONTROL_ID,
            Self::Phone => super::phone_ui::CONTROL_ID,
            Self::Accounts(scope) => return scope.opener(),
        })
    }

    /// The container the popup's controls are in, for a popup whose Tab
    /// walks whatever it draws rather than a ring of named controls.
    pub(super) fn focus_scope(self) -> Option<widget::Id> {
        match self {
            Self::Notices | Self::Update => None,
            // The pointer moves the menu's keyboard row, so its keys step
            // from wherever the keyboard is rather than from a count of
            // their own.
            Self::NewTab => Some(widget::Id::new("chrome.new-tab.menu")),
            Self::TitleBarOverflow => Some(widget::Id::new("chrome.overflow.menu")),
            Self::Device => Some(widget::Id::new("device.menu.popover")),
            Self::Phone => Some(widget::Id::new("phone.popover")),
            Self::Accounts(_) => Some(widget::Id::new("account.popover")),
        }
    }

    /// Which side of its opener the popup opens on: above the status bar's
    /// controls, below the title bar's.
    pub(super) fn opens_above(self) -> bool {
        matches!(self, Self::Device | Self::Phone | Self::Accounts(_))
    }

    /// Whether the popup's body, or a list in it, scrolls in a
    /// [`crate::ui_controls::scrolling_popover`]'s frame.
    pub(super) fn scrolls(self) -> bool {
        matches!(
            self,
            Self::Notices | Self::Device | Self::Phone | Self::Accounts(_)
        )
    }

    /// Whether plain Up and Down arrows step through the popup's controls
    /// alongside Tab.
    fn steps_with_arrows(self) -> bool {
        matches!(
            self,
            Self::NewTab
                | Self::TitleBarOverflow
                | Self::Device
                | Self::Accounts(_)
                | Self::Phone
                | Self::Notices
        )
    }

    /// How the popup closes: see [`crate::ui_controls::Close`]. An account
    /// popover's Escape first withdraws a question it asks.
    pub(super) fn close(self) -> crate::ui_controls::Close<Message> {
        let dismiss: fn(widget::Id) -> Message = match self {
            Self::Accounts(_) => {
                |opener| Message::AccountUi(super::account_ui::Action::Escape(opener))
            }
            _ => |opener| Message::ChromeUi(Action::Dismiss(opener)),
        };
        crate::ui_controls::Close::new(Message::ChromeUi(Action::Close), self.opener(), dismiss)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum NewTab {
    Terminal,
    Thread,
    Resume,
    Browser,
    Editor,
}

const NEW_TAB_CHOICES: [(&str, NewTab, &str); 5] = [
    ("New chat", NewTab::Thread, "chrome.new-tab.thread"),
    ("Resume chat", NewTab::Resume, "chrome.new-tab.resume"),
    ("Terminal", NewTab::Terminal, "chrome.new-tab.terminal"),
    ("Editor", NewTab::Editor, "chrome.new-tab.editor"),
    ("Browser", NewTab::Browser, "chrome.new-tab.browser"),
];

/// The new-tab menu's choices.
pub(super) fn new_tab_choices() -> impl Iterator<Item = (&'static str, NewTab, &'static str)> {
    NEW_TAB_CHOICES.into_iter()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowCommand {
    AddSlot,
    ToggleWorkspace,
    ToggleInspectors,
    Commands,
    Candidates,
}

#[derive(Debug, Clone)]
pub enum Action {
    HoverTab(Option<CardId>),
    /// The pointer left this tab. It ends that tab's hover only: moving onto
    /// a neighbour can deliver the neighbour's entry first.
    UnhoverTab(CardId),
    RenameChannel(crate::model::ChannelId),
    RenameProject(crate::model::ProjectId),
    Rename(CardId),
    RenameChanged(String),
    RenameSubmit,
    RenameCancel,
    /// The daemon answered the person's removal of an agent's name: the
    /// registry's edge renames the pane or channel, so only a refusal says
    /// anything.
    AgentNameRemoved(Result<(), super::request_failure::Failure>),
    /// The daemon answered a rename of a project, whose name the registry's
    /// edge changes too.
    ProjectRenamed(Result<(), super::request_failure::Failure>),
    CloseOthers(CardId),
    CloseToRight(CardId),
    Clone(CardId),
    CopyPath(CardId),
    /// Copies a command a notice names.
    CopyCommand(String),
    Reveal(CardId),
    ToggleProjects,
    ToggleNewTab,
    ToggleOverflow,
    ToggleNotices,
    NoticeVisible(u64),
    /// Opens or closes the waiting update's popover.
    ToggleUpdate,
    ShowNoticesFor(CardId),
    /// Closes the open popup, leaving the keyboard where it is: a press
    /// outside it, or something else taking its place.
    Close,
    /// Escape or a Close control closed the open popup: focus goes back to
    /// the control that opened it.
    Dismiss(widget::Id),
    TabsScrolled(f32),
    /// The header laid the strip out this wide.
    TabsMeasured(f32),
    /// The pointer came over the tab strip, or left it.
    TabsHover(bool),
    Launch(NewTab),
    RunOverflow(OverflowCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameTarget {
    Pane(CardId),
    Channel(crate::model::ChannelId),
    Project(crate::model::ProjectId),
}

/// What submitting a rename's draft does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RenameDraft {
    /// Clears a name: the person's, or else the one an agent gave.
    Blank,
    /// Keeps the name only an agent gave as the person's own.
    AgentsName,
    /// Names it.
    Named,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaneMenuCommand {
    Rename,
    Clone,
    CopyPath,
    Reveal,
    CloseOthers,
    CloseToRight,
    Close,
    EndChat,
    Switch,
    Fork(chat_ui::Target),
    ReviewChanges(chat_ui::Target),
    MoveTo(crate::model::ChannelId),
    MoveToChannel,
    MoveToAnotherProject,
    MoveBack(crate::model::ProjectId),
    PickSlotPane,
    OpenInChannel,
    RemoveFromWorkspace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneMenu(CardId, PaneMenuCommand);

/// Where a chat is listed beside others.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum ChatPlace {
    Channel(crate::model::ChannelId),
    Checkout(PathBuf),
}

/// What a card of `kind` is titled before its runtime names it: a chat's
/// provider default, nothing for a terminal, which then shows its command
/// and directory, and its kind for any other pane.
fn untitled_card_title(kind: &CardKind) -> &'static str {
    match kind {
        CardKind::Chat(session) => session.launch.provider.chat_title(),
        CardKind::Terminal(_) => "",
        kind => super::card_kind_labels(Some(kind)).type_label,
    }
}

/// The shortcuts a tab's menu names: those that act on the pane, which only
/// the focused one, `focused`, has, and that the pane leaves to the
/// application, as a terminal doesn't leave the keys shells use.
///
/// In the workspace, the close shortcut takes the pane's slot away.
fn pane_menu_bindings(
    id: CardId,
    focused: Option<workspace_widget::FocusedPane>,
    workspace_slot: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> HashMap<widget::menu::KeyBind, PaneMenu> {
    use workspace_widget::GlobalShortcut;
    let Some(focused) = focused else {
        return HashMap::new();
    };
    let close = if workspace_slot {
        PaneMenuCommand::RemoveFromWorkspace
    } else {
        PaneMenuCommand::Close
    };
    let keys = [
        (GlobalShortcut::RenamePane, PaneMenuCommand::Rename),
        (GlobalShortcut::ClonePane, PaneMenuCommand::Clone),
        (GlobalShortcut::CloseFocusedCard, close),
    ]
    .map(|(action, command)| {
        (
            workspace_widget::shortcut_keys_in(action, shortcuts, focused),
            command,
        )
    });
    crate::interaction::menu_shortcuts(
        keys.iter()
            .map(|(chords, command)| (&**chords, PaneMenu(id, *command))),
    )
}

impl widget::menu::Action for PaneMenu {
    type Message = Message;
    fn message(&self) -> Message {
        let id = self.0;
        Message::ChromeUi(match self.1 {
            PaneMenuCommand::Rename => Action::Rename(id),
            PaneMenuCommand::Clone => Action::Clone(id),
            PaneMenuCommand::CopyPath => Action::CopyPath(id),
            PaneMenuCommand::Reveal => Action::Reveal(id),
            PaneMenuCommand::CloseOthers => Action::CloseOthers(id),
            PaneMenuCommand::CloseToRight => Action::CloseToRight(id),
            PaneMenuCommand::Close => return Message::CloseCard(id),
            PaneMenuCommand::EndChat => return Message::EndCard(id),
            PaneMenuCommand::PickSlotPane => {
                return Message::Slots(slots::Action::Pick(slots::Pick::Replace(id)));
            }
            PaneMenuCommand::OpenInChannel => {
                return Message::Slots(slots::Action::OpenInChannel(id));
            }
            PaneMenuCommand::RemoveFromWorkspace => {
                return Message::Slots(slots::Action::Remove(id));
            }
            PaneMenuCommand::Switch => return Message::ChatUi(chat_ui::Action::Switch(id)),
            PaneMenuCommand::Fork(target) => {
                return Message::ChatUi(chat_ui::Action::BranchPicker(target, true));
            }
            PaneMenuCommand::ReviewChanges(target) => {
                return Message::ChatUi(chat_ui::Action::ChangesPicker(target, true));
            }
            PaneMenuCommand::MoveTo(channel) => {
                return Message::MovePaneToChannel { card: id, channel };
            }
            PaneMenuCommand::MoveToChannel => {
                return Message::Palette(palette_ui::Action::MovePane(id));
            }
            PaneMenuCommand::MoveToAnotherProject => {
                return Message::Palette(palette_ui::Action::MovePaneElsewhere(id));
            }
            PaneMenuCommand::MoveBack(project) => {
                return Message::MovePaneBack { card: id, project };
            }
        })
    }
}

const NOTICES_CONTROL_ID: &str = "chrome.notices";
/// The rename's controls, and how wide the rename is drawn.
pub(super) const RENAME_INPUT: &str = "chrome.rename.input";
const RENAME_CANCEL: &str = "chrome.rename.cancel";
const RENAME_SUBMIT: &str = "chrome.rename.submit";
pub(super) const RENAME_WIDTH: f32 = 400.0;
const RETIRING_NOTICES_ID: &str = "chrome.notices.retiring";
/// How far Notices keeps its notices from its frame.
const NOTICES_INSET: f32 = space::M;
/// How tall Notices is before its notices scroll.
pub(super) const NOTICES_CEILING: f32 = 418.0;
/// How wide Notices draws each notice, so it is as wide as the update's
/// popover beside it.
pub(super) const NOTICES_WIDTH: f32 =
    design::NOTICE_POPOVER_WIDTH - 2.0 * (NOTICES_INSET - space::XS);
const NOTICES_CLOSE_ID: &str = "chrome.notices.close";
const NOTICES_DISMISS_ALL_ID: &str = "chrome.notices.dismiss";

/// Check ownership and transfer focus in one runtime operation chain. An
/// asynchronous boolean reply would become stale if another field, dialog or
/// popup took focus before the application handled it.
struct RetireNoticeFocus {
    source: widget::Id,
    marker: widget::Id,
    target: widget::Id,
    retiring: bool,
    focused: bool,
    target_present: bool,
}

impl iced::advanced::widget::Operation for RetireNoticeFocus {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }

    fn container(&mut self, id: Option<&widget::Id>, _: iced::Rectangle) {
        self.retiring |= id == Some(&self.marker);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        if id == Some(&self.source) {
            self.focused |= state.is_focused();
        }
        self.target_present |= id == Some(&self.target);
    }

    fn finish(&self) -> iced::advanced::widget::operation::Outcome<()> {
        use iced::advanced::widget::operation::{Outcome, focusable};
        if self.retiring && self.focused && self.target_present {
            // Iced applies chained operations synchronously, without an
            // intervening application message that could change the owner.
            Outcome::Chain(Box::new(focusable::focus(self.target.clone())))
        } else {
            Outcome::None
        }
    }
}

/// The deadline a notice expiry timer is armed for. As the subscription's
/// identity, an earlier deadline replaces the timer and an unchanged one
/// keeps it.
#[derive(Hash)]
struct NoticeExpiry(Instant);

fn notice_expiry_stream(
    expiry: &NoticeExpiry,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let deadline = tokio::time::Instant::from_std(expiry.0);
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(deadline).await;
        Message::ExpireNotices
    })
}

pub(super) fn notice_dismiss_id(id: u64) -> String {
    format!("chrome.notices.dismiss.{id}")
}

pub(super) fn notice_retry_close_id(id: u64) -> String {
    format!("chrome.notices.retry-close.{id}")
}

pub(super) fn notice_device_copy_id(id: u64, choice: &str) -> String {
    format!("chrome.notices.device-copy.{choice}.{id}")
}

pub(super) fn notice_restore_id(id: u64) -> String {
    format!("chrome.notices.restore.{id}")
}

pub(super) fn notice_release_notes_id(id: u64) -> String {
    format!("chrome.notices.release-notes.{id}")
}

pub(super) fn notice_show_window_id(id: u64) -> String {
    format!("chrome.notices.show-window.{id}")
}

pub(super) fn notice_edit_creation_id(id: u64) -> String {
    format!("chrome.notices.edit-creation.{id}")
}

pub(super) fn notice_sign_in_id(id: u64) -> String {
    format!("chrome.notices.sign-in.{id}")
}

pub(super) fn notice_reopen_id(id: u64) -> String {
    format!("chrome.notices.reopen.{id}")
}

pub(super) fn notice_why_missed_id(id: u64) -> String {
    format!("chrome.notices.why-missed.{id}")
}

pub(super) fn notice_disk_settings_id(id: u64) -> String {
    format!("chrome.notices.disk-settings.{id}")
}

pub(super) fn notice_reopen_window_id(id: u64) -> String {
    format!("chrome.notices.reopen-window.{id}")
}

pub(super) fn notice_open_pane_id(id: u64) -> String {
    format!("chrome.notices.open-pane.{id}")
}

fn notice_copy_id(id: u64) -> String {
    format!("chrome.notices.copy.{id}")
}

fn directory_label(path: &Path) -> Cow<'_, str> {
    path.file_name()
        .map_or_else(|| path.to_string_lossy(), std::ffi::OsStr::to_string_lossy)
}

const TITLEBAR_OVERFLOW_CONTROL_ID: &str = "chrome.overflow.control";

/// Narrowest tab width that still shows a close control on hover for an
/// unfocused tab: enough for the leading mark, a readable title prefix, and
/// the compact close target without crowding out clicks to select the tab.
/// The focused tab keeps its close control at every width.
const COMPACT_HOVER_CLOSE_MIN_WIDTH: f32 = 84.0;

/// Closed-popover shell matching [`Cagents::chrome_popover`] with `open == false`,
/// usable inside pure retained subtrees without borrowing `&Cagents`.
pub(super) fn closed_chrome_popover(
    popup: Popup,
    anchor: impl Into<Element<'static, Message>>,
) -> Element<'static, Message> {
    #[cfg(target_os = "linux")]
    if super::chrome_popup::surfaces() {
        return crate::ui_controls::surface_popover(anchor, None, popup.close());
    }
    let position = if popup.opens_above() {
        widget::popover::Position::Top
    } else {
        widget::popover::Position::Bottom
    };
    if popup.scrolls() {
        crate::ui_controls::scrolling_popover(anchor, None, position, popup.close())
    } else {
        crate::ui_controls::popover(anchor, None, position, popup.close())
    }
}

#[cfg(test)]
thread_local! {
    /// How many times the pure retained workspace chrome header builder ran.
    static WORKSPACE_CHROME_HEADER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, PartialEq)]
struct WorkspaceHeaderProps {
    app_theme: settings::AppTheme,
    system_is_dark: bool,
    system_is_high_contrast: bool,
    window_focused: bool,
    is_maximized: bool,
    window_corners_sharp: bool,
    leading_controls: u32,
    trailing_inset: u32,
    close_window: Option<iced::window::Id>,
    show_maximize: bool,
    show_minimize: bool,
    #[cfg(target_os = "linux")]
    popup_surfaces: bool,
    #[cfg(target_os = "linux")]
    chrome_tip_hosts: bool,
    tabs: std::rc::Rc<TabStripProps>,
    workflow: WorkflowHeaderProps,
}

#[derive(Clone, PartialEq)]
struct TabStripProps {
    tabs_held: bool,
    tabs_hold: Option<crate::interaction::hover_hold::HeldWidth<CardId>>,
    natural_width: u32,
    workspace_view_generation: u64,
    reorder_enabled: bool,
    modal_open: bool,
    new_tab_tip: crate::interaction::RichTip<'static>,
    tabs: Vec<TabProps>,
}

#[derive(Clone, PartialEq, Eq)]
enum OwnTabMark {
    Bot(String),
    Ceditor,
    Provider(crate::agent::Provider),
    Icon(Icon),
}

impl OwnTabMark {
    fn view(&self) -> Element<'static, Message> {
        match self {
            Self::Bot(bot) => sidebar::bot_chip(bot, f32::from(design::ROW_ICON_SIZE), false),
            Self::Ceditor => crate::ui_controls::ceditor_icon()
                .icon()
                .size(design::ROW_ICON_SIZE)
                .into(),
            Self::Provider(provider) => crate::ui_controls::provider_icon(*provider)
                .icon()
                .size(design::ROW_ICON_SIZE)
                .into(),
            Self::Icon(icon) => icon.handle().icon().size(design::ROW_ICON_SIZE).into(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct TabSwitchProps {
    icon_is_terminal: bool,
    label: &'static str,
    blocker: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct TabMenuProps {
    page: bool,
    /// Only the focused tab binds menu shortcuts (`Rename`, `Clone`, `Close`),
    /// avoiding cloning the full `KeyboardShortcuts` struct per tab per frame.
    menu_shortcuts: Option<[Vec<String>; 3]>,
    switch_label: Option<&'static str>,
    fork_target: Option<chat_ui::Target>,
    changes_target: Option<chat_ui::Target>,
    move_back: Option<(crate::model::ProjectId, String)>,
    move_destinations: std::rc::Rc<super::shared_views::TabMoveMenuChoice>,
    is_workspace_slot: bool,
    slot_home_label: Option<&'static str>,
    holds_agent: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct TabProps {
    id: CardId,
    focused: bool,
    hovered: bool,
    focus_id: widget::Id,
    tab_id: widget::Id,
    close_id: widget::Id,
    visible_title: String,
    suffix: Option<String>,
    status_mark: Option<TabMark>,
    own_mark: OwnTabMark,
    marked: sidebar::AttentionSummary,
    accessible_name: String,
    tooltip: String,
    unsaid: String,
    slot_mark: Option<(usize, bool)>,
    works_in: bool,
    stop_dictating: Option<chat_ui::Target>,
    switch: Option<TabSwitchProps>,
    close_label: String,
    close_shortcut: Option<String>,
    close_enabled: bool,
    is_workspace_slot: bool,
    menu: TabMenuProps,
}

#[derive(Clone, PartialEq)]
struct SlotsControlProps {
    shown: bool,
    tip: crate::interaction::RichTip<'static>,
}

#[derive(Clone, PartialEq, Eq)]
struct SlotsAddProps {
    compact: bool,
    full: bool,
    used: usize,
    most: usize,
}

#[derive(Clone, PartialEq)]
struct InspectorsControlProps {
    open: bool,
    tip: crate::interaction::RichTip<'static>,
}

#[derive(Clone, PartialEq, Eq)]
struct NoticeControlProps {
    severity: NoticeSeverity,
    retiring_marker: bool,
}

#[derive(Clone, PartialEq)]
struct WorkflowHeaderProps {
    overflow_folded: bool,
    modal_open: bool,
    reviews_waiting: usize,
    slots_control: Option<SlotsControlProps>,
    slots_add_control: Option<SlotsAddProps>,
    inspectors_control: Option<InspectorsControlProps>,
    commands_selected: bool,
    commands_tip: crate::interaction::RichTip<'static>,
    candidates_selected: bool,
    candidates_tip: crate::interaction::RichTip<'static>,
    notice_control: Option<NoticeControlProps>,
    update_control: Option<super::update_ui::UpdateButtonProps>,
}

fn build_pane_menu_bindings(
    id: CardId,
    workspace_slot: bool,
    shortcuts: Option<&[Vec<String>; 3]>,
) -> HashMap<widget::menu::KeyBind, PaneMenu> {
    let Some([rename, clone, close_keys]) = shortcuts else {
        return HashMap::new();
    };
    let close = if workspace_slot {
        PaneMenuCommand::RemoveFromWorkspace
    } else {
        PaneMenuCommand::Close
    };
    crate::interaction::menu_shortcuts([
        (rename.as_slice(), PaneMenu(id, PaneMenuCommand::Rename)),
        (clone.as_slice(), PaneMenu(id, PaneMenuCommand::Clone)),
        (close_keys.as_slice(), PaneMenu(id, close)),
    ])
}

fn build_pane_menu_entries(
    id: CardId,
    menu: &TabMenuProps,
) -> Vec<widget::menu::Item<PaneMenu, String>> {
    use super::shared_views::TabMoveMenuChoice;
    let mut entries: Vec<widget::menu::Item<PaneMenu, String>> = vec![widget::menu::Item::Button(
        "Rename".into(),
        Some(Icon::Rename.handle()),
        PaneMenu(id, PaneMenuCommand::Rename),
    )];
    if !menu.page {
        entries.extend([
            widget::menu::Item::Button(
                "Clone pane".into(),
                Some(Icon::Copy.handle()),
                PaneMenu(id, PaneMenuCommand::Clone),
            ),
            widget::menu::Item::Divider,
            widget::menu::Item::Button(
                "Copy path".into(),
                Some(Icon::CopyPath.handle()),
                PaneMenu(id, PaneMenuCommand::CopyPath),
            ),
            widget::menu::Item::Button(
                "Reveal in Projects".into(),
                Some(Icon::OpenFolder.handle()),
                PaneMenu(id, PaneMenuCommand::Reveal),
            ),
        ]);
    }
    if let Some(label) = menu.switch_label {
        entries.push(widget::menu::Item::Button(
            label.into(),
            None,
            PaneMenu(id, PaneMenuCommand::Switch),
        ));
    }
    if let Some(target) = menu.fork_target {
        entries.push(widget::menu::Item::Button(
            "Fork chat".into(),
            None,
            PaneMenu(id, PaneMenuCommand::Fork(target)),
        ));
    }
    if let Some(target) = menu.changes_target {
        entries.push(widget::menu::Item::Button(
            "Review file changes".into(),
            None,
            PaneMenu(id, PaneMenuCommand::ReviewChanges(target)),
        ));
    }
    let has_destinations = !matches!(*menu.move_destinations, TabMoveMenuChoice::None);
    if has_destinations || menu.move_back.is_some() {
        entries.push(widget::menu::Item::Divider);
    }
    if let Some((project, name)) = &menu.move_back {
        entries.push(widget::menu::Item::Button(
            format!("Move back to {name}"),
            None,
            PaneMenu(id, PaneMenuCommand::MoveBack(*project)),
        ));
    }
    match &*menu.move_destinations {
        TabMoveMenuChoice::None => {}
        TabMoveMenuChoice::Direct { here, elsewhere } => {
            for (channel_id, label) in here {
                entries.push(widget::menu::Item::Button(
                    format!("Move to {label}"),
                    None,
                    PaneMenu(id, PaneMenuCommand::MoveTo(*channel_id)),
                ));
            }
            if *elsewhere {
                entries.push(widget::menu::Item::Button(
                    "Move to another project's channel".into(),
                    None,
                    PaneMenu(id, PaneMenuCommand::MoveToAnotherProject),
                ));
            }
        }
        TabMoveMenuChoice::Picker => {
            entries.push(widget::menu::Item::Button(
                "Move to channel".into(),
                None,
                PaneMenu(id, PaneMenuCommand::MoveToChannel),
            ));
        }
    }
    entries.push(widget::menu::Item::Divider);
    if menu.is_workspace_slot {
        entries.push(widget::menu::Item::Button(
            "Choose another pane".into(),
            Some(Icon::Repeat.handle()),
            PaneMenu(id, PaneMenuCommand::PickSlotPane),
        ));
        if let Some(label) = menu.slot_home_label {
            entries.push(widget::menu::Item::Button(
                label.into(),
                Some(Icon::Open.handle()),
                PaneMenu(id, PaneMenuCommand::OpenInChannel),
            ));
        }
        entries.push(widget::menu::Item::Button(
            "Remove from workspace".into(),
            Some(Icon::Minus.handle()),
            PaneMenu(id, PaneMenuCommand::RemoveFromWorkspace),
        ));
        entries.push(widget::menu::Item::Button(
            "Close pane".into(),
            Some(Icon::Close.handle()),
            PaneMenu(id, PaneMenuCommand::Close),
        ));
        if menu.holds_agent {
            entries.push(widget::menu::Item::Button(
                "End chat".into(),
                Some(Icon::Stop.handle()),
                PaneMenu(id, PaneMenuCommand::EndChat),
            ));
        }
        return entries;
    }
    entries.extend([
        widget::menu::Item::Button(
            "Close other panes".into(),
            Some(Icon::Close.handle()),
            PaneMenu(id, PaneMenuCommand::CloseOthers),
        ),
        widget::menu::Item::Button(
            "Close panes to the right".into(),
            Some(Icon::Close.handle()),
            PaneMenu(id, PaneMenuCommand::CloseToRight),
        ),
        widget::menu::Item::Button(
            "Close pane".into(),
            Some(Icon::Close.handle()),
            PaneMenu(id, PaneMenuCommand::Close),
        ),
    ]);
    if menu.holds_agent {
        entries.push(widget::menu::Item::Button(
            "End chat".into(),
            Some(Icon::Stop.handle()),
            PaneMenu(id, PaneMenuCommand::EndChat),
        ));
    }
    entries
}

fn build_retained_tab(tab: &TabProps, width: f32) -> Element<'static, Message> {
    let id = tab.id;
    let focused = tab.focused;
    let compact = width < design::TAB_MIN_WIDTH;
    let resolved_status_mark = tab
        .status_mark
        .filter(|mark| !(compact && tab.marked.pages != 0 && *mark == TabMark::Spinner));
    let mark: Element<'static, Message> = match resolved_status_mark {
        Some(TabMark::Spinner) => crate::ui_controls::activity_spinner(
            design::TAB_STATUS_ICON_SIZE as f32,
            design::accent_color,
        ),
        Some(TabMark::Warning) => Icon::Warning
            .handle()
            .icon()
            .size(design::TAB_STATUS_ICON_SIZE)
            .into(),
        Some(TabMark::Own) | None => tab.own_mark.view(),
    };
    let mut title_children: Vec<Element<'static, Message>> = vec![
        widget::container(mark)
            .center_x(f32::from(design::ROW_ICON_SIZE))
            .into(),
        crate::ui_controls::fade_text(tab.visible_title.clone())
            .width(Length::Fill)
            .into(),
    ];
    if let Some(suffix) = &tab.suffix {
        title_children.push(
            design::caption(suffix.trim().to_owned())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    let title_control = widget::button::custom(
        widget::row::with_children(title_children)
            .spacing(if compact { space::XS } else { space::S })
            .align_y(Alignment::Center)
            .height(Length::Fill),
    )
    .id(tab.focus_id.clone())
    .name(tab.accessible_name.clone())
    .class(crate::tab_strip::title_style())
    .padding(if compact {
        [0.0, 0.0]
    } else {
        [0.0, space::XS]
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .on_press(Message::FocusCard(id));
    let title_control = crate::interaction::focused_key(title_control, move |event| {
        crate::interaction::is_plain_down(event).then_some(Message::FocusCard(id))
    });
    let title_entry: Element<'static, Message> = crate::interaction::tooltip_described(
        crate::reorder::handle(title_control, id),
        tab.tooltip.clone(),
        tab.unsaid.clone(),
    );
    let leading: Element<'static, Message> = match tab.slot_mark {
        Some((slot, target)) => {
            widget::row::with_children(vec![slots::slot_number(slot, target), title_entry])
                .align_y(Alignment::Center)
                .height(Length::Fill)
                .spacing(space::XXS)
                .width(Length::Fill)
                .into()
        }
        None => title_entry,
    };

    let mut mark_items: Vec<Element<'static, Message>> = Vec::new();
    if tab.works_in {
        mark_items.push(crate::ui_controls::passive_icon(
            Icon::Folder.handle(),
            design::TAB_STATUS_ICON_SIZE,
        ));
    }
    mark_items.extend(sidebar::pane_attention_indicator(tab.marked));
    let marks = (!mark_items.is_empty()).then(|| {
        widget::row::with_children(mark_items)
            .align_y(Alignment::Center)
            .spacing(space::XXS)
            .into()
    });
    let stop_dictating: Option<Element<'static, Message>> = tab.stop_dictating.map(|target| {
        crate::ui_controls::icon_button(Icon::Microphone, "Microphone on: stop dictating")
            .selected(true)
            .tone(crate::design::Tone::Themed(design::accent_color))
            .id(card_control_id(id, "stop-dictating"))
            .on_press(Message::ChatUi(chat_ui::Action::DictationStop(target)))
            .into()
    });

    let close_message = if tab.is_workspace_slot {
        Message::Slots(slots::Action::Remove(id))
    } else {
        Message::CloseCard(id)
    };
    let mut action_items: Vec<Element<'static, Message>> = Vec::with_capacity(2);
    let show_actions = focused || width >= COMPACT_HOVER_CLOSE_MIN_WIDTH;
    if show_actions && let Some(switch_props) = &tab.switch {
        let ready = switch_props.blocker.is_none();
        let switch = crate::ui_controls::icon_button(
            if switch_props.icon_is_terminal {
                Icon::Terminal
            } else {
                Icon::Chat
            },
            switch_props.label,
        )
        .id(card_control_id(id, "switch"))
        .on_press_maybe(ready.then_some(Message::ChatUi(chat_ui::Action::Switch(id))));
        let switch = if compact {
            switch.compact()
        } else {
            switch.dense()
        };
        action_items.push(match &switch_props.blocker {
            Some(reason) => switch.disabled_reason(reason.clone()).into(),
            None => switch.into(),
        });
    }
    if show_actions {
        let close_label: crate::interaction::TipBody<'static> = if focused {
            crate::interaction::RichTip::new(tab.close_label.clone())
                .shortcut_maybe(tab.close_shortcut.clone())
                .into()
        } else {
            crate::interaction::TipBody::from(tab.close_label.clone())
        };
        let close = crate::ui_controls::icon_button(Icon::Close, close_label)
            .on_press_maybe(tab.close_enabled.then(|| close_message.clone()))
            .id(tab.close_id.clone());
        action_items.push(if compact {
            close.compact().into()
        } else {
            close.dense().into()
        });
    }

    let tab_hovered = tab.hovered;
    let region = crate::ui_controls::hover_reveal::Region::new();
    let mut body = crate::ui_controls::row_end(leading, marks)
        .gap(space::XXS)
        .end_inset(space::XS)
        .height(Length::Fill);
    if !action_items.is_empty() {
        let actions = widget::container(
            widget::row::with_children(action_items)
                .align_y(Alignment::Center)
                .spacing(0.0),
        )
        .padding(Padding::ZERO.right(space::XXS));
        body = body.tab_actions(actions, &region, id, focused, tab_hovered);
    }
    let tab_content: Element<'static, Message> = match stop_dictating {
        Some(mic) => widget::row::with_children(vec![body.into(), mic])
            .align_y(Alignment::Center)
            .height(Length::Fill)
            .spacing(space::XXS)
            .into(),
        None => body.into(),
    };
    let tab_box = widget::container(tab_content)
        .padding(Padding::ZERO.left(space::XS))
        .height(design::PRIMARY_CONTROL_SIZE)
        .id(tab.tab_id.clone())
        .width(width)
        .class(cosmic::theme::Container::custom(move |theme| {
            crate::tab_strip::tab_style(theme, focused, tab_hovered)
        }));
    let tab_el = crate::tab_strip::middle_click_close(
        crate::ui_controls::hover_reveal::region(tab_box, &region),
        close_message,
    );
    let tab_el = crate::tab_strip::focus_outline(tab_el, tab.focus_id.clone());
    let tab_el = iced::widget::mouse_area(tab_el)
        .on_enter(Message::ChromeUi(Action::HoverTab(Some(id))))
        .on_exit(Message::ChromeUi(Action::UnhoverTab(id)));
    let menu = tab.menu.clone();
    crate::interaction::context_menu_lazy(tab_el, move || {
        widget::menu::items(
            &build_pane_menu_bindings(id, menu.is_workspace_slot, menu.menu_shortcuts.as_ref()),
            build_pane_menu_entries(id, &menu),
        )
    })
}

fn build_retained_tab_strip(props: &TabStripProps, strip: f32) -> Element<'static, Message> {
    let available = (strip - design::PRIMARY_CONTROL_SIZE).max(0.0);
    let natural = f32::from_bits(props.natural_width);
    let live = crate::tab_strip::shared_tab_width(props.tabs.len(), natural, available);
    let order: Vec<CardId> = props.tabs.iter().map(|tab| tab.id).collect();
    let tab_width = crate::tab_strip::tab_width(props.tabs_hold.as_ref(), live, &order, available);
    let tabs = props
        .tabs
        .iter()
        .map(|tab| build_retained_tab(tab, tab_width))
        .collect();
    let generation = props.workspace_view_generation;
    let new_tab = closed_chrome_popover(
        Popup::NewTab,
        command(
            Icon::Plus,
            props.new_tab_tip.clone(),
            widget::Id::new(TOOLBAR_FOCUS_ID),
            (!props.modal_open).then_some(Message::ChromeUi(Action::ToggleNewTab)),
        ),
    );
    crate::tab_strip::reorderable(
        tabs_id(),
        tabs,
        design::PRIMARY_CONTROL_SIZE,
        design::HEADER_HEIGHT,
        Some(Box::new(|viewport| {
            Message::ChromeUi(Action::TabsScrolled(viewport.absolute_offset().x))
        })),
        crate::tab_strip::Reordering {
            order,
            tab_width,
            enabled: props.reorder_enabled,
            select: Box::new(Message::FocusCard),
            dropped: Box::new(move |card, before| Message::Viewport {
                generation,
                event: WorkspaceViewportEvent::Reordered { card, before },
            }),
        },
        new_tab,
    )
}

fn build_retained_notice_control(
    props: &NoticeControlProps,
    modal_open: bool,
) -> Element<'static, Message> {
    let severity = props.severity;
    let label = match severity {
        NoticeSeverity::Success => "Notices: done",
        NoticeSeverity::News => "Notices: something new",
        NoticeSeverity::Progress => "Notices: in progress",
        NoticeSeverity::Warning => "Notices: needs attention",
        NoticeSeverity::Error => "Notices: something failed",
    };
    let tone = match severity {
        NoticeSeverity::Success => design::success_color,
        NoticeSeverity::News => design::muted_color,
        NoticeSeverity::Progress => design::activity_color,
        NoticeSeverity::Warning => design::warning_color,
        NoticeSeverity::Error => design::destructive_color,
    };
    let control = match severity.icon() {
        Some(icon) => crate::ui_controls::icon_button(icon, label),
        None => crate::ui_controls::activity_button(tone, label),
    }
    .selected(false)
    .on_press_maybe((!modal_open).then_some(Message::ChromeUi(Action::ToggleNotices)))
    .id(widget::Id::new(NOTICES_CONTROL_ID))
    .tone(design::Tone::Themed(tone));
    closed_chrome_popover(
        Popup::Notices,
        widget::container(control).id(widget::Id::new(if props.retiring_marker {
            RETIRING_NOTICES_ID
        } else {
            "chrome.notices.anchor"
        })),
    )
}

fn build_retained_workflow_header(props: &WorkflowHeaderProps) -> Vec<Element<'static, Message>> {
    let enabled = !props.modal_open;
    let mut items: Vec<Element<'static, Message>> = Vec::new();
    if props.overflow_folded {
        let reviews = props.reviews_waiting;
        let name: Cow<'static, str> = match reviews {
            0 => Cow::Borrowed("More window tools"),
            1 => Cow::Borrowed("More window tools, 1 pull request needs your review"),
            count => Cow::Owned(format!(
                "More window tools, {count} pull requests need your review"
            )),
        };
        let button = crate::ui_controls::counted(
            crate::ui_controls::icon_button(Icon::More, name)
                .id(widget::Id::new(TITLEBAR_OVERFLOW_CONTROL_ID))
                .selected(false)
                .on_press_maybe(enabled.then_some(Message::ChromeUi(Action::ToggleOverflow))),
            reviews,
        );
        items.push(closed_chrome_popover(Popup::TitleBarOverflow, button));
        if let Some(notice) = &props.notice_control {
            items.push(build_retained_notice_control(notice, props.modal_open));
        }
        if let Some(update) = &props.update_control {
            items.push(super::update_ui::build_update_button(update));
        }
        return items;
    }

    let mut slots: Vec<Element<'static, Message>> = Vec::new();
    if let Some(add) = &props.slots_add_control {
        let pressable = !add.full && enabled;
        let full_reason = format!(
            "Slots full ({} of {}): raise Most panes side by side in Settings > Appearance",
            add.used, add.most
        );
        let open_tip = format!("Add slot ({} of {})", add.used, add.most);
        if add.compact {
            let mut control = crate::ui_controls::icon_button(Icon::Plus, open_tip)
                .name(slots::ADD_SLOT)
                .id(widget::Id::new(slots::ADD_CONTROL_ID))
                .on_press_maybe(
                    pressable.then_some(Message::Slots(slots::Action::Pick(slots::Pick::Add))),
                );
            if add.full {
                control = control.disabled_reason(full_reason);
            }
            slots.push(control.into());
        } else {
            let mut control = crate::ui_controls::button::quiet(slots::ADD_SLOT)
                .icon(Icon::Plus)
                .compact()
                .id(widget::Id::new(slots::ADD_CONTROL_ID))
                .on_press_maybe(
                    pressable.then_some(Message::Slots(slots::Action::Pick(slots::Pick::Add))),
                );
            if add.full {
                control = control.disabled_reason(full_reason);
                slots.push(control.into());
            } else {
                slots.push(crate::interaction::tooltip(control, open_tip));
            }
        }
    }
    if let Some(slot_toggle) = &props.slots_control {
        slots.push(
            crate::ui_controls::icon_button(Icon::Grid, slot_toggle.tip.clone())
                .id(widget::Id::new(slots::CONTROL_ID))
                .selected(slot_toggle.shown)
                .on_press_maybe(enabled.then_some(Message::Slots(slots::Action::Toggle)))
                .into(),
        );
    }
    if !slots.is_empty() {
        items.extend(slots);
        items.push(Cagents::workflow_header_divider().into());
    }

    let mut controls: Vec<Element<'static, Message>> = Vec::with_capacity(4);
    if let Some(inspectors) = &props.inspectors_control {
        controls.push(
            crate::ui_controls::icon_button(Icon::SplitPanel, inspectors.tip.clone())
                .id(widget::Id::new(pane_inspector::ALL_INSPECTORS_CONTROL_ID))
                .name("Inspectors")
                .pressed(inspectors.open)
                .on_press_maybe(enabled.then_some(Message::RunCommand(
                    workspace_widget::GlobalShortcut::ToggleAllInspectors,
                )))
                .into(),
        );
    }
    controls.push(
        crate::ui_controls::icon_button(Icon::Command, props.commands_tip.clone())
            .id(widget::Id::new("commands.control"))
            .selected(props.commands_selected)
            .on_press_maybe(enabled.then_some(Message::RunCommand(
                workspace_widget::GlobalShortcut::RunSavedCommand,
            )))
            .into(),
    );
    controls.push(crate::ui_controls::counted(
        crate::ui_controls::icon_button(Icon::DraftPullRequest, props.candidates_tip.clone())
            .id(widget::Id::new("candidates.control"))
            .selected(props.candidates_selected)
            .on_press_maybe(enabled.then_some(Message::RunCommand(
                workspace_widget::GlobalShortcut::OpenCandidates,
            ))),
        props.reviews_waiting,
    ));
    if let Some(notice) = &props.notice_control {
        controls.push(build_retained_notice_control(notice, props.modal_open));
    }
    items.push(
        widget::row::with_children(controls)
            .spacing(space::XXS)
            .into(),
    );
    if let Some(update) = &props.update_control {
        items.push(super::update_ui::build_update_button(update));
    }
    items
}

fn build_workspace_chrome_header(props: &WorkspaceHeaderProps) -> Element<'static, Message> {
    #[cfg(test)]
    WORKSPACE_CHROME_HEADER_BUILDS.with(|builds| builds.set(builds.get() + 1));

    let tabs_props = std::rc::Rc::clone(&props.tabs);
    let tabs = crate::tab_strip::laid_out(
        tab_strip_id(),
        crate::tab_strip::Hover {
            held: props.tabs.tabs_held,
            on_hover: Box::new(|over| Message::ChromeUi(Action::TabsHover(over))),
        },
        |width| Message::ChromeUi(Action::TabsMeasured(width)),
        move |width| build_retained_tab_strip(&tabs_props, width),
    );
    let workflow = build_retained_workflow_header(&props.workflow);
    let actions: Option<Element<'static, Message>> = (!workflow.is_empty()).then(|| {
        widget::row::with_children(workflow)
            .spacing(space::XXS)
            .align_y(Alignment::Center)
            .into()
    });

    let leading_controls = f32::from_bits(props.leading_controls);
    let inset = f32::from_bits(props.trailing_inset);
    let mut header = widget::header_bar()
        .density(cosmic::cosmic_theme::Density::Compact)
        .focused(props.window_focused)
        .maximized(props.is_maximized)
        .sharp_corners(props.window_corners_sharp)
        .start(tabs)
        .on_drag(Message::NativeWindowAction(cosmic::app::Action::Drag))
        .on_double_click(Message::NativeWindowAction(cosmic::app::Action::Maximize))
        .on_right_click(Message::NativeWindowAction(
            cosmic::app::Action::ShowWindowMenu,
        ));
    if leading_controls <= 0.0 {
        header = header.leading_padding(0);
    }
    let mut has_window_controls = false;
    if let Some(window) = props.close_window {
        header = header.on_close(Message::WindowCloseRequested(window));
        has_window_controls = true;
    }
    if props.show_maximize {
        header = header.on_maximize(Message::NativeWindowAction(cosmic::app::Action::Maximize));
        has_window_controls = true;
    }
    if props.show_minimize {
        header = header.on_minimize(Message::NativeWindowAction(cosmic::app::Action::Minimize));
        has_window_controls = true;
    }
    if let Some(end) = actions {
        header = header.end(end);
        if has_window_controls {
            header = header.end(
                Cagents::workflow_header_divider()
                    .id(widget::Id::new("chrome.window-controls-divider")),
            );
        }
    }
    let header = widget::container(header)
        .center_y(design::HEADER_CONTENT_HEIGHT)
        .padding(Padding::ZERO.left(leading_controls).right(inset))
        .width(Length::Fill);
    let rounded = !props.window_corners_sharp;
    let header: Element<'static, Message> = design::chrome_layer(
        widget::column::with_children(vec![header.into(), design::chrome_horizontal_rule()]),
        move |radius| iced::border::Radius::default().top_right(if rounded { radius } else { 0.0 }),
    )
    .into();
    #[cfg(target_os = "linux")]
    let header = crate::interaction::tip_host(header, props.chrome_tip_hosts, |tip| {
        Message::ChromeTip(super::chrome_tip::Action::Shown(
            super::chrome_tip::TipSource::TitleBar,
            tip.map(Box::new),
        ))
    });
    header
}

fn command<'a>(
    icon: impl Into<widget::icon::Handle>,
    label: impl Into<crate::interaction::TipBody<'a>>,
    id: widget::Id,
    action: Option<Message>,
) -> Element<'a, Message> {
    crate::ui_controls::icon_button(icon.into(), label)
        .on_press_maybe(action)
        .id(id)
        .into()
}

impl Cagents {
    /// Gives the keyboard to the rename just opened, its name selected to be
    /// typed over.
    fn enter_rename(&mut self) -> Task<Message> {
        let field = widget::Id::new(RENAME_INPUT);
        self.enter_window_overlay(field.clone())
            .chain(iced::widget::operation::select_all(field).map(cosmic::Action::App))
    }

    fn dismiss_rename(&mut self) -> Task<Message> {
        if self.chrome_ui.rename.take().is_none() {
            return Task::none();
        }
        self.leave_window_overlay()
    }

    /// Answers a key a rename or an open popup owns, when no control inside
    /// captured it first.
    #[cfg(test)]
    pub(super) fn chrome_key_event(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<(Task<Message>, Projection)> {
        self.chrome_key_event_captured(event, false)
    }

    /// Keep Tab traversal and global shortcuts inside the open popup.
    /// Answers a key a rename or an open popup owns, with the projection
    /// the answer needs: typing into the rename and moving focus within a
    /// popup project nothing. `None` when neither owns the key. `captured` is
    /// whether a control inside the popup already answered the key, such as a
    /// nested keyboard list stepping on Up or Down.
    pub(super) fn chrome_key_event_captured(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        if self.chrome_ui.rename.is_some() {
            if is_escape_press(event) {
                return Some((self.update_chrome(Action::RenameCancel), Projection::Full));
            }
            return Some((Task::none(), Projection::Unchanged));
        }
        let popup = self.chrome_ui.popup?;
        // Its keys are still the reader's, wherever they were.
        if self.chrome_ui.popup_opened_itself {
            return None;
        }
        if is_escape_press(event) {
            let task = match popup {
                Popup::Accounts(_) => self.escape_account_popup(popup.opener()),
                _ => self.update_chrome(Action::Dismiss(popup.opener())),
            };
            return Some((task, Projection::Full));
        }
        let backwards = is_tab_press(event).or_else(|| match event {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } if !captured && popup.steps_with_arrows() && modifiers.is_empty() => match key {
                keyboard::key::Named::ArrowUp => Some(true),
                keyboard::key::Named::ArrowDown => Some(false),
                _ => None,
            },
            _ => None,
        });
        if let Some(backwards) = backwards {
            if let Some(scope) = popup.focus_scope() {
                let step = if backwards {
                    crate::ui_controls::FocusStep::Previous
                } else {
                    crate::ui_controls::FocusStep::Next
                };
                return Some((
                    crate::ui_controls::focus_within(scope, step),
                    Projection::Unchanged,
                ));
            }
            let ring = self.popup_focus_ring(popup);
            let count = ring.len();
            self.chrome_ui.focus_index = if backwards {
                (self.chrome_ui.focus_index.min(count - 1) + count - 1) % count
            } else {
                (self.chrome_ui.focus_index + 1) % count
            };
            return Some((self.focus_popup_control(ring), Projection::Unchanged));
        }
        Some((Task::none(), Projection::Unchanged))
    }

    /// Every control the open popup draws, in the order it draws them, so
    /// Tab reaches each one - including a notice's own Dismiss and the
    /// update's Review - rather than a fixed subset. Never empty: the notices
    /// popup always has its close control.
    fn popup_focus_ring(&self, popup: Popup) -> Vec<Cow<'static, str>> {
        match popup {
            Popup::Notices => {
                let listed = self.listed_notices();
                let mut ring = Vec::new();
                if !listed.is_empty() {
                    ring.push(Cow::Borrowed(NOTICES_DISMISS_ALL_ID));
                }
                ring.push(Cow::Borrowed(NOTICES_CLOSE_ID));
                ring.extend(self.terminal_save_focus_ids().into_iter().map(Cow::Owned));
                ring.extend(
                    self.stop_notices()
                        .into_iter()
                        .flat_map(|(id, notice)| {
                            let source = Source::Stop(id);
                            notice.focus_ids(source, self.chrome_ui.notice_details.open(source))
                        })
                        .map(Cow::Owned),
                );
                // Each notice's Dismiss, then, under it, what it offers, the
                // copy control of the command it ends with and the control
                // for the rest of its details.
                let details_control = |entry: &LoggedNotice| {
                    let source = Source::Logged(entry.id);
                    self.chrome_ui
                        .notice_details
                        .open(source)
                        .map(|_| Cow::Owned(super::notice_details::control_id(source)))
                };
                for listed in &listed {
                    let entry = match listed {
                        Listed::One(entry) => *entry,
                        Listed::Joined(joined) => {
                            ring.push(Cow::Owned(notice_dismiss_id(joined[0].id)));
                            ring.extend(details_control(joined[0]));
                            continue;
                        }
                    };
                    ring.push(Cow::Owned(notice_dismiss_id(entry.id)));
                    ring.extend(
                        self.entry_actions(entry)
                            .into_iter()
                            .map(|action| Cow::Owned(action.id)),
                    );
                    if let Some(NoticeKey::UpdateVerification(job_id)) = &entry.notice.key {
                        ring.extend(self.update_notice_focus_ids(entry.id, job_id));
                    }
                    if super::command_text::trailing_command(&entry.notice.message).is_some() {
                        ring.push(Cow::Owned(notice_copy_id(entry.id)));
                    }
                    ring.extend(details_control(entry));
                }
                // In the order the notices draw them: the lane's own notice,
                // then the refused writes. Only one of them offers a retry.
                let health = self.save_health.as_ref();
                if health.is_some_and(|health| {
                    matches!(health.health, SessionSaveHealth::Recovered { .. })
                }) {
                    ring.push(Cow::Borrowed("session-save.acknowledge-recovery"));
                }
                if health.is_some_and(|health| {
                    matches!(health.health, SessionSaveHealth::WriterUnavailable)
                }) && !self.is_reopening_window()
                {
                    ring.push(Cow::Borrowed("session-save.reopen"));
                }
                if health.is_some_and(SaveHealthState::offers_retry) {
                    ring.push(Cow::Borrowed("session-save.retry"));
                }
                if self.refused_terminal_recovery_target().is_some() {
                    ring.push(Cow::Borrowed("session-recovery.open"));
                }
                if self.can_retry_view_seeds() {
                    ring.push(Cow::Borrowed(super::shared_views::seed_refusal::RETRY_ID));
                }
                ring
            }
            Popup::Update => self.waiting_focus_ring(),
            // Their Tab walks what they draw: see `Popup::focus_scope`.
            Popup::NewTab
            | Popup::TitleBarOverflow
            | Popup::Device
            | Popup::Phone
            | Popup::Accounts(_) => Vec::new(),
        }
    }

    /// Whether the waiting update's popover is open.
    pub(super) fn update_popup_is_open(&self) -> bool {
        self.chrome_ui.popup == Some(Popup::Update)
    }

    /// Closes the waiting update's popover once the wait has ended, keeping
    /// the keyboard on the header rather than on a control that is gone.
    pub(super) fn reconcile_update_popup(&mut self) -> Task<Message> {
        if !self.update_popup_is_open() {
            return Task::none();
        }
        if self.modal_is_open() {
            // The dialog that opened over it takes the keyboard itself.
            self.chrome_ui.close();
        } else if self.idle_wait().is_none() {
            self.chrome_ui.close();
            return iced::widget::operation::focus(self.notice_focus_fallback())
                .map(cosmic::Action::App);
        }
        Task::none()
    }

    /// Closes the overflow popover once the title bar has room for its tools
    /// again and the popover's button goes, so keyboard focus is never
    /// stranded inside an unanchored popup.
    pub(super) fn reconcile_overflow_popup(&mut self) -> Task<Message> {
        if self.chrome_ui.popup != Some(Popup::TitleBarOverflow) || self.titlebar_overflow_folded()
        {
            return Task::none();
        }
        if self.modal_is_open() {
            self.chrome_ui.close();
            return Task::none();
        }
        let opened_for = self.popup_opened_for();
        self.chrome_ui.close();
        self.leave_popup(opened_for, self.notice_focus_fallback())
    }

    /// Focuses the control popup `popup`'s keyboard is on again, as once
    /// its surface has opened.
    #[cfg(target_os = "linux")]
    pub(super) fn refocus_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        self.focus_chrome_popup(popup)
    }

    /// Puts the keyboard on the control popup `popup` is on, or opens on:
    /// the first one, for a popup whose Tab walks what it draws, but for the
    /// phone popover, whose first can change a phone. A popup that opened by
    /// itself leaves the keyboard where it is.
    fn focus_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        if self.chrome_ui.popup_opened_itself {
            return Task::none();
        }
        if popup == Popup::Phone {
            return self.enter_phone_popover();
        }
        if let Some(scope) = popup.focus_scope() {
            return crate::ui_controls::focus_within(scope, crate::ui_controls::FocusStep::First);
        }
        let ring = self.popup_focus_ring(popup);
        self.focus_popup_control(ring)
    }

    /// The control the open popup's keyboard is on.
    #[cfg(test)]
    pub(super) fn focused_popup_control(&self) -> Option<String> {
        let ring = self.popup_focus_ring(self.chrome_ui.popup?);
        ring.get(self.chrome_ui.focus_index)
            .map(|id| id.to_string())
    }

    /// Puts the keyboard on the choice `choice` of the notice about the
    /// device file copy `copy`, while the notices popup or the device
    /// dialog's banner shows it: a choice that replaced its notice took the
    /// control the keyboard was on.
    pub(super) fn focus_device_copy_choice(
        &mut self,
        copy: uuid::Uuid,
        choice: &str,
    ) -> Task<Message> {
        if self.device_ui.open {
            let id = super::device_copy::banner_choice_id(copy, choice);
            return iced::widget::operation::focus(widget::Id::new(id)).map(cosmic::Action::App);
        }
        if self.chrome_ui.popup != Some(Popup::Notices) {
            return Task::none();
        }
        let Some(entry) = self
            .notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::DeviceCopy(copy)))
        else {
            return Task::none();
        };
        let target = notice_device_copy_id(entry.id, choice);
        let ring = self.popup_focus_ring(Popup::Notices);
        let Some(index) = ring.iter().position(|id| *id == target) else {
            return Task::none();
        };
        self.chrome_ui.focus_index = index;
        self.focus_popup_control(ring)
    }

    /// Counts Tab in the notices popup from the control `id`, which the
    /// reader has just pressed.
    pub(super) fn hold_notice_control(&mut self, id: &str) {
        if self.chrome_ui.popup == Some(Popup::Notices)
            && let Some(index) = self
                .popup_focus_ring(Popup::Notices)
                .iter()
                .position(|control| control == id)
        {
            self.chrome_ui.focus_index = index;
        }
    }

    /// Focuses the ring's control at `focus_index`, or its last one when the
    /// ring has shrunk under it.
    fn focus_popup_control(&mut self, ring: Vec<Cow<'static, str>>) -> Task<Message> {
        let Some(last) = ring.len().checked_sub(1) else {
            return Task::none();
        };
        self.chrome_ui.focus_index = self.chrome_ui.focus_index.min(last);
        let id = ring[self.chrome_ui.focus_index].clone();
        iced::widget::operation::focus(widget::Id::new(id))
            .chain(crate::interaction::reveal_focused())
    }

    /// Gives an open popup sole ownership of Tab, and hands it back to the
    /// shell's traversal once the popup is gone or a dialog has taken over.
    pub(super) fn sync_popup_keyboard_nav(&mut self) {
        // Recording a shortcut owns every key, Tab included: the recorder
        // moves focus itself, or the key is the chord being recorded. The
        // palette's results answer Tab by stepping their selection.
        let owned = (self.chrome_ui.is_open()
            || self.chat_picker_owns_keyboard()
            || self.palette_owns_keyboard())
            && !self.modal_is_open();
        match (owned, self.chrome_ui.restore_keyboard_nav) {
            (true, None) => {
                self.chrome_ui.restore_keyboard_nav = Some(self.core.keyboard_nav());
                self.core.set_keyboard_nav(false);
            }
            (false, Some(restore)) => {
                self.chrome_ui.restore_keyboard_nav = None;
                // A close dialog that opened over the popup recorded the
                // popup's suppressed traversal as its own restore point, and
                // it owns Tab now: hand it the reader's real choice instead.
                if !self.adopt_terminal_close_keyboard_nav(restore)
                    && !self.adopt_chat_close_keyboard_nav(restore)
                    && !self.adopt_daemon_health_keyboard_nav(restore)
                    && !self.adopt_automation_approval_keyboard_nav(restore)
                    && !self.adopt_session_recovery_keyboard_nav(restore)
                    && !self.adopt_resume_keyboard_nav(restore)
                    && !self.adopt_settings_reset_keyboard_nav(restore)
                {
                    self.core.set_keyboard_nav(restore);
                }
            }
            _ => {}
        }
    }

    /// Keeps keyboard focus inside the notices popup after a notice leaves
    /// it, on the control that took the dismissed one's place.
    pub(super) fn refocus_notices(&mut self) -> Task<Message> {
        if self.chrome_ui.popup != Some(Popup::Notices) || self.modal_is_open() {
            return Task::none();
        }
        let ring = self.popup_focus_ring(Popup::Notices);
        self.focus_popup_control(ring)
    }

    /// The sidebar row that shows the focused pane `card`, made visible:
    /// the pane's own row wherever the list draws one - the Attention list,
    /// or a project whose checkouts are hidden - otherwise the row of the
    /// channel, checkout or folder the pane is in, revealed in the unfiltered
    /// list. A checkout whose row is hidden leaves its project's.
    pub(super) fn reveal_card_row(&mut self, card: CardId) -> Option<sidebar::SelectionRow> {
        // Unfold only the section that holds the row: a project or In
        // progress folded for other reasons stays as the user left it. A list
        // that draws no pane rows holds none.
        let pane = self
            .sidebar_state
            .attention_card_row(card)
            .map(sidebar::SelectionRow::Card);
        if let Some(row) = pane {
            match sidebar::pane_row_place(
                &self.sidebar_model,
                &self.sidebar_state,
                self.projects_sidebar_mode() == SidebarMode::Compact,
                row,
            ) {
                Some(sidebar::PaneRowPlace::Project(project)) => {
                    self.sidebar_state.expand_project(project);
                }
                Some(sidebar::PaneRowPlace::InProgress) => {
                    self.sidebar_state.unfold_in_progress();
                }
                Some(sidebar::PaneRowPlace::OtherFolders) | None => {}
            }
            if self.visible_sidebar_rows().contains(&row) {
                return Some(row);
            }
            // No project's row can stand in for a pane outside them all.
            if self
                .sidebar_model
                .other_folders
                .iter()
                .any(|other| row == sidebar::SelectionRow::Card(other.id))
            {
                self.sidebar_state.show_every_row();
                return Some(row);
            }
        }
        // A bot's panes are behind its row, which is the project's if it works
        // in one.
        if let Some(id) = self.card_bot_place(card)
            && let Some(project) = self
                .sidebar_model
                .bots
                .iter()
                .find(|bot| bot.id == id)
                .and_then(|bot| bot.project)
        {
            self.sidebar_state.reveal_project(project);
            return Some(sidebar::SelectionRow::Bot(id));
        }
        let destination = self.active_workspace_destination()?;
        let (project, row) = self.sidebar_model.projects.iter().find_map(|project| {
            let row = match destination {
                WorkspaceDestination::Channel(id)
                    if project.channels.iter().any(|channel| channel.id == id) =>
                {
                    sidebar::SelectionRow::Channel(id)
                }
                WorkspaceDestination::Worktree(id)
                    if project.worktrees.iter().any(|worktree| worktree.id == id) =>
                {
                    sidebar::SelectionRow::Worktree(project.id, id)
                }
                WorkspaceDestination::Folder(id) if project.id == id => {
                    sidebar::SelectionRow::Project(id)
                }
                _ => return None,
            };
            Some((project.id, row))
        })?;
        self.sidebar_state.reveal_project(project);
        if let Some(pane) = pane
            && self.visible_sidebar_rows().contains(&pane)
        {
            return Some(pane);
        }
        Some(match row {
            sidebar::SelectionRow::Worktree(..)
                if !self
                    .sidebar_state
                    .worktree_display(project)
                    .shows_checkouts() =>
            {
                sidebar::SelectionRow::Project(project)
            }
            row => row,
        })
    }

    /// [`Self::update_chrome`] for the update loop, which also answers how
    /// much of the workspace projection the action changed. `None` leaves
    /// the update's own choice.
    ///
    /// The pointer crossing the tab strip hovers a tab and then none, twice
    /// per tab it passes. The hovered tab is drawn straight from this state,
    /// and no projection reads it.
    pub(super) fn update_chrome_ui(
        &mut self,
        action: Action,
    ) -> (Task<Message>, Option<Projection>) {
        // The strip's width is read only to reveal a tab or hold its width.
        let projection = matches!(
            action,
            Action::HoverTab(_) | Action::UnhoverTab(_) | Action::TabsMeasured(_)
        )
        .then_some(Projection::Unchanged);
        (self.update_chrome(action), projection)
    }

    /// Gives the keyboard to the rename field, if a rename is open.
    pub(super) fn focus_open_rename(&self) -> Option<Task<Message>> {
        self.chrome_ui.rename.as_ref().map(|_| {
            iced::widget::operation::focus(widget::Id::new(RENAME_INPUT)).map(cosmic::Action::App)
        })
    }

    /// Folds the projects pane to its rail, or unfolds it. The caller saves
    /// it.
    pub(super) fn set_projects_collapsed(&mut self, collapsed: bool) {
        self.chrome_ui.projects_collapsed = collapsed;
        // The list is drawn afresh in its other form, which holds rows of
        // its own once the pointer is over it.
        self.sidebar_state.release_list_hold();
    }

    pub(super) fn update_chrome(&mut self, action: Action) -> Task<Message> {
        // Ending a hover is never refused: a dialog that opens while a tab is
        // hovered would otherwise leave it drawn hovered once it closes. Nor
        // is the strip's width, which its sensor reports only once.
        if self.modal_is_open()
            && !matches!(
                action,
                Action::Close
                    | Action::Dismiss(_)
                    | Action::UnhoverTab(_)
                    | Action::TabsHover(_)
                    | Action::TabsMeasured(_)
            )
        {
            return Task::none();
        }
        if let Action::ShowNoticesFor(card) = &action
            && (self.workspace.focused() != Some(*card)
                || self
                    .chrome_ui
                    .popup
                    .is_some_and(|popup| popup != Popup::Notices))
        {
            return Task::none();
        }
        match action {
            Action::HoverTab(card) => {
                self.chrome_ui.hovered_tab = card;
                self.chrome_ui.hovered_slot =
                    card.and_then(|card| self.workspace.shown().position(|id| id == card));
                Task::none()
            }
            Action::UnhoverTab(card) => {
                if self.chrome_ui.hovered_tab == Some(card) {
                    self.chrome_ui.hovered_tab = None;
                }
                Task::none()
            }
            Action::RenameChannel(id) => {
                let Some(channel) = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                else {
                    return Task::none();
                };
                self.chrome_ui.rename = Some((RenameTarget::Channel(id), channel.title.clone()));
                self.enter_rename()
            }
            Action::RenameProject(id) => {
                let Some(project) = self.sidebar_model.project(id) else {
                    return Task::none();
                };
                self.chrome_ui.rename = Some((RenameTarget::Project(id), project.name.clone()));
                self.enter_rename()
            }
            Action::Rename(id) => {
                let Some(card) = self.card_state(id) else {
                    return Task::none();
                };
                self.chrome_ui.rename = Some((
                    RenameTarget::Pane(id),
                    self.card_display_title(card).to_owned(),
                ));
                self.enter_rename()
            }
            Action::RenameChanged(value) => {
                if let Some((_, draft)) = &mut self.chrome_ui.rename {
                    *draft = value;
                }
                Task::none()
            }
            Action::RenameCancel => self.dismiss_rename(),
            Action::AgentNameRemoved(result) => {
                if let Err(failure) = result {
                    self.status = Some(
                        TransientNotice::error(Raised::Asked, "Couldn't remove the agent's name.")
                            .with_details(failure.cause()),
                    );
                }
                Task::none()
            }
            Action::ProjectRenamed(result) => {
                if let Err(failure) = result {
                    self.status = Some(
                        TransientNotice::error(Raised::Asked, "Couldn't rename the project.")
                            .with_details(failure.cause()),
                    );
                }
                Task::none()
            }
            Action::RenameSubmit => {
                if self.chrome_ui.rename.is_some() && self.refuse_workspace_write() {
                    return Task::none();
                }
                let Some((target, draft)) = self.chrome_ui.rename.as_ref() else {
                    return Task::none();
                };
                let target = *target;
                let Some(title) = normalize_card_name(draft) else {
                    return match target {
                        RenameTarget::Channel(id) if self.channel_has_given_name(id) => {
                            self.use_automatic_channel_name(id)
                        }
                        RenameTarget::Pane(id) if self.chrome_ui.user_titles.contains_key(&id) => {
                            self.use_automatic_pane_name(id)
                        }
                        // Only an agent named it: clearing removes that name.
                        target if self.agent_name(target).is_some() => {
                            self.remove_agent_name(target)
                        }
                        RenameTarget::Project(id) => match self.project_folder_name(id) {
                            Some(folder) => self.rename_project(id, folder),
                            None => Task::none(),
                        },
                        RenameTarget::Channel(_) | RenameTarget::Pane(_) => Task::none(),
                    };
                };
                if let RenameTarget::Project(id) = target {
                    return self.rename_project(id, title);
                }
                // Submitting the agent's name as the field opened with it
                // makes it the person's, which no agent then changes.
                let restore = self.dismiss_rename();
                let id = match target {
                    RenameTarget::Pane(id) => id,
                    RenameTarget::Channel(id) => {
                        if let Some(channel) = Arc::make_mut(&mut self.durable)
                            .channels
                            .iter_mut()
                            .find(|channel| channel.id == id)
                        {
                            channel.title = title.clone();
                            channel.title_source = crate::model::ChannelTitleSource::Manual;
                        }
                        self.publish_model_edit(
                            crate::workspace_model::ModelEdit::RetitleChannel { id, title },
                        );
                        self.refresh_sidebar_channels();
                        self.persist();
                        return restore;
                    }
                    RenameTarget::Project(_) => unreachable!("asked of the daemon above"),
                };
                // The card keeps its own title, which clearing the name shows.
                self.chrome_ui.user_titles.insert(id, title.clone());
                let presentation = self
                    .card_state(id)
                    .map(|card| self.card_display_title(card).to_owned())
                    .unwrap_or(title);
                let _ = self.workspace.rename_card(id, presentation);
                self.refresh_attention_card_rows();
                self.persist();
                restore.chain(self.save_settings_task(false))
            }
            Action::CloseOthers(id) | Action::CloseToRight(id) => {
                let to_right = matches!(action, Action::CloseToRight(_));
                let order: Vec<_> = self.workspace.shown().collect();
                let index = order
                    .iter()
                    .position(|candidate| *candidate == id)
                    .unwrap_or(order.len());
                self.chrome_ui.closing_group = order
                    .into_iter()
                    .enumerate()
                    .filter(|(position, candidate)| {
                        *candidate != id && (!to_right || *position > index)
                    })
                    .map(|(_, id)| id)
                    .collect();
                let dirty = self
                    .chrome_ui
                    .closing_group
                    .iter()
                    .copied()
                    .filter(|id| {
                        self.cards
                            .get(id)
                            .is_some_and(CardRuntime::blocks_navigation)
                    })
                    .collect();
                self.begin_dirty_close(DirtyCloseIntent::PaneGroup, dirty)
            }
            Action::Clone(id) => {
                let focus = self.dispatch(Message::FocusCard(id));
                if self.workspace.focused() == Some(id) {
                    Task::batch([focus, self.clone_focused_pane()])
                } else {
                    focus
                }
            }
            Action::CopyPath(id) => self.pane_path(id).map_or_else(Task::none, |path| {
                chat_ui::copy_saying(path.display().to_string(), "Copied path")
            }),
            Action::CopyCommand(command) => chat_ui::copy_saying(command, "Copied command"),
            Action::Reveal(id) => {
                let was_collapsed = self.chrome_ui.projects_collapsed;
                self.chrome_ui.projects_collapsed = false;
                // A whole update rather than a dispatch: the row to reveal is
                // found in the sidebar as projecting the new focus leaves it.
                let focus = self.update(Message::FocusCard(id));
                if self.workspace.focused() != Some(id) {
                    self.chrome_ui.projects_collapsed = was_collapsed;
                    return focus;
                }
                self.synchronize_sidebar_selection();
                // Unfolding the sidebar to the row changes only the window's
                // view, which lives in its settings; the focus move saves
                // the workspace with the navigation burst.
                let row = if let Some(bot) = self.card_bot_place(id) {
                    if !self.sidebar_state.bot_mode() {
                        self.sidebar_state.show_every_row();
                    }
                    Some(sidebar::bot_row_focus_id(bot))
                } else {
                    self.reveal_card_row(id)
                        .map(sidebar::selection_row_focus_id)
                };
                let reveal = row.map_or_else(Task::none, |row| {
                    sidebar::focus_and_reveal(row).map(cosmic::Action::App)
                });
                Task::batch([focus, reveal, self.save_settings_task(false)])
            }
            // Whether the projects sidebar is folded belongs to the window's
            // view, saved with its settings, not to the workspace.
            Action::ToggleProjects => {
                self.set_projects_collapsed(!self.chrome_ui.projects_collapsed);
                self.save_settings_task(false)
            }
            Action::NoticeVisible(id) => {
                if self.chrome_ui.popup == Some(Popup::Notices)
                    && self.refresh_ui.focused
                    && !self.modal_is_open()
                {
                    self.acknowledge_notices(Some(id))
                } else {
                    Task::none()
                }
            }
            Action::ToggleNewTab
            | Action::ToggleOverflow
            | Action::ToggleNotices
            | Action::ToggleUpdate
            | Action::ShowNoticesFor(_) => {
                let popup = if matches!(action, Action::ToggleNewTab) {
                    Popup::NewTab
                } else if matches!(action, Action::ToggleOverflow) {
                    if !self.titlebar_overflow_folded() {
                        return Task::none();
                    }
                    Popup::TitleBarOverflow
                } else if matches!(action, Action::ToggleUpdate) {
                    if self.idle_wait().is_none() {
                        return Task::none();
                    }
                    Popup::Update
                } else {
                    Popup::Notices
                };
                if self.chrome_ui.popup == Some(popup) {
                    if matches!(action, Action::ShowNoticesFor(_)) {
                        return Task::none();
                    }
                    // Its own control closes it, as Escape does.
                    return self.update_chrome(Action::Dismiss(popup.opener()));
                }
                let task = self.open_chrome_popup(popup);
                // Notices shown for a pane return to the pane, where the
                // keyboard was.
                if let Action::ShowNoticesFor(card) = action {
                    self.chrome_ui.note_opened_for(popup, card);
                }
                task
            }
            Action::Close => {
                self.chrome_ui.close();
                Task::none()
            }
            Action::Dismiss(opener) => {
                let opened_itself = self.chrome_ui.popup_opened_itself();
                let popup = self.chrome_ui.popup;
                let opened_for = self.popup_opened_for();
                self.chrome_ui.close();
                // It never took the keyboard, so has none to give back.
                if opened_itself {
                    return Task::none();
                }
                if popup.is_none() {
                    return Task::none();
                }
                self.leave_popup(opened_for, opener)
            }
            Action::Launch(kind) => {
                self.chrome_ui.close();
                match kind {
                    NewTab::Terminal => cosmic::task::message(Message::NewTerminal),
                    NewTab::Thread => self.new_native_thread(),
                    NewTab::Resume => self.update_resume(resume_ui::Action::Open),
                    NewTab::Browser => cosmic::task::message(Message::NewBrowser),
                    NewTab::Editor => cosmic::task::message(Message::NewEditor),
                }
            }
            Action::RunOverflow(command) => {
                let opened_for = self.popup_opened_for();
                self.chrome_ui.close();
                match command {
                    OverflowCommand::AddSlot => {
                        cosmic::task::message(Message::Slots(slots::Action::Pick(slots::Pick::Add)))
                    }
                    OverflowCommand::ToggleWorkspace => {
                        cosmic::task::message(Message::Slots(slots::Action::Toggle))
                    }
                    OverflowCommand::ToggleInspectors => Task::batch([
                        self.leave_popup(opened_for, Popup::TitleBarOverflow.opener()),
                        cosmic::task::message(Message::RunCommand(
                            workspace_widget::GlobalShortcut::ToggleAllInspectors,
                        )),
                    ]),
                    OverflowCommand::Commands => cosmic::task::message(Message::RunCommand(
                        workspace_widget::GlobalShortcut::RunSavedCommand,
                    )),
                    OverflowCommand::Candidates => cosmic::task::message(Message::RunCommand(
                        workspace_widget::GlobalShortcut::OpenCandidates,
                    )),
                }
            }
            Action::TabsScrolled(offset) => {
                self.chrome_ui.tabs_offset = offset;
                Task::none()
            }
            Action::TabsMeasured(width) => {
                if self
                    .chrome_ui
                    .tabs_strip_width
                    .is_none_or(|known| (known - width).abs() >= 0.5)
                {
                    self.chrome_ui.tabs_strip_width = Some(width);
                    self.refresh_tabs_hold();
                }
                Task::none()
            }
            Action::TabsHover(over) => {
                if !over {
                    self.chrome_ui.tabs_hold.release();
                    // Off the strip, no tab is under the pointer, whichever
                    // tab its last report named.
                    self.chrome_ui.hovered_tab = None;
                    self.chrome_ui.hovered_slot = None;
                } else if !self.tabs_held() {
                    // Taken on arrival, and afresh once the strip shows a
                    // tab the hold did not, at the width it made room at.
                    let (available, width) = self.live_tab_strip_geometry();
                    self.chrome_ui
                        .tabs_hold
                        .take(crate::interaction::hover_hold::HeldWidth::new(
                            width,
                            available,
                            self.workspace.shown(),
                        ));
                }
                Task::none()
            }
        }
    }

    /// The chord a tooltip shows for `action`: the first that runs it from the
    /// pane in focus.
    fn shortcut_here(&self, action: workspace_widget::GlobalShortcut) -> Option<String> {
        workspace_widget::shortcut_keys_in(
            action,
            &self.settings.keyboard_shortcuts,
            self.focused_pane(),
        )
        .first()
        .cloned()
    }

    fn new_tab_control(&self) -> Element<'_, Message> {
        let enabled = !self.modal_is_open();
        let control = command(
            Icon::Plus,
            crate::interaction::RichTip::new(if self.slots_shown() {
                "New pane in slot"
            } else {
                "New tab"
            })
            .rows(
                [
                    ("Chat", workspace_widget::GlobalShortcut::NewThread),
                    ("Terminal", workspace_widget::GlobalShortcut::NewTerminal),
                    ("Editor", workspace_widget::GlobalShortcut::NewEditor),
                ]
                .into_iter()
                .filter_map(|(label, action)| {
                    self.shortcut_here(action)
                        .map(|chord| crate::interaction::TipRow::shortcut(label, chord))
                }),
            ),
            widget::Id::new(TOOLBAR_FOCUS_ID),
            enabled.then_some(Message::ChromeUi(Action::ToggleNewTab)),
        );
        self.chrome_popover(
            Popup::NewTab,
            control,
            self.chrome_ui.popup == Some(Popup::NewTab) && enabled,
        )
    }

    /// `anchor` with chrome popup `popup` beside it while `open`: drawn as
    /// a surface of its own where the window system has them, so a browser
    /// page beside it stays in view, and in the window otherwise.
    pub(super) fn chrome_popover<'a>(
        &'a self,
        popup: Popup,
        anchor: impl Into<Element<'a, Message>>,
        open: bool,
    ) -> Element<'a, Message> {
        #[cfg(target_os = "linux")]
        if super::chrome_popup::surfaces() {
            return crate::ui_controls::surface_popover(
                anchor,
                // A dialog's surface takes the popup's place while it is
                // open; the popup is placed again once it closes.
                (open && !self.window_layer_open()).then(|| {
                    Box::new(move |at| {
                        Message::ChromePopup(super::chrome_popup::Action::Placed(
                            super::chrome_popup::Shows::Popup(popup),
                            at,
                        ))
                    }) as Box<dyn Fn(iced::Rectangle) -> Message>
                }),
                popup.close(),
            );
        }
        let position = if popup.opens_above() {
            widget::popover::Position::Top
        } else {
            widget::popover::Position::Bottom
        };
        let content = open.then(|| self.chrome_popup_content(popup));
        if popup.scrolls() {
            crate::ui_controls::scrolling_popover(
                anchor,
                content,
                position,
                self.popup_close(popup),
            )
        } else {
            crate::ui_controls::popover(anchor, content, position, self.popup_close(popup))
        }
    }

    /// How popup `popup` closes: see [`Popup::close`]. One that opened by
    /// itself answers Escape only from inside, as it never took the
    /// keyboard: the key is still for wherever the reader is, such as a
    /// terminal.
    pub(super) fn popup_close(&self, popup: Popup) -> crate::ui_controls::Close<Message> {
        let close = popup.close();
        if self.chrome_ui.popup == Some(popup) && self.chrome_ui.popup_opened_itself {
            close.only_from_inside()
        } else {
            close
        }
    }

    /// The pane the open popup returns the keyboard to, where it was opened
    /// for one that is still shown.
    pub(super) fn popup_opened_for(&self) -> Option<CardId> {
        self.chrome_ui.opened_for.filter(|card| {
            self.quick_chat.shown_card() == Some(*card)
                || self.page_box_on_screen(*card)
                || self.workspace.shown().any(|shown| shown == *card)
        })
    }

    /// Gives the keyboard back once a popup is dismissed: to the pane it was
    /// opened for, else to the control `opener` it was opened from.
    pub(super) fn leave_popup(
        &mut self,
        opened_for: Option<CardId>,
        opener: widget::Id,
    ) -> Task<Message> {
        match opened_for {
            Some(card) => self.focus_pane_keyboard(card),
            None => crate::ui_controls::return_focus(opener).map(cosmic::Action::App),
        }
    }

    /// Opens chrome popup `popup` in place of any other, with the keyboard
    /// on the control it opens on.
    pub(super) fn open_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        // The palette or a rename in a surface of its own holds the one
        // popup surface and the keyboard, which stays in it.
        #[cfg(target_os = "linux")]
        if self.window_overlay_holds_surface() {
            return self.refocus_window_overlay();
        }
        // One that opened by itself becomes the reader's, keyboard and all.
        let adopted = self.chrome_ui.popup == Some(popup) && self.chrome_ui.popup_opened_itself;
        // Going between an account and the list of them stays in one popup.
        let opened_for = self
            .chrome_ui
            .opened_for
            .filter(|_| self.chrome_ui.popup == Some(popup));
        self.chrome_ui.close();
        self.chrome_ui.popup = Some(popup);
        self.chrome_ui.opened_for = opened_for;
        #[cfg(target_os = "linux")]
        let adopted = if adopted {
            self.adopt_chrome_popup_surface(popup)
        } else {
            Task::none()
        };
        #[cfg(not(target_os = "linux"))]
        let _ = adopted;
        // The notices popup opens on its close control, which is not the
        // first stop when "Dismiss all" precedes it.
        let ring = self.popup_focus_ring(popup);
        self.chrome_ui.focus_index = match popup {
            Popup::NewTab
            | Popup::TitleBarOverflow
            | Popup::Device
            | Popup::Phone
            | Popup::Accounts(_) => 0,
            Popup::Notices => ring
                .iter()
                .position(|id| id == NOTICES_CLOSE_ID)
                .unwrap_or_default(),
            // Opens on its way forward; Enter would only review it.
            Popup::Update => ring
                .iter()
                .position(|id| id == super::update_ui::WAITING_NOW_ID)
                .unwrap_or_default(),
        };
        let focus = self.focus_chrome_popup(popup);
        #[cfg(target_os = "linux")]
        let focus = adopted.chain(focus);
        focus
    }

    /// Opens chrome popup `popup` by itself, for something that arrived
    /// rather than for the reader's asking, leaving the keyboard where it
    /// is: only while no other popup, overlay or dialog is open, which the
    /// reader is in.
    pub(super) fn open_chrome_popup_by_itself(&mut self, popup: Popup) -> bool {
        if self.chrome_ui.popup.is_some()
            || self.chrome_ui.is_open()
            || self.modal_is_open()
            || self.chat_picker_is_open()
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        if self.window_overlay_holds_surface() {
            return false;
        }
        if self.palette.is_open() {
            return false;
        }
        self.chrome_ui.popup = Some(popup);
        self.chrome_ui.popup_opened_itself = true;
        self.chrome_ui.focus_index = 0;
        true
    }

    /// What chrome popup `popup` shows.
    pub(super) fn chrome_popup_content(&self, popup: Popup) -> Element<'_, Message> {
        match popup {
            Popup::NewTab => widget::container(self.new_tab_menu())
                .id(Popup::NewTab
                    .focus_scope()
                    .expect("the new-tab menu has a scope"))
                .into(),
            Popup::TitleBarOverflow => widget::container(self.titlebar_overflow_menu())
                .id(Popup::TitleBarOverflow
                    .focus_scope()
                    .expect("the title bar overflow menu has a scope"))
                .into(),
            Popup::Notices => self.notices_list(),
            Popup::Update => self.idle_wait().map_or_else(
                || iced::widget::Space::new().into(),
                |wait| self.waiting_popover(&wait),
            ),
            Popup::Device => widget::container(self.device_popover())
                .id(Popup::Device
                    .focus_scope()
                    .expect("the device chooser has a scope"))
                .into(),
            Popup::Phone => widget::container(self.phone_popover_body())
                .id(Popup::Phone
                    .focus_scope()
                    .expect("the phone popover has a scope"))
                .into(),
            Popup::Accounts(_) => widget::container(self.account_popover_content())
                .id(popup.focus_scope().expect("the accounts popup has a scope"))
                .into(),
        }
    }

    /// Where a new terminal starts, described for the new-tab menu: the folder
    /// or worktree it will open in, or the home folder when it opens there.
    pub(super) fn new_tab_terminal_description(&self) -> Cow<'static, str> {
        let directory = self
            .terminal_directory()
            .unwrap_or_else(|| STARTING_DIRECTORY.clone());
        if crate::ui_controls::home_folder().is_some_and(|home| directory.as_path() == home) {
            if crate::device::is_remote() {
                Cow::Borrowed("Shell in the home folder")
            } else {
                Cow::Borrowed("Shell in your home folder")
            }
        } else {
            Cow::Owned(format!("Shell in {}", directory_label(&directory)))
        }
    }

    /// The new-tab menu's content: a heading and a row for each kind of tab.
    pub(super) fn new_tab_menu(&self) -> Element<'_, Message> {
        // Read once: each row says where it would open, so choosing it is
        // never a surprise, or else what the person has to do first.
        let terminal = self.new_tab_terminal_description();
        let editor = self.editor_worktree().map(|key| {
            format!(
                "Browse and edit files in {}",
                directory_label(&key.canonical_path)
            )
        });
        let tip = |action| {
            crate::interaction::RichTip::new(workspace_widget::shortcut_descriptor(action).label)
                .shortcut_maybe(self.shortcut_here(action))
        };
        let items = new_tab_choices().map(|(label, kind, id)| {
            let icon = match kind {
                NewTab::Terminal => Icon::Terminal.handle(),
                NewTab::Thread | NewTab::Resume => Icon::Chat.handle(),
                NewTab::Browser => Icon::Browser.handle(),
                NewTab::Editor => Icon::TextFile.handle(),
            };
            let description: Cow<'static, str> = match kind {
                // Threads choose their model in the composer; backend details are automatic.
                NewTab::Thread => Cow::Borrowed("Choose a model and start a chat"),
                NewTab::Resume => {
                    Cow::Borrowed("Pick up an earlier chat in this project or another")
                }
                NewTab::Terminal => terminal.clone(),
                NewTab::Editor => match &editor {
                    Some(description) => Cow::Owned(description.clone()),
                    None => {
                        let reason = self.editor_unavailable_reason();
                        return crate::interaction::disabled_tooltip(
                            crate::ui_controls::popover_item_unavailable(icon, label, reason)
                                .id(widget::Id::new(id)),
                            tip(workspace_widget::GlobalShortcut::NewEditor).note(reason),
                        );
                    }
                },
                NewTab::Browser => Cow::Borrowed("Open a browser tab"),
            };
            let tooltip: crate::interaction::TipBody<'_> = match kind {
                NewTab::Thread => tip(workspace_widget::GlobalShortcut::NewThread).into(),
                NewTab::Terminal => tip(workspace_widget::GlobalShortcut::NewTerminal).into(),
                NewTab::Editor => tip(workspace_widget::GlobalShortcut::NewEditor).into(),
                NewTab::Browser | NewTab::Resume => description.clone().into(),
            };
            crate::interaction::tooltip(
                crate::ui_controls::popover_item(
                    icon,
                    label,
                    description,
                    Message::ChromeUi(Action::Launch(kind)),
                )
                .id(widget::Id::new(id)),
                tooltip,
            )
        });
        widget::column::with_children(vec![
            // On the items' icon column.
            widget::container(design::heading("New tab"))
                .padding([space::XS + space::XXS, space::S])
                .into(),
            crate::design::horizontal_rule(),
            crate::ui_controls::pointer_moves_focus(
                widget::column::with_children(items).spacing(space::XXS),
            ),
        ])
        .spacing(space::XS + space::XXS)
        .width(design::COMMAND_POPOVER_WIDTH)
        .into()
    }

    fn has_chrome_notices(&self) -> bool {
        !self.notices.is_empty()
            || self.has_terminal_save_notices()
            || self.has_close_failure_notices()
            || self.unsettled_stop_severity().is_some()
            || self.has_refused_view_seeds()
            || self
                .save_health
                .as_ref()
                .is_some_and(SaveHealthState::is_visible)
    }

    /// Wakes the shell when the earliest confirmation is due to retire, and
    /// never otherwise: with nothing waiting to retire, or the countdown
    /// paused, there is no timer.
    pub(super) fn notice_expiry_subscription(&self) -> Subscription<Message> {
        self.notices
            .next_expiry()
            .map_or_else(Subscription::none, |deadline| {
                Subscription::run_with(NoticeExpiry(deadline), notice_expiry_stream)
            })
    }

    /// Confirmations count down only while someone could be reading them as
    /// they appear: with the main window in the foreground and the notices
    /// closed. While the notices are open, or the pointer or the keyboard is
    /// on the status bar's answer, nothing retires, so none vanishes from
    /// under either; and a confirmation raised behind another window is still
    /// there when the user returns.
    /// Either way the countdown carries on from where it stopped.
    pub(super) fn sync_notice_countdown(&mut self) {
        let now = Instant::now();
        if self.refresh_ui.focused
            && self.chrome_ui.popup != Some(Popup::Notices)
            && !self.notice_row.is_attended()
        {
            self.notices.resume(now);
        } else {
            self.notices.pause(now);
        }
    }

    /// The notices control goes with the last notice, whatever removed it:
    /// a confirmation retiring, a dismissal, a success resolving a failure,
    /// a pane closing. Holding the keyboard, it would take the keyboard with
    /// it. So it stays until the widget operation conditionally hands focus
    /// to the inspector toggle beside it. The cleanup reply never moves focus.
    /// `before` is the control's severity before this update, if it showed.
    ///
    /// With the notices open, `reconcile_notice_popup` closes them and moves
    /// focus the same way.
    pub(super) fn retire_notice_control(
        &mut self,
        before: Option<NoticeSeverity>,
    ) -> Task<Message> {
        let Some(severity) = before else {
            return Task::none();
        };
        if self.has_chrome_notices()
            || self.chrome_ui.popup == Some(Popup::Notices)
            || self.chrome_ui.retiring_notice_control.is_some()
        {
            return Task::none();
        }
        self.chrome_ui.retiring_notice_control = Some(severity);
        // Collect even an empty operation outcome so an absent control still
        // retires. Focus is settled in the widget tree, never by this reply.
        iced::runtime::task::widget(RetireNoticeFocus {
            source: widget::Id::new(NOTICES_CONTROL_ID),
            marker: widget::Id::new(RETIRING_NOTICES_ID),
            target: self.notice_focus_fallback(),
            retiring: false,
            focused: false,
            target_present: false,
        })
        .collect()
        .map(|_| cosmic::Action::App(Message::NoticeControlRetired))
    }

    /// Where focus lands when the notices control it was on goes away: the
    /// focused pane's inspector toggle, the nearest control below the header,
    /// or, on a page without an inspector, the pane's title, or, with no pane
    /// open, the toolbar.
    fn notice_focus_fallback(&self) -> widget::Id {
        self.workspace.focused().map_or_else(
            || widget::Id::new(TOOLBAR_FOCUS_ID),
            |card| {
                if self.pane_has_inspector(card) {
                    card_control_id(card, "inspector.toggle")
                } else {
                    self.card_header_widget_id(card)
                }
            },
        )
    }

    pub(super) fn notice_control_retired(&mut self) -> Task<Message> {
        self.chrome_ui.retiring_notice_control = None;
        Task::none()
    }

    pub(super) fn refocus_after_terminal_save(&mut self, card: CardId) -> Task<Message> {
        if self.chrome_ui.popup == Some(Popup::Notices) && !self.has_chrome_notices() {
            self.chrome_ui.close();
        }
        if self.card_holds_keyboard(card) {
            self.focus_pane_keyboard(card)
        } else {
            Task::none()
        }
    }

    pub(super) fn reconcile_notice_popup(&mut self) -> Task<Message> {
        if self.chrome_ui.popup == Some(Popup::Notices) && !self.has_chrome_notices() {
            self.chrome_ui.close();
            iced::widget::operation::focus(self.notice_focus_fallback()).map(cosmic::Action::App)
        } else {
            Task::none()
        }
    }

    /// The severity the notices control shows, or `None` when there is no
    /// control because there is nothing to show.
    pub(super) fn notice_control_severity(&self) -> Option<NoticeSeverity> {
        if !self.has_chrome_notices() {
            return None;
        }
        // The anchor must carry the actual severity. Collapsing it to a binary
        // `error` flag rendered a completed pull request as an amber warning
        // triangle labelled "Notices", and `NoticeSeverity`
        // already owns the per-severity glyph.
        let health_severity = self.save_health.as_ref().and_then(|health| {
            (matches!(
                health.health,
                SessionSaveHealth::RetryExhausted { .. } | SessionSaveHealth::WriterUnavailable
            ) || !health.quarantined.is_empty())
            .then_some(NoticeSeverity::Error)
        });
        // From the log, not `self.status`: `update` drains that slot into the
        // log on every message, so reading it here would almost always see
        // `None` and fall back to a warning glyph for an error.
        let seed_severity = self
            .has_refused_view_seeds()
            .then_some(NoticeSeverity::Warning)
            .max(self.unsettled_stop_severity());
        let recorded_severity = self
            .notices
            .severity()
            .max(health_severity)
            .max(seed_severity)
            .max(
                (self.has_terminal_save_notices() || self.has_close_failure_notices())
                    .then_some(NoticeSeverity::Error),
            );
        Some(recorded_severity.unwrap_or(NoticeSeverity::Warning))
    }

    fn header_controls(&self) -> Element<'_, Message> {
        widget::row::with_children(
            self.all_inspectors_control()
                .into_iter()
                .chain([self.commands_control(), self.candidates_control()])
                .chain(self.notice_control()),
        )
        .spacing(space::XXS)
        .into()
    }

    /// Opens the palette on the saved commands, and says so while it shows
    /// them.
    fn commands_control(&self) -> Element<'_, Message> {
        let label = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::RunSavedCommand,
            &self.settings.keyboard_shortcuts,
            "Saved commands",
        );
        crate::ui_controls::icon_button(Icon::Command, label)
            .id(widget::Id::new("commands.control"))
            .selected(self.palette_shows_commands())
            .on_press_maybe((!self.modal_is_open()).then_some(Message::RunCommand(
                workspace_widget::GlobalShortcut::RunSavedCommand,
            )))
            .into()
    }

    /// Opens the work there is to go through, and says so while it is the pane
    /// in focus. Candidates leads to the pull requests that wait for the user's
    /// review, and its control counts them.
    pub(super) fn candidates_control(&self) -> Element<'_, Message> {
        let reviews = self.review_requests_waiting();
        let name = match reviews {
            0 => Cow::Borrowed("Candidates"),
            1 => Cow::Borrowed("Candidates, 1 pull request needs your review"),
            count => Cow::Owned(format!(
                "Candidates, {count} pull requests need your review"
            )),
        };
        let label = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::OpenCandidates,
            &self.settings.keyboard_shortcuts,
            name,
        )
        .note("Your pull requests and branches in progress");
        crate::ui_controls::counted(
            crate::ui_controls::icon_button(Icon::DraftPullRequest, label)
                .id(widget::Id::new("candidates.control"))
                .selected(self.work_card_focused())
                .on_press_maybe((!self.modal_is_open()).then_some(Message::RunCommand(
                    workspace_widget::GlobalShortcut::OpenCandidates,
                ))),
            reviews,
        )
    }

    /// Open pull requests across the projects whose review is requested of
    /// the user.
    fn review_requests_waiting(&self) -> usize {
        self.sidebar_model
            .projects
            .iter()
            .map(|project| project.reviews_requested())
            .sum()
    }

    fn notice_control(&self) -> Option<Element<'_, Message>> {
        let severity = self
            .notice_control_severity()
            .or(self.chrome_ui.retiring_notice_control)?;
        let label = match severity {
            NoticeSeverity::Success => "Notices: done",
            NoticeSeverity::News => "Notices: something new",
            NoticeSeverity::Progress => "Notices: in progress",
            NoticeSeverity::Warning => "Notices: needs attention",
            NoticeSeverity::Error => "Notices: something failed",
        };
        let tone = match severity {
            NoticeSeverity::Success => design::success_color,
            NoticeSeverity::News => design::muted_color,
            NoticeSeverity::Progress => design::activity_color,
            NoticeSeverity::Warning => design::warning_color,
            NoticeSeverity::Error => design::destructive_color,
        };
        let enabled = !self.modal_is_open();
        // Work under way turns rather than showing a check before it is done.
        let control = match severity.icon() {
            Some(icon) => crate::ui_controls::icon_button(icon, label),
            None => crate::ui_controls::activity_button(tone, label),
        }
        .selected(self.chrome_ui.popup == Some(Popup::Notices))
        .on_press_maybe(enabled.then_some(Message::ChromeUi(Action::ToggleNotices)))
        .id(widget::Id::new(NOTICES_CONTROL_ID))
        .tone(design::Tone::Themed(tone));
        let open = self.chrome_ui.popup == Some(Popup::Notices) && !self.modal_is_open();
        Some(self.chrome_popover(
            Popup::Notices,
            // Keep the wrapper and button shape stable through retirement so
            // their focus state survives. Only a still-retiring control with
            // no newer keyboard layer advertises the handoff marker.
            widget::container(control).id(widget::Id::new(
                if self.chrome_ui.retiring_notice_control.is_some()
                    && !self.has_chrome_notices()
                    && !self.modal_is_open()
                    && !self.palette.is_open()
                    && self.chrome_ui.popup.is_none()
                    && self.chrome_ui.rename.is_none()
                {
                    RETIRING_NOTICES_ID
                } else {
                    "chrome.notices.anchor"
                },
            )),
            open,
        ))
    }

    /// Whether what a notice offers and its details go under its Dismiss,
    /// across the notice's whole width.
    pub(super) fn notice_has_footer(&self, entry: &LoggedNotice) -> bool {
        super::command_text::trailing_command(&entry.notice.message).is_some()
            || matches!(
                &entry.notice.key,
                Some(NoticeKey::UpdateVerification(job_id))
                    if !self.update_notice_focus_ids(entry.id, job_id).is_empty()
            )
    }

    /// The Notices popup's content: the heading with its
    /// controls, over the notices, newest first.
    pub(super) fn notices_list(&self) -> Element<'_, Message> {
        let mut notices = Vec::with_capacity(self.notices.len() + 1);
        notices.extend(self.terminal_save_notice_views());
        notices.extend(self.stop_notices().into_iter().map(|(id, notice)| {
            let source = Source::Stop(id);
            notice.view(source, self.chrome_ui.notice_details.open(source))
        }));
        let listed = self.listed_notices();
        let dismissible = !listed.is_empty();
        for listed in listed {
            let entry = match listed {
                Listed::One(entry) => entry,
                Listed::Joined(joined) => {
                    notices.push(self.joined_notices_view(&joined));
                    continue;
                }
            };
            let trailing = super::command_text::trailing_command(&entry.notice.message);
            let mut lines = Vec::new();
            // A closing command takes the notice's whole width, under
            // its Dismiss, with the details after it.
            match &trailing {
                Some(trailing) => {
                    if let Some(prose) = &trailing.prose {
                        lines.push(super::notice_body(prose.clone()));
                    }
                }
                None => lines.push(super::notice_body(&entry.notice.message)),
            }
            let mut extra = Vec::new();
            extra.extend(actions_view(self.entry_actions(entry)));
            if let Some(NoticeKey::UpdateVerification(job_id)) = &entry.notice.key {
                extra.extend(self.update_notice_disclosure_views(entry.id, job_id));
            }
            if let Some(trailing) = &trailing {
                extra.push(super::notice_command(
                    trailing.command,
                    widget::Id::new(notice_copy_id(entry.id)),
                ));
            }
            if let Some(details) = &entry.notice.details {
                let source = Source::Logged(entry.id);
                extra.extend(super::notice_details::view(
                    source,
                    details,
                    self.chrome_ui.notice_details.open(source),
                ));
            }
            if entry.repeats > 1 {
                extra.push(super::notice_detail(format!(
                    "Repeated {} times",
                    entry.repeats
                )));
            }
            let footer = if self.notice_has_footer(entry) {
                Some(
                    widget::column::with_children(std::mem::take(&mut extra))
                        .spacing(space::XS)
                        .into(),
                )
            } else {
                lines.append(&mut extra);
                None
            };
            let body: Element<'_, Message> = if lines.len() == 1 {
                lines.pop().expect("one line")
            } else {
                widget::column::with_children(lines)
                    .spacing(space::XS)
                    .width(Length::Fill)
                    .into()
            };
            let body = if let Some(daemon_id) = entry.notice.daemon_notice_id {
                let unread = !self.notification_ui.is_acknowledged(daemon_id)
                    && self
                        .notification_ui
                        .snapshot
                        .notices
                        .iter()
                        .any(|notice| notice.id == daemon_id && !notice.acknowledged);
                notice_visibility::observe(
                    body,
                    entry.id,
                    self.refresh_ui.focused && unread && !self.modal_is_open(),
                )
            } else if let Some((worktree, fingerprint)) =
                entry.notice.merged_worktree_acknowledgement()
            {
                let unread = self
                    .project_ui
                    .acknowledged_merged_worktree_notices
                    .get(&worktree)
                    .map(String::as_str)
                    != Some(fingerprint);
                notice_visibility::observe(
                    body,
                    entry.id,
                    self.refresh_ui.focused && unread && !self.modal_is_open(),
                )
            } else if entry.notice.key == Some(super::NoticeKey::DiskNearlyFull) {
                notice_visibility::observe(
                    body,
                    entry.id,
                    self.refresh_ui.focused
                        && !self.device_ui.disk_notice.seen
                        && !self.modal_is_open(),
                )
            } else {
                body
            };
            notices.push(super::notice_surface_with_footer(
                entry.notice.severity,
                body,
                Some(super::notice_surface_quiet_action(
                    "Dismiss",
                    "Dismiss notice",
                    widget::Id::new(notice_dismiss_id(entry.id)),
                    Message::DismissNotice(entry.id),
                )),
                footer,
            ));
        }
        if let Some(health) = &self.save_health {
            notices.extend(save_health_views(
                health,
                |card| {
                    self.card_state(card)
                        .map(|card| self.card_display_title(card))
                },
                self.session_recovery_action(),
                self.is_reopening_window(),
            ));
        }
        notices.extend(self.refused_view_seeds_notice());
        let mut heading_children = vec![design::heading("Notices").width(Length::Fill).into()];
        // Persistent save health resolves through saving, like the
        // session writer's notice; Dismiss all applies to the log.
        if dismissible {
            heading_children.push(
                crate::ui_controls::button::quiet("Dismiss all")
                    .id(widget::Id::new(NOTICES_DISMISS_ALL_ID))
                    .name("Dismiss every notice")
                    .on_press(Message::DismissAllNotices)
                    .into(),
            );
        }
        heading_children.push(command(
            Icon::Close,
            "Close notices",
            widget::Id::new(NOTICES_CLOSE_ID),
            Some(Popup::Notices.close().dismiss()),
        ));
        let heading = widget::row::with_children(heading_children)
            .align_y(Alignment::Center)
            .spacing(space::S);
        widget::container(crate::ui_controls::popover_parts(
            widget::column::with_children(vec![
                crate::ui_controls::popover_part(heading, NOTICES_INSET),
                crate::ui_controls::popover_list(
                    widget::column::with_children(notices).spacing(space::M),
                    widget::Id::new("chrome.notices.list"),
                    NOTICES_CEILING,
                    NOTICES_INSET,
                ),
            ])
            .spacing(space::S),
            NOTICES_WIDTH,
            NOTICES_INSET,
        ))
        .max_height(NOTICES_CEILING)
        .into()
    }

    fn native_header<'a>(
        &'a self,
        start: Element<'a, Message>,
        end: Option<Element<'a, Message>>,
        window_controls: bool,
    ) -> Element<'a, Message> {
        let focused = self
            .core
            .focus_chain()
            .iter()
            .any(|id| Some(*id) == self.core.main_window_id());
        let leading_controls =
            self.window_controls_reach(crate::sidebar::WindowControlsEdge::Leading);
        let mut header = widget::header_bar()
            .density(cosmic::cosmic_theme::Density::Compact)
            .focused(focused)
            .maximized(self.core.window.is_maximized)
            .sharp_corners(self.window_corners_sharp())
            .start(start)
            .on_drag(Message::NativeWindowAction(cosmic::app::Action::Drag))
            .on_double_click(Message::NativeWindowAction(cosmic::app::Action::Maximize))
            .on_right_click(Message::NativeWindowAction(
                cosmic::app::Action::ShowWindowMenu,
            ));
        // The first tab lines up with the panes beneath it, unless the traffic
        // lights come before it.
        if leading_controls <= 0.0 {
            header = header.leading_padding(0);
        }
        let mut has_window_controls = false;
        if window_controls {
            if self.core.window.show_close
                && let Some(window) = self.core.main_window_id()
            {
                header = header.on_close(Message::WindowCloseRequested(window));
                has_window_controls = true;
            }
            if self.core.window.show_maximize && cosmic::config::show_maximize() {
                header =
                    header.on_maximize(Message::NativeWindowAction(cosmic::app::Action::Maximize));
                has_window_controls = true;
            }
            if self.core.window.show_minimize && cosmic::config::show_minimize() {
                header =
                    header.on_minimize(Message::NativeWindowAction(cosmic::app::Action::Minimize));
                has_window_controls = true;
            }
        }
        if let Some(end) = end {
            header = header.end(end);
            if has_window_controls {
                header = header.end(
                    Self::workflow_header_divider()
                        .id(widget::Id::new("chrome.window-controls-divider")),
                );
            }
        }
        // The header holding the window controls is the rightmost one: its
        // fill runs to the window edge and the controls stay out of the
        // resize border.
        let inset = if window_controls {
            self.header_trailing_inset()
        } else {
            0.0
        };
        // The header starts where the traffic lights end, should they reach
        // past the projects pane.
        let header = widget::container(header)
            .center_y(design::HEADER_CONTENT_HEIGHT)
            .padding(Padding::ZERO.left(leading_controls).right(inset))
            .width(Length::Fill);
        let rounded = window_controls && !self.window_corners_sharp();
        design::chrome_layer(
            widget::column::with_children(vec![header.into(), design::chrome_horizontal_rule()]),
            move |radius| {
                iced::border::Radius::default().top_right(if rounded { radius } else { 0.0 })
            },
        )
        .into()
    }

    /// What the header holding the window controls leaves free at its end:
    /// the resize border, or the window controls drawn over it.
    fn header_trailing_inset(&self) -> f32 {
        self.trailing_edge_inset()
            .max(self.window_controls_reach(crate::sidebar::WindowControlsEdge::Trailing))
    }

    fn workspace_base_header_width(&self) -> f32 {
        // Same predicate `workflow_header` mounts the notice control behind.
        let notice = if self.has_chrome_notices() {
            design::PRIMARY_CONTROL_SIZE + 2.0
        } else {
            0.0
        };
        let tools = if self.titlebar_overflow_folded() {
            design::PRIMARY_CONTROL_SIZE + 2.0
        } else {
            self.workflow_tools_width()
        };
        self.fixed_header_width() + notice + tools
    }

    /// The width of what the header always shows beside its tabs: the window
    /// controls, the update control and the padding around them.
    fn fixed_header_width(&self) -> f32 {
        let count = usize::from(self.core.window.show_close)
            + usize::from(self.core.window.show_maximize && cosmic::config::show_maximize())
            + usize::from(self.core.window.show_minimize && cosmic::config::show_minimize());
        let header_gap = f32::from(cosmic::theme::spacing().space_xxs);
        let controls = count as f32 * design::WINDOW_CONTROL_SIZE
            // libcosmic's header bar lays the controls out on the
            // desktop's density, so this gap has to follow it too.
            + count.saturating_sub(1) as f32 * header_gap
            + if count > 0 {
                // Vertical separator between app toolbar controls and OS
                // window controls, plus the extra `HeaderBar` end-row gap.
                Self::workflow_header_divider_width() + header_gap
            } else {
                0.0
            }
            + 12.0;
        // The header pads its leading side only past the traffic lights.
        let padding = if self.window_controls_reach(sidebar::WindowControlsEdge::Leading) > 0.0 {
            16.0
        } else {
            8.0
        };
        controls + self.update_control_width() + padding
    }

    /// The width of the workflow tools while the header shows each of them.
    fn workflow_tools_width(&self) -> f32 {
        let commands = design::PRIMARY_CONTROL_SIZE + 2.0;
        // Same controls `header_controls` mounts.
        let candidates = design::PRIMARY_CONTROL_SIZE + 2.0;
        // Same predicate `all_inspectors_control` mounts behind.
        let inspectors = if self.strip_inspectors_state().is_some() {
            design::PRIMARY_CONTROL_SIZE + 2.0
        } else {
            0.0
        };
        // Same controls `workflow_header` mounts for the workspace view.
        let slots = if self.slots_enabled() {
            let toggle = design::PRIMARY_CONTROL_SIZE + 2.0;
            let add = if self.slots_ui.installed {
                if self.slots_add_compact() {
                    design::PRIMARY_CONTROL_SIZE + 2.0
                } else {
                    76.0
                }
            } else {
                0.0
            };
            // Plus the vertical separator between workspace and global tools.
            toggle + add + 2.0 * space::XS + design::BORDER_WIDTH
        } else {
            0.0
        };
        commands + candidates + inspectors + slots
    }

    fn workspace_header_width(&self) -> f32 {
        let width = self.workspace_base_header_width();
        if self.untiled_strip_width() > 0.0 {
            width.min(self.untiled_strip_width())
        } else {
            width
        }
    }

    fn workflow_header_divider_width() -> f32 {
        2.0 * space::XS + design::BORDER_WIDTH
    }

    fn workflow_header_divider<'a>() -> widget::Container<'a, Message, cosmic::Theme> {
        widget::container(
            widget::container(iced::widget::Space::new())
                .width(Length::Fixed(design::BORDER_WIDTH))
                .height(Length::Fixed(18.0))
                .class(cosmic::theme::Container::custom(|theme| {
                    widget::container::Style {
                        background: Some(iced::Background::Color(design::rule(theme))),
                        ..Default::default()
                    }
                })),
        )
        .padding([0.0, space::XS])
        .center_y(Length::Shrink)
    }

    /// Keeps the hovered tab the one under the pointer as tabs close.
    ///
    /// A tab hears the pointer come over it only when the pointer moves, so
    /// the tab that slides into a closed one's place, where the held width
    /// puts it under the resting pointer, would otherwise show no close
    /// button until the pointer moved: closing tabs one after another
    /// stalled after the first.
    pub(super) fn follow_hovered_tab(&mut self) {
        let Some(hovered) = self.chrome_ui.hovered_tab else {
            self.chrome_ui.hovered_slot = None;
            return;
        };
        let shown: Vec<_> = self.workspace.shown().collect();
        if let Some(slot) = shown.iter().position(|id| *id == hovered) {
            self.chrome_ui.hovered_slot = Some(slot);
            return;
        }
        // Without a hold the tabs have resized, so nothing in particular
        // came to rest under the pointer.
        self.chrome_ui.hovered_tab = self
            .tabs_held()
            .then(|| self.chrome_ui.hovered_slot.and_then(|slot| shown.get(slot)))
            .flatten()
            .copied();
        if self.chrome_ui.hovered_tab.is_none() {
            self.chrome_ui.hovered_slot = None;
        }
    }

    /// Renews a hold the strip has outgrown while the pointer stays on it,
    /// as after a tab was added, another set of tabs shown or the window
    /// narrowed, at the width the strip makes room at now. A hold that
    /// gave way is never revived.
    pub(super) fn refresh_tabs_hold(&mut self) {
        if self.chrome_ui.tabs_hold.is_held() && !self.tabs_held() {
            let (available, width) = self.live_tab_strip_geometry();
            self.chrome_ui
                .tabs_hold
                .take(crate::interaction::hover_hold::HeldWidth::new(
                    width,
                    available,
                    self.workspace.shown(),
                ));
        }
    }

    /// Whether the pointer holds the tab strip as it is now: every tab it
    /// shows was there when the hold was taken.
    fn tabs_held(&self) -> bool {
        let Some(hold) = self.chrome_ui.tabs_hold.get() else {
            return false;
        };
        let (available, _) = self.live_tab_strip_geometry();
        let shown: Vec<_> = self.workspace.shown().collect();
        hold.holds(available, &shown)
    }

    /// How wide the strip was last laid out. Until the header has laid it
    /// out, that is reckoned from the window and the header's other controls.
    fn last_tab_strip_width(&self) -> f32 {
        self.chrome_ui.tabs_strip_width.unwrap_or_else(|| {
            self.untiled_strip_width()
                - self.workspace_header_width()
                - self.window_controls_reach(crate::sidebar::WindowControlsEdge::Leading)
                - self.header_trailing_inset()
        })
    }

    /// [`Self::tab_strip_geometry_in`] the strip as it was last laid out.
    #[cfg(test)]
    fn tab_strip_geometry(&self) -> (f32, f32) {
        self.tab_strip_geometry_in(self.last_tab_strip_width())
    }

    /// The room of a strip `strip` wide and the width its tabs share: what
    /// they would take now, unless the pointer holds the width they had (see
    /// `tabs_hold`).
    fn tab_strip_geometry_in(&self, strip: f32) -> (f32, f32) {
        let (available, live) = self.live_tab_strip_geometry_in(strip);
        let shown: Vec<_> = self.workspace.shown().collect();
        let width =
            crate::tab_strip::tab_width(self.chrome_ui.tabs_hold.get(), live, &shown, available);
        (available, width)
    }

    /// [`Self::live_tab_strip_geometry_in`] the strip as it was last laid out.
    fn live_tab_strip_geometry(&self) -> (f32, f32) {
        self.live_tab_strip_geometry_in(self.last_tab_strip_width())
    }

    /// The room of a strip `strip` wide and the width its tabs would share
    /// now.
    fn live_tab_strip_geometry_in(&self, strip: f32) -> (f32, f32) {
        // The new tab control follows the tabs, after the gap that follows
        // every tab.
        let available = (strip - design::PRIMARY_CONTROL_SIZE).max(0.0);
        // The tabs share one width, as a browser's do, so a title that
        // changes as its agent works moves no other tab, and the tab that
        // slides into a closed one's place comes to rest under the pointer.
        // That width is the one that shows the longest title in full.
        let natural = self
            .workspace
            .shown()
            .filter_map(|id| self.card_chrome.get(&id))
            .map(|chrome| chrome.title_width + TAB_CHROME_WIDTH)
            .fold(design::TAB_MIN_WIDTH, f32::max)
            .clamp(design::TAB_MIN_WIDTH, design::TAB_MAX_WIDTH);
        let width =
            crate::tab_strip::shared_tab_width(self.workspace.shown().count(), natural, available);
        (available, width)
    }

    /// Scrolls the tab strip by the least amount that brings the focused tab
    /// fully into view, and not at all when it is already visible.
    ///
    /// Reveal fires on every focus change, and under focus-follows-mouse that
    /// is every hover. An absolute right-aligning scroll therefore dragged the
    /// strip out from under the pointer.
    pub(super) fn reveal_active_tab(&self) -> Task<Message> {
        let Some(index) = self
            .workspace
            .focused()
            .and_then(|focused| self.workspace.shown().position(|id| id == focused))
        else {
            return Task::none();
        };
        let strip = self.last_tab_strip_width();
        let (available, width) = self.tab_strip_geometry_in(strip);
        if available <= 0.0 {
            return Task::none();
        }
        let Some(offset) = crate::tab_strip::reveal_offset(
            index,
            self.workspace.shown().count(),
            width,
            strip,
            self.chrome_ui.tabs_offset,
        ) else {
            return Task::none();
        };
        workspace_widget::scroll_to(tabs_id(), offset).map(cosmic::Action::App)
    }

    /// The tabs, and the new tab control after them, of a strip `strip` wide.
    fn tab_strip(&self, strip: f32) -> Element<'_, Message> {
        let (_, tab_width) = self.tab_strip_geometry_in(strip);
        let tabs = self
            .workspace
            .shown()
            .map(|id| self.column_header(id, self.workspace.focused() == Some(id), tab_width))
            .collect();
        let generation = self.workspace_view_generation;
        crate::tab_strip::reorderable(
            tabs_id(),
            tabs,
            design::PRIMARY_CONTROL_SIZE,
            design::HEADER_HEIGHT,
            Some(Box::new(|viewport| {
                Message::ChromeUi(Action::TabsScrolled(viewport.absolute_offset().x))
            })),
            crate::tab_strip::Reordering {
                order: self.workspace.shown().collect(),
                tab_width,
                enabled: !self.workspace_inputs_blocked(),
                select: Box::new(Message::FocusCard),
                dropped: Box::new(move |card, before| Message::Viewport {
                    generation,
                    event: WorkspaceViewportEvent::Reordered { card, before },
                }),
            },
            self.new_tab_control(),
        )
    }

    /// One compact navigation strip, independent of pane widths and camera offset.
    pub(super) fn workspace_chrome<'a>(
        &'a self,
        content: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let header = self.workspace_chrome_header();
        widget::column::with_children(vec![header, content])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn workspace_chrome_header(&self) -> Element<'_, Message> {
        let header_popup_open = matches!(
            self.chrome_ui.open_popup(),
            Some(Popup::NewTab | Popup::TitleBarOverflow | Popup::Notices | Popup::Update)
        );
        let live_update_control = self.has_live_update_control();
        let live_tab_keys = self.workspace.shown().any(|id| {
            self.landed_on(id) || matches!(self.cards.get(&id), Some(CardRuntime::PullRequests(_)))
        });
        if header_popup_open || live_update_control || live_tab_keys {
            return cagents_ui_kit::retained_subtree::RetainedSubtree::<
                WorkspaceHeaderProps,
                Message,
            >::live(self.workspace_chrome_header_live())
            .with_size(iced::Size::new(Length::Fill, Length::Shrink))
            .into();
        }
        let props = self.workspace_chrome_header_props();
        cagents_ui_kit::retained_subtree::RetainedSubtree::pure(
            props,
            build_workspace_chrome_header,
        )
        .with_size(iced::Size::new(Length::Fill, Length::Shrink))
        .into()
    }

    fn workspace_chrome_header_live(&self) -> Element<'_, Message> {
        let tabs = crate::tab_strip::laid_out(
            tab_strip_id(),
            crate::tab_strip::Hover {
                // Answered while the pointer stays, whether or not the hold
                // still fits the strip: `refresh_tabs_hold` renews it.
                held: self.chrome_ui.tabs_hold.is_held(),
                on_hover: Box::new(|over| Message::ChromeUi(Action::TabsHover(over))),
            },
            |width| Message::ChromeUi(Action::TabsMeasured(width)),
            |width| self.tab_strip(width),
        );
        let workflow = self.workflow_header();
        let actions = (!workflow.is_empty()).then(|| {
            widget::row::with_children(workflow)
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .into()
        });
        let header = self.native_header(tabs, actions, true);
        // Its tips open over the panes, and a browser page draws over what
        // the window draws.
        #[cfg(target_os = "linux")]
        let header = self.chrome_tips(super::chrome_tip::TipSource::TitleBar, header);
        header
    }

    fn own_tab_mark(&self, id: CardId) -> OwnTabMark {
        let kind = self.card_state(id).map(|card| &card.kind);
        if matches!(kind, Some(CardKind::Automations))
            && let Some(bot) = self.automation_ui.shown_bot()
        {
            return OwnTabMark::Bot(bot.to_owned());
        }
        if matches!(kind, Some(CardKind::Repository(_))) {
            return OwnTabMark::Ceditor;
        }
        if matches!(kind, Some(CardKind::Automations)) && self.automation_ui.shows_import() {
            return OwnTabMark::Icon(Icon::Download);
        }
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&id)
            && pane.branch.is_none()
            && pane.review.shows_issues()
        {
            return OwnTabMark::Icon(Icon::Issue);
        }
        match self.card_provider(id) {
            Some(provider) => OwnTabMark::Provider(provider),
            None => OwnTabMark::Icon(self.card_labels(kind).icon),
        }
    }

    fn tab_menu_props<'a>(
        &'a self,
        id: CardId,
        focused: bool,
        move_menu: &mut super::shared_views::PaneMoveMenuContext<'a>,
    ) -> TabMenuProps {
        use workspace_widget::GlobalShortcut;
        let page = self
            .card_state(id)
            .is_some_and(|card| card.kind.is_utility());
        let switch_label = (self.chat_switch_available(id) && self.chat_switch_ready(id))
            .then(|| self.chat_switch_label(id));
        let move_destinations = move_menu.for_card(self, id);
        let move_back = self.pane_move_back_project(id).and_then(|project| {
            self.sidebar_model
                .project(project)
                .map(|listed| (project, listed.name.clone()))
        });
        let menu_shortcuts = focused.then(|| {
            let focused_pane = self.focused_pane();
            let shortcuts = &self.settings.keyboard_shortcuts;
            [
                workspace_widget::shortcut_keys_in(
                    GlobalShortcut::RenamePane,
                    shortcuts,
                    focused_pane,
                )
                .into_owned(),
                workspace_widget::shortcut_keys_in(
                    GlobalShortcut::ClonePane,
                    shortcuts,
                    focused_pane,
                )
                .into_owned(),
                workspace_widget::shortcut_keys_in(
                    GlobalShortcut::CloseFocusedCard,
                    shortcuts,
                    focused_pane,
                )
                .into_owned(),
            ]
        });
        let is_workspace_slot = self.is_workspace_slot(id);
        TabMenuProps {
            page,
            menu_shortcuts,
            switch_label,
            fork_target: self.chat_fork_target(id),
            changes_target: self.chat_changes_target(id),
            move_back,
            move_destinations,
            is_workspace_slot,
            slot_home_label: is_workspace_slot
                .then(|| self.slot_home_label(id))
                .flatten(),
            holds_agent: self.holds_agent(id),
        }
    }

    fn tab_props<'a>(
        &'a self,
        id: CardId,
        focused: bool,
        move_menu: &mut super::shared_views::PaneMoveMenuContext<'a>,
    ) -> TabProps {
        let card = self.card_state(id);
        let labels = self.card_labels(card.map(|card| &card.kind));
        let chrome = self.card_chrome.get(&id);
        let title = chrome.map_or_else(
            || card.map_or("Column", |card| self.card_display_title(card)),
            CardChrome::tab_title,
        );
        let focus_id = self.card_header_widget_id(id);
        let caption = chrome
            .map(|chrome| Cow::Borrowed(chrome.caption.as_str()))
            .or_else(|| card.map(|card| card_kind_caption(&card.kind)));
        let suffix = chrome.and_then(|chrome| chrome.number_suffix.as_deref());
        let visible_title = suffix
            .and_then(|suffix| title.strip_suffix(suffix))
            .unwrap_or(title);
        let status = self.tab_status(id, labels.starting);
        let attention = self.sidebar_state.card_attention(id);
        let marked = self.tab_attention(id);
        let provider_label = self
            .card_provider(id)
            .map(crate::agent::Provider::label)
            .filter(|provider| !visible_title.eq_ignore_ascii_case(provider));
        let mut name = chrome.map_or_else(
            || {
                Cow::Owned(card_accessible_name(
                    labels.type_label,
                    title,
                    caption.as_deref().unwrap_or(""),
                    focused,
                ))
            },
            |chrome| Cow::Borrowed(chrome.accessible_name(focused)),
        );
        if let Some(provider) = provider_label
            && !name.contains(provider)
        {
            name = Cow::Owned(format!("{name}, {provider}"));
        }
        if marked.state().is_some() {
            name = Cow::Owned(format!("{name}, {}", marked.pane_description()));
        }
        let mut tip = chrome.map_or_else(
            || {
                Cow::Owned(match caption {
                    Some(caption) => format!("{title}\n{caption}"),
                    None => title.to_owned(),
                })
            },
            |chrome| Cow::Borrowed(chrome.tooltip.as_str()),
        );
        let mut unsaid: Vec<Cow<'_, str>> = Vec::new();
        let mut add = |line: &str| {
            let tip = tip.to_mut();
            tip.push('\n');
            tip.push_str(line);
        };
        if let Some(provider) = provider_label {
            add(provider);
        }
        if attention != sidebar::AttentionSummary::default() {
            add(&attention.pane_description());
            if attention.limited != marked.limited {
                let limited = sidebar::AttentionSummary {
                    limited: attention.limited,
                    usage_wait: attention.usage_wait,
                    ..Default::default()
                };
                unsaid.push(Cow::Owned(limited.pane_description()));
            }
            if attention.unread != 0
                && self.settings.notifications.message_previews
                && let Some(preview) = card
                    .and_then(super::notification_ui::card_session)
                    .and_then(|session| self.notification_ui.previews.get(&session))
            {
                add(&preview.text);
                unsaid.push(Cow::Borrowed(preview.beyond(visible_title)));
            }
        }
        let status_mark = status.as_ref().map(|status| status.mark);
        let status_label = status.map(|status| status.label);
        let slot_note = self.slots_tab_note(id).map(Cow::Owned);
        for line in status_label.into_iter().chain(slot_note) {
            add(&line);
            unsaid.push(line);
        }
        let switch = self.chat_switch_available(id).then(|| TabSwitchProps {
            icon_is_terminal: matches!(card.map(|state| &state.kind), Some(CardKind::Chat(_))),
            label: self.chat_switch_label(id),
            blocker: self.chat_switch_blocker(id).map(Cow::into_owned),
        });
        let is_workspace_slot = self.is_workspace_slot(id);
        let close_label = if is_workspace_slot {
            format!("Remove {title} from workspace")
        } else {
            chrome.map_or_else(
                || card_close_name(labels.type_label, title),
                |chrome| chrome.close_name.clone(),
            )
        };
        let close_shortcut = focused
            .then(|| self.shortcut_here(workspace_widget::GlobalShortcut::CloseFocusedCard))
            .flatten();
        TabProps {
            id,
            focused,
            hovered: self.chrome_ui.hovered_tab == Some(id),
            focus_id,
            tab_id: chrome.map_or_else(
                || card_control_id(id, "tab"),
                |chrome| chrome.tab_id.clone(),
            ),
            close_id: chrome.map_or_else(
                || card_control_id(id, "close"),
                |chrome| chrome.close_id.clone(),
            ),
            visible_title: visible_title.to_owned(),
            suffix: suffix.map(str::to_owned),
            status_mark,
            own_mark: self.own_tab_mark(id),
            marked,
            accessible_name: name.into_owned(),
            tooltip: tip.into_owned(),
            unsaid: unsaid.join("\n"),
            slot_mark: self.slots_tab_slot(id),
            works_in: chrome
                .and_then(|chrome| chrome.works_in.as_deref())
                .is_some(),
            stop_dictating: self.dictation_microphone_in(id),
            switch,
            close_label,
            close_shortcut,
            close_enabled: self.close_control_enabled(id),
            is_workspace_slot,
            menu: self.tab_menu_props(id, focused, move_menu),
        }
    }

    fn workspace_chrome_header_props(&self) -> WorkspaceHeaderProps {
        let system = self.core.system_theme().cosmic();
        let natural = self
            .workspace
            .shown()
            .filter_map(|id| self.card_chrome.get(&id))
            .map(|chrome| chrome.title_width + TAB_CHROME_WIDTH)
            .fold(design::TAB_MIN_WIDTH, f32::max)
            .clamp(design::TAB_MIN_WIDTH, design::TAB_MAX_WIDTH);
        let new_tab_tip = crate::interaction::RichTip::new(if self.slots_shown() {
            "New pane in slot"
        } else {
            "New tab"
        })
        .rows(
            [
                ("Chat", workspace_widget::GlobalShortcut::NewThread),
                ("Terminal", workspace_widget::GlobalShortcut::NewTerminal),
                ("Editor", workspace_widget::GlobalShortcut::NewEditor),
            ]
            .into_iter()
            .filter_map(|(label, action)| {
                self.shortcut_here(action)
                    .map(|chord| crate::interaction::TipRow::shortcut(label, chord))
            }),
        );
        let focused_card = self.workspace.focused();
        let mut move_menu = self.pane_move_menu_context();
        let tabs = self
            .workspace
            .shown()
            .map(|id| self.tab_props(id, focused_card == Some(id), &mut move_menu))
            .collect();
        let tabs_props = std::rc::Rc::new(TabStripProps {
            tabs_held: self.chrome_ui.tabs_hold.is_held(),
            tabs_hold: self.chrome_ui.tabs_hold.get().cloned(),
            natural_width: natural.to_bits(),
            workspace_view_generation: self.workspace_view_generation,
            reorder_enabled: !self.workspace_inputs_blocked(),
            modal_open: self.modal_is_open(),
            new_tab_tip,
            tabs,
        });

        let modal_open = self.modal_is_open();
        let overflow_folded = self.titlebar_overflow_folded();
        let reviews_waiting = self.review_requests_waiting();
        let notice_control = self
            .notice_control_severity()
            .or(self.chrome_ui.retiring_notice_control)
            .map(|severity| NoticeControlProps {
                severity,
                retiring_marker: self.chrome_ui.retiring_notice_control.is_some()
                    && !self.has_chrome_notices()
                    && !modal_open
                    && !self.palette.is_open()
                    && self.chrome_ui.popup.is_none()
                    && self.chrome_ui.rename.is_none(),
            });
        let slots_control = self.slots_enabled().then(|| {
            let shown = self.slots_ui.installed;
            SlotsControlProps {
                shown,
                tip: workspace_widget::shortcut_tooltip_named(
                    workspace_widget::GlobalShortcut::ToggleWorkspace,
                    &self.settings.keyboard_shortcuts,
                    if shown {
                        "Leave workspace"
                    } else {
                        "Enter workspace"
                    },
                ),
            }
        });
        let slots_add_control =
            (self.slots_enabled() && self.slots_ui.installed).then(|| SlotsAddProps {
                compact: self.slots_add_compact(),
                full: self.slots_full(),
                used: self.slots_ui.slots.cards().len(),
                most: self.panes_side_by_side(),
            });
        let inspectors_control = self
            .strip_inspectors_state()
            .map(|open| InspectorsControlProps {
                open,
                tip: workspace_widget::shortcut_tooltip_named(
                    workspace_widget::GlobalShortcut::ToggleAllInspectors,
                    &self.settings.keyboard_shortcuts,
                    pane_inspector::all_inspectors_label(open),
                ),
            });
        let commands_tip = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::RunSavedCommand,
            &self.settings.keyboard_shortcuts,
            "Saved commands",
        );
        let candidates_name = match reviews_waiting {
            0 => Cow::Borrowed("Candidates"),
            1 => Cow::Borrowed("Candidates, 1 pull request needs your review"),
            count => Cow::Owned(format!(
                "Candidates, {count} pull requests need your review"
            )),
        };
        let candidates_tip = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::OpenCandidates,
            &self.settings.keyboard_shortcuts,
            candidates_name,
        )
        .note("Your pull requests and branches in progress");
        let workflow = WorkflowHeaderProps {
            overflow_folded,
            modal_open,
            reviews_waiting,
            slots_control,
            slots_add_control,
            inspectors_control,
            commands_selected: self.palette_shows_commands(),
            commands_tip,
            candidates_selected: self.work_card_focused(),
            candidates_tip,
            notice_control,
            update_control: self.update_button_props(),
        };

        let window_focused = self
            .core
            .focus_chain()
            .iter()
            .any(|id| Some(*id) == self.core.main_window_id());
        WorkspaceHeaderProps {
            app_theme: self.settings.app_theme,
            system_is_dark: system.is_dark,
            system_is_high_contrast: system.is_high_contrast,
            window_focused,
            is_maximized: self.core.window.is_maximized,
            window_corners_sharp: self.window_corners_sharp(),
            leading_controls: self
                .window_controls_reach(crate::sidebar::WindowControlsEdge::Leading)
                .to_bits(),
            trailing_inset: self.header_trailing_inset().to_bits(),
            close_window: self
                .core
                .window
                .show_close
                .then(|| self.core.main_window_id())
                .flatten(),
            show_maximize: self.core.window.show_maximize && cosmic::config::show_maximize(),
            show_minimize: self.core.window.show_minimize && cosmic::config::show_minimize(),
            #[cfg(target_os = "linux")]
            popup_surfaces: super::chrome_popup::surfaces(),
            #[cfg(target_os = "linux")]
            chrome_tip_hosts: self.chrome_tip_hosts(super::chrome_tip::TipSource::TitleBar),
            tabs: tabs_props,
            workflow,
        }
    }

    /// Whether the title bar's workflow tools fold into a single `···` menu:
    /// only where too little room is left beside them to read two tabs. How
    /// many tabs are open doesn't matter, since the strip scrolls, so the
    /// tools stay put as tabs come and go.
    pub(super) fn titlebar_overflow_folded(&self) -> bool {
        const READABLE_TABS: usize = 2;
        let width = self.untiled_strip_width();
        // The notice control's room is always kept, so a notice that comes
        // or goes never folds the tools or brings them back.
        let notice = design::PRIMARY_CONTROL_SIZE + 2.0;
        let strip = width
            - self.fixed_header_width()
            - notice
            - self.workflow_tools_width()
            - self.window_controls_reach(crate::sidebar::WindowControlsEdge::Leading)
            - self.header_trailing_inset();
        width > 0.0 && strip < crate::tab_strip::narrowest_strip(READABLE_TABS)
    }

    /// Single `···` button that holds the folded title-bar tools, preserving
    /// mouse, keyboard, and screen-reader access to every action.
    fn titlebar_overflow_control(&self) -> Element<'_, Message> {
        let reviews = self.review_requests_waiting();
        let name: Cow<'static, str> = match reviews {
            0 => Cow::Borrowed("More window tools"),
            1 => Cow::Borrowed("More window tools, 1 pull request needs your review"),
            count => Cow::Owned(format!(
                "More window tools, {count} pull requests need your review"
            )),
        };
        let enabled = !self.modal_is_open();
        let button = crate::ui_controls::counted(
            crate::ui_controls::icon_button(Icon::More, name)
                .id(widget::Id::new(TITLEBAR_OVERFLOW_CONTROL_ID))
                .selected(self.chrome_ui.popup == Some(Popup::TitleBarOverflow))
                .on_press_maybe(enabled.then_some(Message::ChromeUi(Action::ToggleOverflow))),
            reviews,
        );
        self.chrome_popover(
            Popup::TitleBarOverflow,
            button,
            self.chrome_ui.popup == Some(Popup::TitleBarOverflow) && enabled,
        )
    }

    /// The narrow-window `···` popover menu: every folded title-bar tool, with
    /// its shortcut or what waits in it.
    pub(super) fn titlebar_overflow_menu(&self) -> Element<'_, Message> {
        use crate::ui_controls::{popover_item, popover_item_noted, popover_item_unavailable};
        use workspace_widget::GlobalShortcut;
        let item = |icon: Icon, label, id, note: Option<String>, command| -> Element<'_, Message> {
            let run = Message::ChromeUi(Action::RunOverflow(command));
            match note {
                Some(note) => popover_item_noted(icon.handle(), label, note, run),
                None => popover_item(icon.handle(), label, "", run),
            }
            .id(widget::Id::new(id))
            .into()
        };
        let mut items: Vec<Element<'_, Message>> = Vec::with_capacity(5);
        if self.slots_enabled() {
            if self.slots_ui.installed {
                let used = self.slots_ui.slots.cards().len();
                let most = self.panes_side_by_side();
                let (label, id) = ("Add workspace slot", "chrome.overflow.add-slot");
                items.push(if self.slots_full() {
                    popover_item_unavailable(
                        Icon::Plus.handle(),
                        label,
                        format!(
                            "Slots full ({used} of {most}): raise Most panes side by side in Settings > Appearance"
                        ),
                    )
                    .id(widget::Id::new(id))
                    .into()
                } else {
                    let used = Some(format!("{used}/{most}"));
                    item(Icon::Plus, label, id, used, OverflowCommand::AddSlot)
                });
            }
            items.push(item(
                Icon::Grid,
                if self.slots_ui.installed {
                    "Leave workspace"
                } else {
                    "Enter workspace"
                },
                "chrome.overflow.workspace",
                self.shortcut_here(GlobalShortcut::ToggleWorkspace),
                OverflowCommand::ToggleWorkspace,
            ));
        }
        if let Some(open) = self.strip_inspectors_state() {
            items.push(item(
                Icon::SplitPanel,
                pane_inspector::all_inspectors_label(open),
                "chrome.overflow.inspectors",
                self.shortcut_here(GlobalShortcut::ToggleAllInspectors),
                OverflowCommand::ToggleInspectors,
            ));
        }
        items.push(item(
            Icon::Command,
            "Saved commands",
            "chrome.overflow.commands",
            self.shortcut_here(GlobalShortcut::RunSavedCommand),
            OverflowCommand::Commands,
        ));
        items.push(item(
            Icon::DraftPullRequest,
            "Candidates",
            "chrome.overflow.candidates",
            match self.review_requests_waiting() {
                0 => self.shortcut_here(GlobalShortcut::OpenCandidates),
                waiting => Some(format!("{waiting} to review")),
            },
            OverflowCommand::Candidates,
        ));
        widget::container(crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(items).spacing(space::XXS),
        ))
        .width(design::COMMAND_POPOVER_WIDTH)
        .into()
    }

    /// The header's controls beside the window controls: the workspace
    /// controls (separated from global tools by a crisp hairline), the pane
    /// tools and notices, then the update control right of them. Where
    /// they would leave the tabs too little room, the workflow tools fold into
    /// a single `···` button (see [`Self::titlebar_overflow_folded`]).
    pub(super) fn workflow_header(&self) -> Vec<Element<'_, Message>> {
        let mut items: Vec<Element<'_, Message>> = Vec::new();
        if self.titlebar_overflow_folded() {
            items.push(self.titlebar_overflow_control());
            items.extend(self.notice_control());
            items.extend(self.update_control());
            return items;
        }
        let slots: Vec<Element<'_, Message>> = self
            .slots_add_control()
            .into_iter()
            .chain(self.slots_control())
            .collect();
        if !slots.is_empty() {
            items.extend(slots);
            items.push(Self::workflow_header_divider().into());
        }
        items.push(self.header_controls());
        items.extend(self.update_control());
        items
    }

    /// Whether channel `id` has a name someone gave it, which clearing can
    /// give back to its conversation.
    fn channel_has_given_name(&self, id: crate::model::ChannelId) -> bool {
        self.durable.channels.iter().any(|channel| {
            channel.id == id
                && channel.title_source == crate::model::ChannelTitleSource::Manual
                && !channel.title.is_empty()
        })
    }

    /// The name an agent gave rename `target`, which shows while the person
    /// has given none.
    fn agent_name(&self, target: RenameTarget) -> Option<&str> {
        match target {
            RenameTarget::Pane(id) => self.chrome_ui.agent_names.get(&id),
            RenameTarget::Channel(id) => self.channel_ui.agent_names.get(&id),
            // No agent names a project.
            RenameTarget::Project(_) => None,
        }
        .map(String::as_str)
    }

    /// What rename `target`'s `draft` would do to a name only an agent gave
    /// it: keep it as the person's, or remove it.
    fn rename_draft(&self, target: RenameTarget, draft: &str) -> RenameDraft {
        // The daemon stores a channel's name shortened, as the agent's was.
        let name = match target {
            RenameTarget::Pane(_) | RenameTarget::Project(_) => normalize_card_name(draft),
            RenameTarget::Channel(_) => crate::workspace_model::channel_title(draft),
        };
        let Some(name) = name else {
            return RenameDraft::Blank;
        };
        let given = match target {
            RenameTarget::Pane(id) => self.chrome_ui.user_titles.contains_key(&id),
            RenameTarget::Channel(id) => self.channel_has_given_name(id),
            RenameTarget::Project(id) => self.project_folder_name(id).is_some(),
        };
        if !given && self.agent_name(target) == Some(name.as_str()) {
            RenameDraft::AgentsName
        } else {
            RenameDraft::Named
        }
    }

    /// Asks the daemon, as the person, to remove the name an agent gave
    /// rename `target`. Every window, this one too, then shows the person's
    /// name or the automatic title as the registry's edge arrives.
    fn remove_agent_name(&mut self, target: RenameTarget) -> Task<Message> {
        use super::{request_failure::Activity, work_ui::transport};
        use crate::terminal_ipc::named::RemoveAgentName;
        let restore = self.dismiss_rename();
        let target = match target {
            RenameTarget::Pane(id) => RemoveAgentName::Pane(id),
            RenameTarget::Channel(id) => RemoveAgentName::Channel(id),
            RenameTarget::Project(_) => return restore,
        };
        let context = transport::Context::capture();
        let removal = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let activity = Activity::RemoveAgentNames;
                let scoped = context.is_scoped();
                let mut client =
                    context.connect_for(false, transport::Purpose::Mutation, activity)?;
                match client.remove_agent_name(target) {
                    Ok(Some(_)) => Ok(()),
                    Ok(None) => Err(crate::device_service::selected_outdated(
                        "can't remove a name an agent gave",
                    )
                    .into()),
                    Err(error) => Err(super::request_failure::Failure::control(
                        error, activity, scoped,
                    )),
                }
            })
            .await
            .unwrap_or_else(|error| {
                Err(super::request_failure::Failure::of(
                    Activity::RemoveAgentNames,
                    error,
                ))
            });
            Message::ChromeUi(Action::AgentNameRemoved(result))
        });
        Task::batch([restore, removal])
    }

    /// The name of the project's folder, where the project is called something
    /// else.
    fn project_folder_name(&self, id: crate::model::ProjectId) -> Option<String> {
        let project = self.sidebar_model.project(id)?;
        let folder = crate::workspace_model::repository_display_name(
            &project.repository,
            project.primary.as_deref(),
        );
        (folder != project.name).then_some(folder)
    }

    /// Asks the daemon, as the person, to name project `id`. Every window, this
    /// one too, then shows the name as the registry's edge arrives.
    fn rename_project(&mut self, id: crate::model::ProjectId, name: String) -> Task<Message> {
        use super::{
            request_failure::{Activity, Failure},
            work_ui::transport,
        };
        let restore = self.dismiss_rename();
        let Some(project) = self.sidebar_model.project(id) else {
            return restore;
        };
        if project.name == name {
            return restore;
        }
        let request = crate::terminal_ipc::named::RenameProject {
            repository: project.repository.clone(),
            name,
        };
        let context = transport::Context::capture();
        let rename = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let activity = Activity::RenameProject;
                let scoped = context.is_scoped();
                let mut client =
                    context.connect_for(false, transport::Purpose::Mutation, activity)?;
                match client.rename_project(request) {
                    Ok(Some(_)) => Ok(()),
                    Ok(None) => Err(crate::device_service::selected_outdated(
                        "can't rename projects",
                    )
                    .into()),
                    Err(error) => Err(Failure::control(error, activity, scoped)),
                }
            })
            .await
            .unwrap_or_else(|error| Err(Failure::of(Activity::RenameProject, error)));
            Message::ChromeUi(Action::ProjectRenamed(result))
        });
        Task::batch([restore, rename])
    }

    /// Gives channel `id` back the name its conversation gives it, which an
    /// empty rename asks for. The channel shows as new until its primary
    /// chat, in whichever window runs it, offers that name again.
    fn use_automatic_channel_name(&mut self, id: crate::model::ChannelId) -> Task<Message> {
        let restore = self.dismiss_rename();
        let Some(channel) = Arc::make_mut(&mut self.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == id)
        else {
            return restore;
        };
        // As the registry shows a cleared name: the one an agent gave the
        // channel, or else empty, which any automatic name may fill.
        let agent = self.channel_ui.agent_names.get(&id).cloned();
        match &agent {
            Some(name) => {
                channel.title.clone_from(name);
                channel.title_source = crate::model::ChannelTitleSource::Agent;
            }
            None => channel.title.clear(),
        }
        self.publish_model_edit(crate::workspace_model::ModelEdit::RetitleChannel {
            id,
            title: String::new(),
        });
        if agent.is_none() {
            self.offer_channel_name_again(id);
        }
        self.refresh_sidebar_channels();
        self.persist();
        Task::batch([
            restore,
            self.sync_chrome(),
            self.refresh_channel_title_suggestions(),
        ])
    }

    /// Gives pane `id` back its own title, which an empty rename asks for:
    /// what its terminal, page or conversation calls it. Publishing the pane
    /// without its name clears the name in every window.
    fn use_automatic_pane_name(&mut self, id: CardId) -> Task<Message> {
        let restore = self.dismiss_rename();
        if self.chrome_ui.user_titles.remove(&id).is_none() {
            return restore;
        }
        self.chrome_ui.published_titles.remove(&id);
        if let Some(card) = self.card_state(id) {
            let presentation = self.card_display_title(card).to_owned();
            let _ = self.workspace.rename_card(id, presentation);
        }
        self.refresh_attention_card_rows();
        self.persist();
        Task::batch([restore, self.sync_chrome(), self.save_settings_task(false)])
    }

    /// A pane named before a card kept its own title under its name took the
    /// name as its title too, so clearing the name would show it again. Each
    /// such card starts over from what its kind is titled before its runtime
    /// names it, which the runtime's next title replaces. Returns whether any
    /// card's title was modified.
    pub(super) fn forget_names_taken_as_titles(&mut self) -> bool {
        let user_titles = &self.chrome_ui.user_titles;
        let mut forgotten = HashSet::new();
        let mut needs_clear = false;
        for card in &self.durable.cards {
            let shared_candidate = card.existence.is_open() && !card.kind.is_utility();
            if user_titles.get(&card.id) == Some(&card.title) {
                needs_clear = true;
                if shared_candidate {
                    forgotten.insert(card.id);
                }
            } else if shared_candidate
                && user_titles.contains_key(&card.id)
                && card.title == untitled_card_title(&card.kind)
            {
                // A previous launch may have cleared and persisted `card.title`
                // while disconnected before shared views reconciled; keep
                // tracking it until admission or seed rebase settles.
                forgotten.insert(card.id);
            }
        }
        if needs_clear {
            for card in Arc::make_mut(&mut self.durable).cards.iter_mut() {
                if user_titles.get(&card.id) == Some(&card.title) {
                    card.title = untitled_card_title(&card.kind).to_owned();
                }
            }
        }
        self.chrome_ui.forgotten_titles.extend(forgotten);
        needs_clear
    }

    /// The rename field's placeholder, its caption, and the label of the
    /// button that submits it (none while submitting does nothing), for pane
    /// `id` with `draft`. A blank draft gives back the name an agent gave the
    /// pane, or else its automatic tab title, which the placeholder shows; a
    /// blank draft where only an agent named it removes that name.
    pub(super) fn pane_rename_copy(
        &self,
        id: CardId,
        draft: RenameDraft,
    ) -> (Cow<'_, str>, &'static str, Option<&'static str>) {
        let given = self.chrome_ui.user_titles.get(&id).map(String::as_str);
        let agent = self.chrome_ui.agent_names.get(&id).map(String::as_str);
        let automatic = || {
            self.card_state(id)
                .map(|card| self.card_automatic_title(card))
                .filter(|own| !own.is_empty() && Some(own.as_ref()) != given)
        };
        // Clearing the person's name reveals the agent's; clearing where
        // only an agent named it removes the agent's.
        let revealed = match given {
            Some(_) => agent.map(Cow::Borrowed).or_else(automatic),
            None => automatic(),
        };
        use RenameDraft::{AgentsName, Blank, Named};
        let (caption, submit) = match (draft, given.is_some(), agent.is_some()) {
            (Named, true, true) => (
                "Clear the name to use the one an agent gave it.",
                Some("Rename"),
            ),
            (Named, true, false) => (
                "Clear the name to use the pane's automatic title.",
                Some("Rename"),
            ),
            (Named, false, true) => (
                "An agent named this pane. A name you give shows instead.",
                Some("Rename"),
            ),
            (Named | AgentsName, false, false) | (AgentsName, true, _) => ("", Some("Rename")),
            (AgentsName, false, true) => (
                "An agent named this pane. Keep the name to make it yours, or clear it to remove the agent's name.",
                Some("Keep name"),
            ),
            (Blank, true, true) => (
                "The pane takes the name an agent gave it.",
                Some("Use agent's name"),
            ),
            (Blank, true, false) => (
                "The pane goes back to its automatic title.",
                Some("Use automatic name"),
            ),
            (Blank, false, true) => (
                "The pane goes back to its automatic title. An agent can name it again.",
                Some("Remove agent's name"),
            ),
            // Nothing to clear: nobody named the pane.
            (Blank, false, false) => ("Name cannot be blank.", None),
        };
        (
            revealed.unwrap_or(Cow::Borrowed("Pane name")),
            caption,
            submit,
        )
    }

    /// The rename field's placeholder, its caption, and the label of the
    /// button that submits it (none while submitting does nothing), for
    /// channel `id` with `draft`. A blank draft gives back the conversation's
    /// name, which the placeholder shows where it is known.
    pub(super) fn channel_rename_copy(
        &self,
        id: crate::model::ChannelId,
        draft: RenameDraft,
    ) -> (Cow<'_, str>, &'static str, Option<&'static str>) {
        let given = self.channel_has_given_name(id);
        let agent = self.channel_ui.agent_names.get(&id).map(String::as_str);
        let automatic = self.automatic_channel_name(id);
        let revealed = if given {
            agent.or(automatic)
        } else {
            automatic
        };
        use RenameDraft::{AgentsName, Blank, Named};
        let (caption, submit) = match (draft, given, agent, automatic) {
            (Named, true, Some(_), _) => (
                "Clear the name to use the one an agent gave it.",
                Some("Rename"),
            ),
            (Named, true, None, _) => (
                "Clear the name to use its conversation's name.",
                Some("Rename"),
            ),
            (Named, false, Some(_), _) => (
                "An agent named this channel. A name you give shows instead.",
                Some("Rename"),
            ),
            (Named | AgentsName, false, None, _) | (AgentsName, true, ..) => ("", Some("Rename")),
            (AgentsName, false, Some(_), _) => (
                "An agent named this channel. Keep the name to make it yours, or clear it to remove the agent's name.",
                Some("Keep name"),
            ),
            (Blank, true, Some(_), _) => (
                "The channel takes the name an agent gave it.",
                Some("Use agent's name"),
            ),
            (Blank, false, Some(_), Some(_)) => (
                "The channel takes its conversation's name. An agent can name it again.",
                Some("Remove agent's name"),
            ),
            (Blank, false, Some(_), None) => (
                "The channel takes its conversation's name once it has one. An agent can name it again.",
                Some("Remove agent's name"),
            ),
            // Nothing to clear where nobody named the channel.
            (Blank, given, None, Some(_)) => (
                "The channel takes its conversation's name.",
                given.then_some("Use automatic name"),
            ),
            (Blank, given, None, None) => (
                "The channel takes its conversation's name once it has one.",
                given.then_some("Use automatic name"),
            ),
        };
        (
            revealed.map_or("Channel name".into(), Cow::Borrowed),
            caption,
            submit,
        )
    }

    fn project_rename_copy(
        &self,
        id: crate::model::ProjectId,
        draft: RenameDraft,
    ) -> (Cow<'_, str>, &'static str, Option<&'static str>) {
        let folder = self.project_folder_name(id);
        let (caption, submit) = match draft {
            RenameDraft::Blank => (
                "The project takes its folder's name.",
                folder.is_some().then_some("Use folder's name"),
            ),
            RenameDraft::AgentsName | RenameDraft::Named => {
                ("The folder itself keeps its name.", Some("Rename"))
            }
        };
        let placeholder = folder.map_or_else(
            || {
                (self.sidebar_model.project(id)).map_or("Project name".into(), |project| {
                    project.name.as_str().into()
                })
            },
            Cow::Owned,
        );
        (placeholder, caption, submit)
    }

    pub(super) fn pane_rename_surface(&self) -> Option<Element<'_, Message>> {
        let (target, draft) = self.chrome_ui.rename.as_ref()?;
        let kind = self.rename_draft(*target, draft);
        // Clearing a given name gives a channel back the name its
        // conversation gives it, and a pane its own title.
        let (placeholder, caption, submit) = match target {
            RenameTarget::Pane(id) => self.pane_rename_copy(*id, kind),
            RenameTarget::Channel(id) => self.channel_rename_copy(*id, kind),
            RenameTarget::Project(id) => self.project_rename_copy(*id, kind),
        };
        let hold = self.workspace_write_hold_reason();
        let caption = hold.unwrap_or(caption);
        let submit = submit.filter(|_| hold.is_none());
        // Tab stays within the rename overlay while shell traversal is off,
        // while arrows and typing remain the text field's own.
        Some(crate::interaction::form_focus_scope(
            widget::container(
                widget::column::with_children(vec![
                    design::heading(match target {
                        RenameTarget::Pane(_) => "Rename pane",
                        RenameTarget::Channel(_) => "Rename channel",
                        RenameTarget::Project(_) => "Rename project",
                    })
                    .into(),
                    crate::ui_controls::field::text(placeholder, draft)
                        .id(widget::Id::new(RENAME_INPUT))
                        .on_input(|value| Message::ChromeUi(Action::RenameChanged(value)))
                        .on_submit(|_| Message::ChromeUi(Action::RenameSubmit))
                        .into(),
                    design::caption(caption).into(),
                    dialog_ui::confirmation_actions(
                        crate::ui_controls::button::secondary("Cancel")
                            .id(widget::Id::new(RENAME_CANCEL))
                            .on_press(Message::ChromeUi(Action::RenameCancel)),
                        crate::ui_controls::button::primary(submit.unwrap_or("Rename"))
                            .id(widget::Id::new(RENAME_SUBMIT))
                            .on_press_maybe(
                                submit.map(|_| Message::ChromeUi(Action::RenameSubmit)),
                            ),
                    ),
                ])
                .spacing(space::S),
            )
            .padding(space::M)
            .width(RENAME_WIDTH)
            .class(super::palette_ui::overlay_card()),
        ))
    }

    /// The agent provider running in `id`, whether native chat or recognized
    /// terminal agent.
    pub(super) fn card_provider(&self, id: CardId) -> Option<crate::agent::Provider> {
        match self.card_state(id).map(|card| &card.kind)? {
            CardKind::Chat(session) => Some(session.launch.provider),
            CardKind::Terminal(session) => self
                .sidebar_state
                .card_activity(id)
                .map(|activity| activity.provider)
                .or_else(|| crate::agent::Provider::recognize_launch(&session.launch)),
            _ => None,
        }
    }

    /// The mark that names a card wherever the card itself is shown: its tab
    /// and the inspector heading. Agents wear their provider's mark, whether
    /// they run in a native chat or a terminal.
    pub(super) fn card_icon(&self, id: CardId) -> widget::icon::Handle {
        let kind = self.card_state(id).map(|card| &card.kind);
        let generic = || self.card_labels(kind).icon.handle();
        if matches!(kind, Some(CardKind::Repository(_))) {
            return crate::ui_controls::ceditor_icon();
        }
        if matches!(kind, Some(CardKind::Automations)) && self.automation_ui.shows_import() {
            return Icon::Download.handle();
        }
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&id)
            && pane.branch.is_none()
            && pane.review.shows_issues()
        {
            return Icon::Issue.handle();
        }
        self.card_provider(id)
            .map_or_else(generic, crate::ui_controls::provider_icon)
    }

    /// [`Self::card_icon`] as a tab draws it, or the chip of the bot whose page
    /// it is.
    fn card_mark(&self, id: CardId) -> Element<'_, Message> {
        let bot = self
            .card_state(id)
            .filter(|card| card.kind == CardKind::Automations)
            .and_then(|_| self.automation_ui.shown_bot());
        match bot {
            Some(bot) => sidebar::bot_chip(bot, f32::from(design::ROW_ICON_SIZE), false),
            None => self.card_icon(id).icon().size(design::ROW_ICON_SIZE).into(),
        }
    }

    /// What a tab says about its pane besides its title, if anything: the
    /// line its tip adds and the mark that stands in for the card's own.
    pub(super) fn tab_status(&self, id: CardId, starting: &'static str) -> Option<TabStatus> {
        let busy = |label: &'static str| TabStatus {
            label: Cow::Borrowed(label),
            mark: TabMark::Spinner,
        };
        let from_pair = |(label, busy): (&'static str, bool)| TabStatus {
            label: Cow::Borrowed(label),
            mark: if busy {
                TabMark::Spinner
            } else {
                TabMark::Warning
            },
        };
        match self.cards.get(&id) {
            _ if self.close_waiting_its_turn(id) => Some(busy("Waiting to close")),
            _ if self.terminal_close_in_progress(id) => Some(busy("Checking before closing")),
            _ if self.pane_transfer_pending(id) => Some(busy("Moving to channel")),
            _ if self.reopen_preparing(id) => Some(busy("Reopening chat")),
            _ if self.first_send_held(id) => Some(busy("Waiting to send")),
            _ if self.terminal_switch_pending(id) => Some(busy("Switching to chat")),
            _ if self.chat_account_move_pending(id) => Some(busy("Moving account")),
            _ if self.chat_start_pending(id) && !self.chat_reconnects_quietly(id) => {
                Some(busy("Updating chat"))
            }
            _ if self.saved_terminal_current(id).is_some() => {
                self.saved_terminal_status(id).map(from_pair)
            }
            Some(CardRuntime::Loading) if self.startup_terminal_tab_status(id).is_some() => self
                .startup_terminal_tab_status(id)
                .flatten()
                .map(from_pair),
            None | Some(CardRuntime::Loading) => Some(busy(starting)),
            // A terminal waiting for its device keeps its own mark, as a
            // waiting chat does: nothing in it went wrong, and the pane
            // already says what it waits for.
            Some(CardRuntime::Failed(_)) if self.terminal_rejoin_state(id).is_some() => {
                let state = self.terminal_rejoin_state(id).expect("checked above");
                Some(TabStatus {
                    label: Cow::Owned(self.terminal_rejoin_title(id, state)),
                    mark: TabMark::Own,
                })
            }
            Some(CardRuntime::Failed(_)) => Some(TabStatus {
                label: Cow::Borrowed("Unavailable"),
                mark: TabMark::Warning,
            }),
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(browser))
                if browser.lifecycle == BrowserLifecycle::Restoring =>
            {
                Some(busy("Restoring"))
            }
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(browser)) if browser.load_state.is_some() => {
                Some(busy("Loading"))
            }
            _ => None,
        }
    }

    /// What `id`'s tab marks. A chat that is out of usage says so in the
    /// sidebar and above its composer, so its tab does only where neither is
    /// in sight.
    fn tab_attention(&self, id: CardId) -> sidebar::AttentionSummary {
        let attention = self.sidebar_state.card_attention(id);
        if attention.limited == 0 {
            return attention;
        }
        let said = self.limit_line_shown(id) || self.channel_row_marks_limit(id);
        sidebar::AttentionSummary {
            limited: if said { 0 } else { attention.limited },
            usage_wait: if said { 0 } else { attention.usage_wait },
            ..attention
        }
    }

    /// Whether the sidebar draws a row of a channel holding `id` with the
    /// mark for a usage limit. A row marks one thing, so another chat's
    /// question takes that mark's place, and the folded sidebar and a folded
    /// project speak for more than the channel.
    fn channel_row_marks_limit(&self, id: CardId) -> bool {
        if self.projects_sidebar_mode() != SidebarMode::Expanded {
            return false;
        }
        channels_holding(&self.durable.channels, id).any(|channel| {
            let marks = self
                .sidebar_model
                .projects
                .iter()
                .filter(|project| project.id == channel.project_id)
                .flat_map(|project| &project.channels)
                .any(|row| {
                    row.id == channel.id
                        && matches!(
                            row.attention.state(),
                            Some(
                                sidebar::AttentionState::Limited
                                    | sidebar::AttentionState::UsageWait
                            )
                        )
                });
            // A search lists its matches in folded projects too, and
            // nothing else. Only then is the whole list worth filtering.
            marks
                && if self.sidebar_state.query().trim().is_empty() {
                    self.sidebar_state.project_expanded(channel.project_id)
                } else {
                    self.visible_sidebar_rows()
                        .contains(&sidebar::SelectionRow::Channel(channel.id))
                }
        })
    }

    fn column_header(&self, id: CardId, focused: bool, width: f32) -> Element<'_, Message> {
        let card = self.card_state(id);
        let labels = self.card_labels(card.map(|card| &card.kind));
        let chrome = self.card_chrome.get(&id);
        let title = chrome.map_or_else(
            || card.map_or("Column", |card| self.card_display_title(card)),
            CardChrome::tab_title,
        );
        let focus_id = self.card_header_widget_id(id);
        let caption = chrome
            .map(|chrome| Cow::Borrowed(chrome.caption.as_str()))
            .or_else(|| card.map(|card| card_kind_caption(&card.kind)));
        let compact = width < design::TAB_MIN_WIDTH;
        // A tab's number, which only one titled as another shows,
        // stays in sight after its title at every width while the title
        // fades, as "(4)" rather than leading it, where it read as a count.
        let suffix = chrome.and_then(|chrome| chrome.number_suffix.as_deref());
        let visible_title = suffix
            .and_then(|suffix| title.strip_suffix(suffix))
            .unwrap_or(title);
        let status = self.tab_status(id, labels.starting);
        let attention = self.sidebar_state.card_attention(id);
        let marked = self.tab_attention(id);
        // At rest a tab keeps its provider/card icon on the left, its name in
        // the middle, and any agent state mark at the trailing end (only a
        // lifecycle status spinner/warning replaces the leading mark). Hover
        // and keyboard actions (`switch`, `×`) overlay the trailing end via
        // `row_end` and never steal resting room from the open tab's name.
        let trailing_attention = sidebar::pane_attention_indicator(marked);
        let mark: Element<'_, Message> = match status_mark(status.as_ref(), marked, compact) {
            Some(TabMark::Spinner) => crate::ui_controls::activity_spinner(
                design::TAB_STATUS_ICON_SIZE as f32,
                design::accent_color,
            ),
            Some(TabMark::Warning) => Icon::Warning
                .handle()
                .icon()
                .size(design::TAB_STATUS_ICON_SIZE)
                .into(),
            Some(TabMark::Own) | None => self.card_mark(id),
        };
        let mut title_children = vec![
            widget::container(mark)
                .center_x(f32::from(design::ROW_ICON_SIZE))
                .into(),
            crate::ui_controls::fade_text(visible_title)
                .width(Length::Fill)
                .into(),
        ];
        if let Some(suffix) = suffix {
            title_children.push(
                design::caption(suffix.trim())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        let provider_label = self
            .card_provider(id)
            .map(crate::agent::Provider::label)
            .filter(|provider| !visible_title.eq_ignore_ascii_case(provider));
        let mut name = chrome.map_or_else(
            || {
                Cow::Owned(card_accessible_name(
                    labels.type_label,
                    title,
                    caption.as_deref().unwrap_or(""),
                    focused,
                ))
            },
            |chrome| Cow::Borrowed(chrome.accessible_name(focused)),
        );
        if let Some(provider) = provider_label
            && !name.contains(provider)
        {
            name = Cow::Owned(format!("{name}, {provider}"));
        }
        if marked.state().is_some() {
            name = Cow::Owned(format!("{name}, {}", marked.pane_description()));
        }
        let title_control = widget::button::custom(
            widget::row::with_children(title_children)
                .spacing(if compact { space::XS } else { space::S })
                .align_y(Alignment::Center)
                .height(Length::Fill),
        )
        .id(focus_id.clone())
        // No mark has a name of its own.
        .name(name)
        .class(crate::tab_strip::title_style())
        // A compact tab relies on the outer container's horizontal inset so
        // its title does not pay double padding beside the close target.
        .padding(if compact {
            [0.0, 0.0]
        } else {
            [0.0, space::XS]
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .on_press(Message::FocusCard(id));
        let mut tip = chrome.map_or_else(
            || {
                Cow::Owned(match caption {
                    Some(caption) => format!("{title}\n{caption}"),
                    None => title.to_owned(),
                })
            },
            |chrome| Cow::Borrowed(chrome.tooltip.as_str()),
        );
        // The name already says the title, the caption and the marks, so a
        // screen reader hears only what the tip adds to them.
        let mut unsaid: Vec<Cow<'_, str>> = Vec::new();
        let mut add = |line: &str| {
            let tip = tip.to_mut();
            tip.push('\n');
            tip.push_str(line);
        };
        if let Some(provider) = provider_label {
            add(provider);
        }
        if attention != sidebar::AttentionSummary::default() {
            add(&attention.pane_description());
            // The one mark a tab leaves out, for being in sight elsewhere.
            if attention.limited != marked.limited {
                let limited = sidebar::AttentionSummary {
                    limited: attention.limited,
                    usage_wait: attention.usage_wait,
                    ..Default::default()
                };
                unsaid.push(Cow::Owned(limited.pane_description()));
            }
            if attention.unread != 0
                && self.settings.notifications.message_previews
                && let Some(preview) = card
                    .and_then(super::notification_ui::card_session)
                    .and_then(|session| self.notification_ui.previews.get(&session))
            {
                add(&preview.text);
                unsaid.push(Cow::Borrowed(preview.beyond(visible_title)));
            }
        }
        // The mark the status replaced had no tip of its own, so the tab's
        // says what the status is.
        let status = status.map(|status| status.label);
        let slot = self.slots_tab_note(id).map(Cow::Owned);
        for line in status.into_iter().chain(slot) {
            add(&line);
            unsaid.push(line);
        }
        // A key on it may be meant for the pane this one replaced: the tab
        // then takes it, or Tab and Enter would act on it here. Otherwise Down
        // goes from the tab into its pane, as Enter does.
        let title_control = crate::interaction::focused_key(title_control, move |event| {
            if self.typed_at_landing(id, event) {
                Some(Message::Landing(
                    super::keyboard_focus::LandingEvent::Typed(id),
                ))
            } else if let Some(message) = self.candidate_tab_key(id, event) {
                Some(message)
            } else {
                crate::interaction::is_plain_down(event).then_some(Message::FocusCard(id))
            }
        });
        let title_entry: Element<'_, Message> = crate::interaction::tooltip_described(
            crate::reorder::handle(title_control, id),
            tip,
            unsaid.join("\n"),
        );
        // In the workspace, the tab names its slot, and marks the one what
        // is opened next goes into.
        let leading: Element<'_, Message> = match self.slots_tab_mark(id) {
            Some(mark) => widget::row::with_children(vec![mark, title_entry])
                .align_y(Alignment::Center)
                .height(Length::Fill)
                .spacing(space::XXS)
                .width(Length::Fill)
                .into(),
            None => title_entry,
        };

        // Resting trailing state marks: zero width when absent, replaced on
        // hover or keyboard focus by the tab's action controls.
        let mut mark_items: Vec<Element<'_, Message>> = Vec::new();
        // A pane shown in another project than the one it works in
        // says so at every width, so no one mistakes whose files it edits.
        // The tab's own tooltip already carries `works_in`.
        if chrome
            .and_then(|chrome| chrome.works_in.as_deref())
            .is_some()
        {
            mark_items.push(crate::ui_controls::passive_icon(
                Icon::Folder.handle(),
                design::TAB_STATUS_ICON_SIZE,
            ));
        }
        mark_items.extend(trailing_attention);
        let marks = (!mark_items.is_empty()).then(|| {
            widget::row::with_children(mark_items)
                .align_y(Alignment::Center)
                .spacing(space::XXS)
                .into()
        });
        // An active dictation microphone control stays live outside `RowEnd`
        // so hovering the tab never hides or disables the button that stops
        // recording.
        let stop_dictating: Option<Element<'_, Message>> =
            self.dictation_microphone_in(id).map(|target| {
                crate::ui_controls::icon_button(Icon::Microphone, "Microphone on: stop dictating")
                    .selected(true)
                    .tone(crate::design::Tone::Themed(design::accent_color))
                    .id(card_control_id(id, "stop-dictating"))
                    .on_press(Message::ChatUi(chat_ui::Action::DictationStop(target)))
                    .into()
            });

        // Hover / keyboard-focus actions overlaid over the trailing end of the
        // tab (taking any resting state mark's place) so the open tab's title
        // is never truncated more than its neighbors'.
        let mut action_items: Vec<Element<'_, Message>> = Vec::with_capacity(2);
        let show_actions = focused || width >= COMPACT_HOVER_CLOSE_MIN_WIDTH;
        if show_actions && self.chat_switch_available(id) {
            let blocker = self.chat_switch_blocker(id);
            let ready = blocker.is_none();
            let switch = crate::ui_controls::icon_button(
                if matches!(card.map(|state| &state.kind), Some(CardKind::Chat(_))) {
                    Icon::Terminal
                } else {
                    Icon::Chat
                },
                self.chat_switch_label(id),
            )
            .id(card_control_id(id, "switch"))
            .on_press_maybe(ready.then_some(Message::ChatUi(chat_ui::Action::Switch(id))));
            let switch = if compact {
                switch.compact()
            } else {
                switch.dense()
            };
            // A tooltip hides on a disabled control unless it says why, and
            // the reason is what someone pointing at it needs.
            action_items.push(match blocker {
                Some(reason) => switch.disabled_reason(reason).into(),
                None => switch.into(),
            });
        }
        if show_actions {
            let close_label: crate::interaction::TipBody<'_> = {
                let label = if self.is_workspace_slot(id) {
                    Cow::Owned(format!("Remove {title} from workspace"))
                } else {
                    chrome.map_or_else(
                        || Cow::Owned(card_close_name(labels.type_label, title)),
                        |chrome| Cow::Borrowed(chrome.close_name.as_str()),
                    )
                };
                if focused {
                    crate::interaction::RichTip::new(label.into_owned())
                        .shortcut_maybe(
                            self.shortcut_here(workspace_widget::GlobalShortcut::CloseFocusedCard),
                        )
                        .into()
                } else {
                    crate::interaction::TipBody::from(label)
                }
            };
            let close = crate::ui_controls::icon_button(Icon::Close, close_label)
                .on_press_maybe(
                    self.close_control_enabled(id)
                        .then(|| self.close_control_message(id)),
                )
                .id(chrome.map_or_else(
                    || card_control_id(id, "close"),
                    |chrome| chrome.close_id.clone(),
                ));
            action_items.push(if compact {
                close.compact().into()
            } else {
                close.dense().into()
            });
        }

        let tab_hovered = self.chrome_ui.hovered_tab == Some(id);
        let region = crate::ui_controls::hover_reveal::Region::new();
        let mut body = crate::ui_controls::row_end(leading, marks)
            .gap(space::XXS)
            .end_inset(space::XS)
            .height(Length::Fill);
        if !action_items.is_empty() {
            let actions = widget::container(
                widget::row::with_children(action_items)
                    .align_y(Alignment::Center)
                    .spacing(0.0),
            )
            .padding(Padding::ZERO.right(space::XXS));
            body = body.tab_actions(actions, &region, id, focused, tab_hovered);
        }
        let tab_content: Element<'_, Message> = match stop_dictating {
            Some(mic) => widget::row::with_children(vec![body.into(), mic])
                .align_y(Alignment::Center)
                .height(Length::Fill)
                .spacing(space::XXS)
                .into(),
            None => body.into(),
        };
        let tab_box = widget::container(tab_content)
            .padding(Padding::ZERO.left(space::XS))
            .height(design::PRIMARY_CONTROL_SIZE)
            .id(chrome.map_or_else(
                || card_control_id(id, "tab"),
                |chrome| chrome.tab_id.clone(),
            ))
            .width(width)
            .class(cosmic::theme::Container::custom(move |theme| {
                crate::tab_strip::tab_style(theme, focused, tab_hovered)
            }));
        let tab = crate::tab_strip::middle_click_close(
            crate::ui_controls::hover_reveal::region(tab_box, &region),
            self.close_control_message(id),
        );
        let tab = crate::tab_strip::focus_outline(tab, focus_id);
        let tab = iced::widget::mouse_area(tab)
            .on_enter(Message::ChromeUi(Action::HoverTab(Some(id))))
            .on_exit(Message::ChromeUi(Action::UnhoverTab(id)));
        crate::interaction::context_menu_lazy(tab, move || {
            widget::menu::items(
                &pane_menu_bindings(
                    id,
                    focused.then(|| self.focused_pane()),
                    self.is_workspace_slot(id),
                    &self.settings.keyboard_shortcuts,
                ),
                self.pane_menu_entries(id),
            )
        })
    }

    /// What Copy path copies for pane `id`: the file it shows, or else the
    /// folder it works in.
    pub(super) fn pane_path(&self, id: CardId) -> Option<PathBuf> {
        match self.cards.get(&id) {
            Some(CardRuntime::Repository(runtime)) => {
                let worktree = &runtime.descriptor.worktree;
                Some(match runtime.selected_path() {
                    Some(path) => worktree.join(path),
                    None => worktree.clone(),
                })
            }
            _ => self
                .card_state(id)
                .and_then(super::worktree_ui::card_directory)
                .map(Path::to_path_buf),
        }
    }

    /// The tab menu of pane `id`.
    fn pane_menu_entries(&self, id: CardId) -> Vec<widget::menu::Item<PaneMenu, String>> {
        // An application page, such as Settings, is one per window and
        // belongs to no folder, so it has no copy to make and no path.
        let page = self
            .card_state(id)
            .is_some_and(|card| card.kind.is_utility());
        let mut entries: Vec<widget::menu::Item<PaneMenu, String>> =
            vec![widget::menu::Item::Button(
                "Rename".into(),
                Some(Icon::Rename.handle()),
                PaneMenu(id, PaneMenuCommand::Rename),
            )];
        if !page {
            entries.extend([
                widget::menu::Item::Button(
                    "Clone pane".into(),
                    Some(Icon::Copy.handle()),
                    PaneMenu(id, PaneMenuCommand::Clone),
                ),
                widget::menu::Item::Divider,
                widget::menu::Item::Button(
                    "Copy path".into(),
                    Some(Icon::CopyPath.handle()),
                    PaneMenu(id, PaneMenuCommand::CopyPath),
                ),
                widget::menu::Item::Button(
                    "Reveal in Projects".into(),
                    Some(Icon::OpenFolder.handle()),
                    PaneMenu(id, PaneMenuCommand::Reveal),
                ),
            ]);
        }
        if self.chat_switch_available(id) && self.chat_switch_ready(id) {
            entries.push(widget::menu::Item::Button(
                self.chat_switch_label(id).into(),
                None,
                PaneMenu(id, PaneMenuCommand::Switch),
            ));
        }
        if let Some(target) = self.chat_fork_target(id) {
            entries.push(widget::menu::Item::Button(
                "Fork chat".into(),
                None,
                PaneMenu(id, PaneMenuCommand::Fork(target)),
            ));
        }
        if let Some(target) = self.chat_changes_target(id) {
            entries.push(widget::menu::Item::Button(
                "Review file changes".into(),
                None,
                PaneMenu(id, PaneMenuCommand::ReviewChanges(target)),
            ));
        }
        // The project the pane is shown in keeps its channels at hand; other
        // projects' channels are one picker away rather than lengthening the
        // menu with every project's.
        let destinations = self.pane_move_labeled_destinations(id, false);
        // A pane shown away from the project it works in can always go back,
        // even when that project has no channel left to take it.
        let back = self.pane_move_back_project(id).and_then(|project| {
            self.sidebar_model
                .project(project)
                .map(|listed| (project, listed.name.clone()))
        });
        if !destinations.is_empty() || back.is_some() {
            entries.push(widget::menu::Item::Divider);
        }
        if let Some((project, name)) = back {
            entries.push(widget::menu::Item::Button(
                format!("Move back to {name}"),
                None,
                PaneMenu(id, PaneMenuCommand::MoveBack(project)),
            ));
        }
        let shown_in = self.pane_move_shown_in(id);
        let (here, elsewhere): (Vec<_>, Vec<_>) = destinations
            .into_iter()
            .partition(|(channel, _)| Some(channel.repository.as_path()) == shown_in);
        if here.len() <= 5 {
            entries.extend(here.into_iter().map(|(channel, label)| {
                widget::menu::Item::Button(
                    format!("Move to {label}"),
                    None,
                    PaneMenu(id, PaneMenuCommand::MoveTo(channel.id)),
                )
            }));
            if !elsewhere.is_empty() {
                entries.push(widget::menu::Item::Button(
                    "Move to another project's channel".into(),
                    None,
                    PaneMenu(id, PaneMenuCommand::MoveToAnotherProject),
                ));
            }
        } else {
            entries.push(widget::menu::Item::Button(
                "Move to channel".into(),
                None,
                PaneMenu(id, PaneMenuCommand::MoveToChannel),
            ));
        }
        entries.push(widget::menu::Item::Divider);
        // In the workspace, the other panes belong to other places: closing
        // them all from here would end sessions this pane has nothing to do
        // with.
        if self.is_workspace_slot(id) {
            entries.push(widget::menu::Item::Button(
                "Choose another pane".into(),
                Some(Icon::Repeat.handle()),
                PaneMenu(id, PaneMenuCommand::PickSlotPane),
            ));
            if let Some(label) = self.slot_home_label(id) {
                entries.push(widget::menu::Item::Button(
                    label.into(),
                    Some(Icon::Open.handle()),
                    PaneMenu(id, PaneMenuCommand::OpenInChannel),
                ));
            }
            entries.push(widget::menu::Item::Button(
                "Remove from workspace".into(),
                Some(Icon::Minus.handle()),
                PaneMenu(id, PaneMenuCommand::RemoveFromWorkspace),
            ));
            entries.push(widget::menu::Item::Button(
                "Close pane".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::Close),
            ));
            entries.extend(self.end_chat_entry(id));
            return entries;
        }
        entries.extend([
            widget::menu::Item::Button(
                "Close other panes".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::CloseOthers),
            ),
            widget::menu::Item::Button(
                "Close panes to the right".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::CloseToRight),
            ),
            widget::menu::Item::Button(
                "Close pane".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::Close),
            ),
        ]);
        entries.extend(self.end_chat_entry(id));
        entries
    }

    /// End chat, below the closes, which leave a chat at work running.
    fn end_chat_entry(&self, id: CardId) -> Option<widget::menu::Item<PaneMenu, String>> {
        self.holds_agent(id).then(|| {
            widget::menu::Item::Button(
                "End chat".into(),
                Some(Icon::Stop.handle()),
                PaneMenu(id, PaneMenuCommand::EndChat),
            )
        })
    }

    /// The navigation row the context rail speaks for: the active worktree's
    /// own row, so the rail reads one worktree rather than re-deriving it.
    pub(super) fn context_rail_indicators(&self) -> sidebar::WorktreeIndicators<'_> {
        let Some(key) = self.sidebar_state.active_worktree() else {
            return sidebar::WorktreeIndicators::default();
        };
        self.sidebar_model
            .projects
            .iter()
            .find(|project| project.id == key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.id == key.worktree_id)
            })
            .map(sidebar::worktree_indicators)
            .unwrap_or_default()
    }
}
