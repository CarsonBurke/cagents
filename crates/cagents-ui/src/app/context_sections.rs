//! A pane's inspector as vertical, collapsible sections.
//!
//! A chat pane's conversation is its inspector's subject. One switch shows
//! the changes or files of the worktree its work is in, and that section's
//! header names the branch, so the changes shown never belong to a worktree
//! the reader has to guess at. Beneath it is the plan its agent keeps, while
//! it has one, and what the conversation produced:
//! its Work, each pull request it worked on and each worktree it edited. Then
//! what it runs and what it will do next: its Agents, the subagents it
//! started, and what is Scheduled to run it again by itself. Then the pull
//! requests it only Mentioned. An editor pane adds what its language server
//! found. Each section says how much it holds in its
//! header, so a collapsed one still reads at a glance.
//!
//! Which sections are expanded is the window's, so every pane's inspector
//! folds the same way.
//!
//! The sections stack in a column of the pane, each at its content's height.
//! Past the height the pane gives it, the column scrolls as one beneath its
//! toolbar. Nothing is pinned below
//! the sections: what a section offers, such as the commit box, scrolls with
//! it, so it never sits under another section. Sections are set apart by
//! space rather than rules, as Projects' are.
//! Nothing loads or polls for a section that is collapsed.

use super::*;
use crate::ui_controls::CountTone;

/// One of the context inspector's sections, in the order they stack by
/// default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Section {
    /// Where the pane works: the device and, expanded, the project, folder
    /// and branch. It always heads the inspector, whose first header holds
    /// the menu and the toggle that closes it.
    Environment,
    /// The plan the inspected conversation's agent keeps, while it works to
    /// one. Its steps lead a chat's inspector, as they say where the whole
    /// job stands.
    Plan,
    /// The bot identity, triggers, and controls for a Bot's chat/terminal pane.
    Bot,
    /// The pull requests and worktrees the inspected conversation worked on.
    Work,
    /// The subagents the inspected conversation started.
    Agents,
    /// The commands and other tasks the inspected conversation's agent left
    /// running.
    Running,
    /// What the inspected conversation's provider will run by itself: its
    /// scheduled jobs and its loop's next wakeup.
    Scheduled,
    /// The pull requests the inspected conversation only mentioned.
    Mentioned,
    /// The active worktree's changes or files, whichever [`WorkspaceView`]
    /// is chosen.
    Workspace,
    /// The focused editor's diagnostics.
    Problems,
    /// A focused editor's definition or references results.
    Locations,
}

/// What the workspace section shows of the active worktree.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum WorkspaceView {
    /// Source control: what is uncommitted, what the branch changes, and its
    /// history.
    #[default]
    SourceControl,
    Files,
    /// A search of the text of the files.
    Search,
}

impl WorkspaceView {
    const fn label(self) -> &'static str {
        match self {
            Self::SourceControl => "Source control",
            Self::Files => "Files",
            Self::Search => "Search",
        }
    }

    /// The views an inspector on a Git worktree, or on a plain folder, has.
    fn offered(git: bool) -> Vec<Self> {
        [Self::SourceControl, Self::Files, Self::Search]
            .into_iter()
            .filter(|view| match view {
                Self::SourceControl => git,
                Self::Files => true,
                Self::Search => Cagents::offers_file_search(),
            })
            .collect()
    }

    /// This view, or Files where it isn't offered.
    fn within(self, git: bool) -> Self {
        if Self::offered(git).contains(&self) {
            self
        } else {
            Self::Files
        }
    }
}

impl Section {
    /// Every section, in the order they stack until the reader moves one.
    /// The workspace is a summary of two lines until it is unfolded and the
    /// lists of a chat's work have no limit, so it comes before them: the
    /// changes to commit are never beneath every pull request of a long chat.
    pub const ALL: [Self; 11] = [
        Self::Environment,
        Self::Plan,
        Self::Bot,
        Self::Workspace,
        Self::Work,
        Self::Agents,
        Self::Running,
        Self::Scheduled,
        Self::Mentioned,
        Self::Problems,
        Self::Locations,
    ];

    /// The order [`Self::ALL`] was while a worktree's changes sat beneath its
    /// row in Work. See [`Order::CHANGES_LEAD`].
    const FORMER_DEFAULT: [Self; 11] = [
        Self::Environment,
        Self::Plan,
        Self::Bot,
        Self::Work,
        Self::Agents,
        Self::Running,
        Self::Scheduled,
        Self::Mentioned,
        Self::Workspace,
        Self::Problems,
        Self::Locations,
    ];

    /// The name it is saved under, which is its variant's.
    fn saved_name(self) -> &'static str {
        match self {
            Self::Environment => "Environment",
            Self::Plan => "Plan",
            Self::Bot => "Bot",
            Self::Work => "Work",
            Self::Agents => "Agents",
            Self::Running => "Running",
            Self::Scheduled => "Scheduled",
            Self::Mentioned => "Mentioned",
            Self::Workspace => "Workspace",
            Self::Problems => "Problems",
            Self::Locations => "Locations",
        }
    }
}

/// The order the reader stacked the sections in, every section once. A
/// section a pane doesn't show keeps its place, so it comes back where it
/// was. Environment always comes first: the card's header is its own, or the
/// workspace section's when that follows it, and holds the inspector's
/// toggle, which stays where the closed inspector's toggle floats rather than
/// moving or scrolling away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Order([Section; Section::ALL.len()]);

impl Default for Order {
    fn default() -> Self {
        Self(Section::ALL)
    }
}

impl Order {
    /// Saved after the sections' names since [`Section::Workspace`] comes
    /// before [`Section::Work`] by default. A window saves its order whether
    /// or not the reader moved anything, so one without this that is
    /// [`Section::FORMER_DEFAULT`] was never arranged, and one with it was.
    /// A build that doesn't know the name skips it, as it does any other.
    const CHANGES_LEAD: &'static str = "ChangesLead";

    fn rank(&self, section: Section) -> usize {
        self.0
            .iter()
            .position(|known| *known == section)
            .unwrap_or(usize::MAX)
    }

    /// Moves `section` to just before `before`, or, with `None`, to just
    /// after the last of `shown`, the sections a pane draws, so the move
    /// lands where the reader saw it land. The rest keep their order, and
    /// Environment stays first: a section put before it goes just after it.
    pub fn place(&mut self, section: Section, before: Option<Section>, shown: &[Section]) {
        if section == Section::Environment {
            return;
        }
        let mut order = self.0.to_vec();
        let before = before.or_else(|| {
            let last = shown
                .iter()
                .filter(|shown| **shown != section)
                .max_by_key(|shown| self.rank(**shown))?;
            order.get(self.rank(*last) + 1).copied()
        });
        crate::section_reorder::apply(&mut order, section, before);
        lead_with_environment(&mut order);
        if let Ok(order) = order.try_into() {
            self.0 = order;
        }
    }

    /// Takes the names a window saved, in their order, skipping any it
    /// doesn't know. A section the save lacks, such as one added since,
    /// goes back after the section it follows by default. Environment
    /// comes first whatever was saved, as a window that let it move may
    /// have saved it elsewhere.
    fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut order: Vec<Section> = Vec::with_capacity(Section::ALL.len());
        for name in names {
            if let Some(section) = Section::ALL
                .into_iter()
                .find(|section| section.saved_name() == name)
                && !order.contains(&section)
            {
                order.push(section);
            }
        }
        for (index, section) in Section::ALL.into_iter().enumerate() {
            if order.contains(&section) {
                continue;
            }
            let at = Section::ALL[..index]
                .iter()
                .rev()
                .find_map(|previous| order.iter().position(|known| known == previous))
                .map_or(0, |position| position + 1);
            order.insert(at, section);
        }
        lead_with_environment(&mut order);
        Self(order.try_into().unwrap_or(Section::ALL))
    }
}

/// Moves Environment to the front of `order`, keeping the rest in order.
fn lead_with_environment(order: &mut [Section]) {
    if let Some(at) = order
        .iter()
        .position(|section| *section == Section::Environment)
    {
        order[..=at].rotate_right(1);
    }
}

impl serde::Serialize for Order {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.0
                .iter()
                .map(|section| section.saved_name())
                .chain([Self::CHANGES_LEAD]),
        )
    }
}

impl<'de> serde::Deserialize<'de> for Order {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let names = Vec::<String>::deserialize(deserializer)?;
        let order = Self::from_names(names.iter().map(String::as_str));
        let arranged = names.iter().any(|name| name == Self::CHANGES_LEAD);
        Ok(if order.0 == Section::FORMER_DEFAULT && !arranged {
            Self::default()
        } else {
            order
        })
    }
}

/// Which sections are expanded, the order they stack in, and the workspace
/// section's view. Kept with the window, so the inspector reopens as it was
/// left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Sections {
    /// Whether the Environment section lists the project, folder and
    /// branch beneath the device.
    environment: bool,
    plan: bool,
    bot: bool,
    #[serde(alias = "pull_requests")]
    work: bool,
    agents: bool,
    running: bool,
    scheduled: bool,
    mentioned: bool,
    /// Whether the workspace section is open, saved under a new name since a
    /// chat's Git view opens on a summary rather than a tall list; `None`
    /// until it is chosen under that name.
    #[serde(rename = "workspace_summary")]
    workspace: Option<bool>,
    /// The section's choice saved before the summary, which still decides
    /// for the Files view, whose tree is as tall as it was. It is kept until
    /// the section is opened or closed again.
    #[serde(rename = "workspace", skip_serializing_if = "Option::is_none")]
    legacy_workspace: Option<bool>,
    problems: bool,
    locations: bool,
    pub workspace_view: WorkspaceView,
    /// Whether a long Work list lists its many merged pull requests beneath
    /// the row they fold into.
    pub merged_shown: bool,
    pub order: Order,
}

impl Default for Sections {
    /// A line or two summing up the worktree's changes, then what the
    /// conversation did, expanded. The file list is a click away rather than
    /// a tall tree above it.
    fn default() -> Self {
        Self {
            environment: false,
            plan: true,
            bot: true,
            work: true,
            agents: true,
            running: true,
            scheduled: true,
            mentioned: false,
            workspace: None,
            legacy_workspace: None,
            problems: true,
            locations: true,
            workspace_view: WorkspaceView::default(),
            merged_shown: false,
            order: Order::default(),
        }
    }
}

impl Sections {
    pub fn is_open(self, section: Section) -> bool {
        match section {
            Section::Environment => self.environment,
            Section::Plan => self.plan,
            Section::Bot => self.bot,
            Section::Work => self.work,
            Section::Agents => self.agents,
            Section::Running => self.running,
            Section::Scheduled => self.scheduled,
            Section::Mentioned => self.mentioned,
            Section::Workspace => self.workspace_open_in(self.workspace_view),
            Section::Problems => self.problems,
            Section::Locations => self.locations,
        }
    }

    /// Whether the workspace section is open while it shows `view`. A choice
    /// saved before the summary still holds for the Files tree; the Git view
    /// opens on its summary.
    pub fn workspace_open_in(self, view: WorkspaceView) -> bool {
        self.workspace_open_with(|| view)
    }

    /// [`Self::workspace_open_in`] for a view that takes work to find, asked
    /// for only when the answer depends on it.
    fn workspace_open_with(self, view: impl FnOnce() -> WorkspaceView) -> bool {
        self.workspace.unwrap_or_else(|| {
            self.legacy_workspace.unwrap_or(true) || view() == WorkspaceView::SourceControl
        })
    }

    pub fn set_open(&mut self, section: Section, open: bool) {
        *match section {
            Section::Environment => &mut self.environment,
            Section::Plan => &mut self.plan,
            Section::Bot => &mut self.bot,
            Section::Work => &mut self.work,
            Section::Agents => &mut self.agents,
            Section::Running => &mut self.running,
            Section::Scheduled => &mut self.scheduled,
            Section::Mentioned => &mut self.mentioned,
            Section::Workspace => {
                self.workspace = Some(open);
                self.legacy_workspace = None;
                return;
            }
            Section::Problems => &mut self.problems,
            Section::Locations => &mut self.locations,
        } = open;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Toggle(Section),
    /// Move `section` of `card`'s inspector to just before `before`, or
    /// after the last section it shows, for every inspector in the window.
    Move {
        card: CardId,
        section: Section,
        before: Option<Section>,
    },
    /// A press on `section`'s grip, which takes keyboard focus, so Alt+Up
    /// and Alt+Down move the section from there.
    Grip {
        card: CardId,
        section: Section,
    },
    /// Choose the workspace section's view globally, expanding it.
    Show(WorkspaceView),
    /// Choose `card`'s inspector's workspace view without changing other panes.
    ShowIn {
        card: CardId,
        view: WorkspaceView,
    },
    /// Search the files of `card`'s worktree, or go back from that to the
    /// view it took the place of.
    ToggleSearch(CardId),
    /// Fold or unfold `card`'s workspace section in that pane only, where
    /// its pane follows no conversation; see
    /// [`Cagents::workspace_folds_in_pane`].
    ToggleInPane(CardId),
    /// Show `card`'s uncommitted changes and put the keyboard in the commit
    /// box above them.
    Commit(CardId),
    /// `card`'s commit box is to take the keyboard, now or as soon as its
    /// changes are read; see [`Cagents::commit_box_due`].
    FocusCommitBox(CardId),
}

/// How long a commit box still takes the keyboard once its changes are
/// read. Later than that the reader has gone on with something else.
const COMMIT_BOX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The space between an expanded section and the header after it, in place
/// of a rule. With the list's own padding above it and the header's below,
/// it reads as the gap between Projects' groups. Collapsed headers follow
/// one another without it, as rows of one list.
const SECTION_GAP: f32 = space::S;

/// A header's count and the tone of its badge, which says what kind of
/// count it is.
type Count = (String, crate::ui_controls::CountTone);

/// What a section's header says of it after its name: `description`, or else
/// its bare count.
fn spoken_state<'a>(
    description: Option<&'a str>,
    count: &'a Option<Count>,
) -> impl Iterator<Item = &'a str> {
    description
        .or(count.as_ref().map(|(count, _)| count.as_str()))
        .into_iter()
        .flat_map(|said| [", ", said])
}

/// What an open section shows, by how it meets the lines every section
/// shares. The card insets it, so a body keeps no space of its own at its
/// sides, nor above and below.
pub(super) enum Body<'a> {
    /// What has an edge: rows and their highlights, fields, tabs. Each keeps
    /// [`design::list::INSET`] inside its own edge, as a
    /// [`list_row`](crate::ui_controls::list_row) does.
    Rows(Element<'a, Message>),
    /// What has none: text, and controls beside it.
    Text(Element<'a, Message>),
}

impl<'a> Body<'a> {
    fn inset(self) -> Element<'a, Message> {
        let (content, sides) = match self {
            Self::Rows(content) => (content, 0.0),
            Self::Text(content) => (content, design::list::INSET),
        };
        widget::container(content)
            .padding([space::XS, sides])
            .width(Length::Fill)
            .into()
    }
}

/// `content` between the gutters that the inspector's column keeps.
fn within_gutters<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::container(content.into())
        .padding([0.0, super::pane_inspector::CARD_GAP])
        .width(Length::Fill)
        .into()
}

pub(super) struct Pane<'a> {
    pub(super) section: Section,
    pub(super) title: Cow<'a, str>,
    /// More about the title, on hover: the branch's upstream and path.
    pub(super) tip: Option<String>,
    /// What the section is spoken as where its title names something else:
    /// the view a branch-titled workspace section shows, with its branch.
    pub(super) spoken: Option<String>,
    pub(super) count: Option<Count>,
    /// What the section is about, after its title: the work whose changes
    /// or files it shows, and its glyph.
    pub(super) scope: Option<(widget::icon::Handle, String)>,
    /// Spoken after the title: what the count and its tone mean, or a state
    /// that no count shows.
    pub(super) description: Option<String>,
    pub(super) controls: Vec<Element<'a, Message>>,
    /// A control shown before the grip while the pointer is on the header
    /// or focus is in it, such as Work's search.
    pub(super) revealed: Option<Element<'a, Message>>,
    /// What the workspace section adds to the card's own header where it
    /// heads the card.
    pub(super) head: Option<Head<'a>>,
    pub(super) body: Option<Body<'a>>,
}

/// What the workspace section puts in the card's header, which stays in view
/// above the sections that scroll.
pub(super) struct Head<'a> {
    /// Beside the actions on the pane's folder, and in their menu.
    bar: super::inspector_toolbar::Extras<'a>,
    /// The views of the checkout, on a line of their own over the one shown.
    tabs: Option<Element<'a, Message>>,
}

/// The control ID of `card`'s inspector's header for `section`, which a
/// command revealing the section scrolls to.
pub(super) fn section_header_id(card: CardId, section: Section) -> widget::Id {
    card_control_id(card, &format!("inspector.section.{section:?}"))
}

/// The control ID of the grip that moves `section` of `card`'s inspector,
/// which keeps focus as the section moves under the keyboard.
pub(super) fn section_grip_id(card: CardId, section: Section) -> widget::Id {
    card_control_id(card, &format!("inspector.grip.{section:?}"))
}

/// The control ID of the disclosure chevron for `section` of `card`'s
/// inspector, which receives keyboard focus if the section's grip disappears
/// while focused.
pub(super) fn section_chevron_id(card: CardId, section: Section) -> widget::Id {
    card_control_id(card, &format!("inspector.chevron.{section:?}"))
}

/// The room a section header's title keeps from the header's controls, its
/// button's inset included.
const HEADER_TITLE_ROOM: f32 = 76.0;

/// The width of a header's row of controls in an inspector `width` wide.
fn header_row(width: f32) -> f32 {
    width - 2.0 * super::pane_inspector::CARD_GAP
}

/// How many controls fit beside the title of a section's header in an
/// inspector `width` wide, the disclosure chevron included.
fn header_slots(width: f32) -> usize {
    let slots = (header_row(width) - HEADER_TITLE_ROOM) / (design::DENSE_ROW_HEIGHT + space::XXS);
    slots.max(1.0) as usize
}

/// The card's first line: what it is about, then its controls together at the
/// trailing edge. It is as tall as the toggle that ends it, whatever else it
/// holds, so the toggle stays where the closed inspector's floats.
fn head_row<'a>(
    disclosure: Element<'a, Message>,
    controls: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::container(
        widget::row::with_children(vec![
            widget::container(disclosure)
                .width(Length::Fill)
                .align_x(Alignment::Start)
                .into(),
            widget::row::with_children(controls)
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .height(design::PRIMARY_CONTROL_SIZE)
        .width(Length::Fill),
    )
    .padding(Padding::from([space::XS, 0.0]).right(super::pane_inspector::CARD_PADDING))
    .width(Length::Fill)
    .into()
}

impl Cagents {
    /// Whether `card`'s workspace section folds in its pane alone: the pane
    /// follows no conversation's pull requests or worktrees, as a terminal
    /// or editor doesn't. The window's fold, which the chats' inspectors
    /// share, doesn't apply to it then: it opens unless folded in this pane,
    /// so an editor or terminal shows its files and changes at once, even
    /// beside an editor's Problems or Locations, whose folds stay the
    /// window's. This depends on the pane and the settings, never on what
    /// has loaded, so the section does not fold away when a list arrives.
    ///
    /// A chat's inspector shows the section only while it searches, which
    /// its fold here ends.
    fn workspace_folds_in_pane(&self, card: CardId) -> bool {
        !self.inspects_checkout(card) || !self.tracks_work(card) && !self.tracks_mentions(card)
    }

    /// Whether `card`'s inspector lists its checkout's changes and files:
    /// every pane's but a chat's. A chat's inspector holds what its agent is
    /// doing; its bar's View changes opens the changes in an editor beside
    /// it, whose inspector lists them, and the palette's search of the
    /// files shows in it only while it searches.
    pub(super) fn inspects_checkout(&self, card: CardId) -> bool {
        !matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Chat(_))
        )
    }

    /// The height of the window beneath the header, above the status bar,
    /// which each pane and the inspector have: what a chat pane gives a
    /// request a share of.
    pub(super) fn body_height(&self) -> f32 {
        let status = if self.settings.show_status_bar {
            super::account_ui::STATUS_BAR_HEIGHT
        } else {
            0.0
        };
        self.window_geometry.height - design::HEADER_HEIGHT - design::BORDER_WIDTH - status
    }

    pub(super) fn workspace_open(&self, card: CardId) -> bool {
        if !self.inspects_checkout(card) {
            return self.pane_inspectors.workspace_view(card) == Some(WorkspaceView::Search)
                && !self.pane_inspectors.workspace_folded(card);
        }
        if self.workspace_folds_in_pane(card) {
            !self.pane_inspectors.workspace_folded(card)
        } else {
            self.context_sections
                .workspace_open_with(|| self.workspace_view_for(card))
        }
    }

    /// Whether `section` is open, the workspace section judged by the view
    /// it shows, which a folder makes Files whatever was saved.
    fn section_open(&self, section: Section) -> bool {
        match section {
            Section::Workspace => self
                .context_sections
                .workspace_open_in(self.workspace_view()),
            section => self.context_sections.is_open(section),
        }
    }

    /// The workspace view shown by `card`'s inspector: a plain folder always
    /// shows Files; otherwise `card`'s own per-pane view if chosen, falling
    /// back to the window's saved default.
    pub(super) fn workspace_view_for(&self, card: CardId) -> WorkspaceView {
        self.pane_inspectors
            .workspace_view(card)
            .unwrap_or(self.context_sections.workspace_view)
            .within(self.lists_git(card))
    }

    /// Whether `card`'s inspector is on a Git worktree, not a plain folder.
    fn lists_git(&self, card: CardId) -> bool {
        let scope = self.work_summary(card).scope;
        !self
            .pane_worktree_key(card, &scope)
            .map_or_else(|| self.active_folder_scope(), |key| self.folder_scope(&key))
    }

    /// Whether any visible inspector currently has its Workspace section open
    /// on Files for `key`.
    pub(super) fn worktree_shows_files(&self, key: &ActiveWorktreeKey) -> bool {
        if self.folder_scope(key) {
            return true;
        }
        let primary = self.sidebar_state.active_worktree() == Some(key);
        let shows_card = |card: CardId| {
            if !self.workspace_open(card) || self.workspace_view_for(card) != WorkspaceView::Files {
                return false;
            }
            let scope = self.work_summary(card).scope;
            match self.pane_worktree_key(card, &scope) {
                Some(card_key) => card_key == *key,
                None => primary && self.pane_inspectors.source_control() == Some(card),
            }
        };
        self.pane_inspectors
            .source_control()
            .is_some_and(shows_card)
            || self
                .workspace
                .mounted_visibility()
                .any(|(card, _)| self.pane_inspectors.is_visible(card) && shows_card(card))
    }

    /// Whether any visible inspector currently has its Workspace section open
    /// on Files for any worktree.
    pub(super) fn any_inspector_shows_files(&self) -> bool {
        let shows = |card: CardId| {
            self.workspace_open(card) && self.workspace_view_for(card) == WorkspaceView::Files
        };
        self.pane_inspectors.source_control().is_some_and(shows)
            || self
                .workspace
                .mounted_visibility()
                .any(|(card, _)| self.pane_inspectors.is_visible(card) && shows(card))
    }

    /// The workspace section's view while any open inspector has it expanded.
    /// Prefers the primary inspector's view when it is open.
    pub(super) fn workspace_view_shown(&self) -> Option<WorkspaceView> {
        self.workspace_card_shown()
            .map(|card| self.workspace_view_for(card))
    }

    /// Whether any open inspector has its workspace section expanded, without
    /// finding which view it shows: that looks its folder up among every
    /// worktree, and this is asked after every message.
    pub(super) fn workspace_shown(&self) -> bool {
        self.workspace_card_shown().is_some()
    }

    fn workspace_card_shown(&self) -> Option<CardId> {
        self.pane_inspectors
            .source_control()
            .filter(|&card| self.workspace_open(card))
            .or_else(|| {
                self.workspace
                    .mounted_visibility()
                    .map(|(card, _)| card)
                    .find(|&card| {
                        self.pane_inspectors.is_visible(card) && self.workspace_open(card)
                    })
            })
    }

    pub(super) fn workspace_view(&self) -> WorkspaceView {
        if let Some(card) = self
            .pane_inspectors
            .source_control()
            .or_else(|| self.workspace.focused())
        {
            return self.workspace_view_for(card);
        }
        self.context_sections
            .workspace_view
            .within(!self.active_folder_scope())
    }

    pub(super) fn handle_context_section(&mut self, action: Action) -> Task<Message> {
        let before = self.workspace_view_shown();
        let before_any_files = self.any_inspector_shows_files();
        let mut save_settings = true;
        let mut focus = Task::none();
        match action {
            Action::Grip { card, section } => {
                return iced::widget::operation::focus(section_grip_id(card, section))
                    .map(cosmic::Action::App);
            }
            Action::Move {
                card,
                section,
                before,
            } => {
                let shown = self.context_section_order(card);
                let was = self.context_sections.order;
                self.context_sections.order.place(section, before, &shown);
                if self.context_sections.order == was {
                    return Task::none();
                }
                // The grip stays under the keyboard as its section moves. The
                // workspace section has none once it heads the card.
                let target = if section == Section::Workspace && self.workspace_heads(card) {
                    section_header_id(card, section)
                } else {
                    section_grip_id(card, section)
                };
                let focus = iced::widget::operation::focus(target).map(cosmic::Action::App);
                return Task::batch([self.save_settings_task(false), focus]);
            }
            Action::Toggle(section) => {
                let open = !self.section_open(section);
                self.context_sections.set_open(section, open);
                self.release_undrawn_agents_holds();
            }
            Action::ToggleInPane(card) => {
                // A pane that has since gained Work folds with the window.
                if !self.workspace_folds_in_pane(card) {
                    return Task::none();
                }
                let folded = self.workspace_open(card);
                self.pane_inspectors.set_workspace_folded(card, folded);
                save_settings = false;
                // A chat's search goes with its header, which had the
                // keyboard; the card's header takes it.
                if folded && !self.inspects_checkout(card) {
                    focus = iced::widget::operation::focus(section_header_id(
                        card,
                        Section::Environment,
                    ))
                    .map(cosmic::Action::App);
                }
            }
            Action::Show(view) => {
                let any_git = !self.active_folder_scope()
                    || self
                        .inspector_sources
                        .entries
                        .keys()
                        .any(|key| !self.folder_scope(key));
                if view == WorkspaceView::SourceControl && !any_git {
                    return Task::none();
                }
                self.context_sections.workspace_view = view;
                if let Some(card) = self
                    .pane_inspectors
                    .source_control()
                    .or_else(|| self.workspace.focused())
                {
                    self.pane_inspectors.clear_workspace_view(card);
                    self.pane_inspectors.set_workspace_folded(card, false);
                }
                self.context_sections.set_open(Section::Workspace, true);
            }
            Action::ShowIn { card, view } => {
                // A chat's inspector searches the files, and lists none.
                if view != WorkspaceView::Search && !self.inspects_checkout(card) {
                    return Task::none();
                }
                if view == WorkspaceView::SourceControl && !self.lists_git(card) {
                    return Task::none();
                }
                let from = self.workspace_view_for(card);
                if view == WorkspaceView::Search && from != view {
                    self.pane_inspectors.set_searched_from(card, from);
                }
                self.pane_inspectors.set_workspace_view(card, view);
                if self.workspace_folds_in_pane(card) {
                    self.pane_inspectors.set_workspace_folded(card, false);
                    save_settings = false;
                } else if !self.workspace_open(card) {
                    self.context_sections.set_open(Section::Workspace, true);
                } else {
                    save_settings = false;
                }
            }
            Action::ToggleSearch(card) => {
                let searching = self.workspace_open(card)
                    && self.workspace_view_for(card) == WorkspaceView::Search;
                if searching {
                    let view = self
                        .pane_inspectors
                        .searched_from(card)
                        .unwrap_or(WorkspaceView::SourceControl)
                        .within(self.lists_git(card));
                    return self.handle_context_section(Action::ShowIn { card, view });
                }
                let show = self.handle_context_section(Action::ShowIn {
                    card,
                    view: WorkspaceView::Search,
                });
                return Task::batch([
                    show,
                    // Asked for apart, so the field it goes to is drawn.
                    cosmic::task::message(Message::FileSearch(
                        card,
                        crate::project_search_ui::Action::Field { select: true },
                    )),
                ]);
            }
            Action::Commit(card) => {
                if !self.pane_can_commit(card) {
                    return Task::none();
                }
                self.pane_inspectors
                    .set_workspace_view(card, WorkspaceView::SourceControl);
                let reveal = self.reveal_context_section(card, Section::Workspace);
                // Asked for apart, so it follows whatever gives the pane
                // the keyboard as the palette closes.
                return Task::batch([
                    reveal,
                    cosmic::task::message(Message::ContextSection(Action::FocusCommitBox(card))),
                ]);
            }
            Action::FocusCommitBox(card) => return self.focus_commit_box(card),
        }
        let save = if save_settings {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        // Files read untracked paths source control does not, so a newly
        // shown view reads the worktree again.
        let shown = self.workspace_view_shown();
        let any_files = self.any_inspector_shows_files();
        let changed = shown.is_some() && (shown != before || any_files != before_any_files);
        let reload = match self.sidebar_state.active_worktree().cloned() {
            Some(key) if changed => self.reload_source_control(&key),
            _ => Task::none(),
        };
        let secondary = if changed {
            self.sync_inspector_sources()
        } else {
            Task::none()
        };
        Task::batch([save, reload, secondary, focus])
    }

    /// The worktree `card`'s inspector can commit in: one this window lists
    /// and reads, rather than a plain folder.
    fn commit_worktree(&self, card: CardId) -> Option<ActiveWorktreeKey> {
        if !self.pane_has_inspector(card) || !self.inspects_checkout(card) {
            return None;
        }
        self.pane_worktree_key(card, &self.work_summary(card).scope)
            .filter(|key| !self.folder_scope(key))
    }

    /// Whether `card` has a commit box to go to.
    pub(super) fn pane_can_commit(&self, card: CardId) -> bool {
        self.commit_worktree(card).is_some()
    }

    /// Puts the keyboard in `card`'s commit box, or, while its changes are
    /// still being read, waits for them. With nothing to commit there is no
    /// box, and the empty list says so.
    fn focus_commit_box(&mut self, card: CardId) -> Task<Message> {
        self.input_focus.commit_box = None;
        if self.workspace.focused() != Some(card) || !self.pane_inspectors.is_open(card) {
            return Task::none();
        }
        let Some(key) = self.commit_worktree(card) else {
            return Task::none();
        };
        let read = self
            .source_control_model(&key)
            .map(|source| &source.data_state);
        match read {
            Some(sidebar::SidebarDataState::Ready) => {
                let tab = if self.sidebar_state.changes_tab() == sidebar::ChangesTab::Changes {
                    Task::none()
                } else {
                    self.dispatch(Message::InspectorSidebar(
                        card,
                        SidebarAction::SetChangesTab {
                            key: key.clone(),
                            tab: sidebar::ChangesTab::Changes,
                        },
                    ))
                };
                // Asked of a box that isn't drawn, the keyboard would leave
                // the pane for nowhere.
                if !self
                    .source_control_model(&key)
                    .is_some_and(|source| sidebar::offers_commit(&self.sidebar_state, source))
                {
                    return tab;
                }
                let field =
                    sidebar::commit_message_focus_id_for(sidebar::PanelScope::Pane(card), &key);
                Task::batch([
                    tab,
                    crate::ui_controls::focus_and_reveal(
                        field,
                        super::pane_inspector::card_sections_id(card),
                    )
                    .map(cosmic::Action::App),
                ])
            }
            Some(sidebar::SidebarDataState::Error(_)) => Task::none(),
            Some(sidebar::SidebarDataState::Loading) | None => {
                self.input_focus.commit_box = Some((card, Instant::now()));
                Task::none()
            }
        }
    }

    /// Once the changes a commit box waits on are read, what gives it the
    /// keyboard. One that waited too long, or whose reader went on typing or
    /// pressing elsewhere, waits no more.
    pub(super) fn commit_box_due(&mut self) -> Option<Task<Message>> {
        let (card, since) = self.input_focus.commit_box?;
        if self.workspace.focused() != Some(card)
            || since.elapsed() > COMMIT_BOX_WAIT
            // Whoever has pressed something since is busy where they are.
            || self.input_focus.input_trace.pressed_since(since)
        {
            self.input_focus.commit_box = None;
            return None;
        }
        let key = self.commit_worktree(card)?;
        let read = self.source_control_model(&key)?;
        if matches!(read.data_state, sidebar::SidebarDataState::Loading) {
            return None;
        }
        self.input_focus.commit_box = None;
        Some(cosmic::task::message(Message::ContextSection(
            Action::FocusCommitBox(card),
        )))
    }

    /// Expands `section` and opens `card`'s inspector, for a command that
    /// shows its result there.
    pub(super) fn reveal_context_section(
        &mut self,
        card: CardId,
        section: Section,
    ) -> Task<Message> {
        if section == Section::Workspace && self.workspace_folds_in_pane(card) {
            // The window's fold doesn't decide this pane's: unfold it here.
            self.pane_inspectors.set_workspace_folded(card, false);
        } else if !self.section_open(section) {
            self.context_sections.set_open(section, true);
            // The same save as the inspector's, if it opens too.
            self.owe_projection(OwedProjection::full().saving_view());
        }
        self.set_pane_inspector_open(card, true)
    }

    /// Whether `card`'s inspector lists its chat's subagents now: shown,
    /// with its Agents section expanded and agents to list.
    pub(super) fn inspector_lists_agents(&self, card: CardId) -> bool {
        self.context_sections.is_open(Section::Agents)
            && self.pane_inspectors.is_visible(card)
            && self
                .inspected_chat(card)
                .is_some_and(chat_ui::Runtime::lists_agents)
    }

    /// Ends the hold the pointer took on an Agents section that is no
    /// longer drawn, folded or with its inspector closed: rows that are not
    /// drawn hear no pointer leave them, and a list reopened later must
    /// show its subagents' order then, not the one held before.
    pub(super) fn release_undrawn_agents_holds(&mut self) {
        let agents_open = self.context_sections.is_open(Section::Agents);
        let pane_inspectors = &self.pane_inspectors;
        for (card, runtime) in &mut self.cards {
            if let CardRuntime::Chat(runtime) = runtime
                && !(agents_open && pane_inspectors.is_visible(*card))
            {
                runtime.release_agents_hold();
            }
        }
    }

    /// `card`'s inspector's sections, in the order the reader stacked them.
    /// Plan, Work, Agents, Running, Scheduled and Mentioned are present only while they
    /// have something to list, so their coming and going moves nothing else
    /// in the order, as is a chat's workspace section, only while it
    /// searches; see [`Self::inspects_checkout`]. Also whether the workspace
    /// section heads the card, its header and Environment's being one; see
    /// [`Self::is_its_own_checkout`].
    fn context_panes(&self, card: CardId) -> (Vec<Pane<'_>>, bool) {
        let mut panes = Vec::with_capacity(Section::ALL.len());
        panes.push(self.environment_pane(card));
        panes.extend(self.plan_pane(card));
        panes.extend(self.bot_pane(card));
        let work = self.work_summary(card);
        let work_shown = self.work_shown(card, &work);
        let mentions_shown = self.mentions_shown(card, &work);
        if work_shown {
            panes.push(self.work_pane(card, work.count));
        }
        panes.extend(self.agents_pane(card));
        panes.extend(self.running_pane(card));
        panes.extend(self.scheduled_pane(card));
        if mentions_shown {
            panes.push(self.mentioned_pane(card, work.mentioned));
        }
        panes.extend(self.language_server_panes(card));
        let order = &self.context_sections.order;
        let checkout = self.inspects_checkout(card);
        let heads = checkout
            && !self.names_device(card)
            && self.is_its_own_checkout(card, &work.scope)
            && panes.iter().all(|pane| {
                pane.section == Section::Environment
                    || order.rank(pane.section) > order.rank(Section::Workspace)
            });
        if checkout || self.workspace_open(card) {
            panes.push(self.workspace_pane(card, work.scope, heads));
        }
        panes.sort_by_key(|pane| order.rank(pane.section));
        (panes, heads)
    }

    /// Whether `card`'s workspace section heads its inspector, its header
    /// pinned above the list the other sections scroll in.
    pub(super) fn workspace_heads(&self, card: CardId) -> bool {
        self.context_panes(card).1
    }

    /// Whether `card` runs on another device than this computer, or in
    /// another device's window, so its inspector has to say which.
    fn names_device(&self, card: CardId) -> bool {
        crate::device::is_remote() || self.card_elsewhere_device(card).is_some()
    }

    /// What the name heading `card`'s Environment section is of: another
    /// computer, with the device menu's icon, or a folder on this one.
    fn environment_icon(&self, card: CardId) -> Icon {
        if self.names_device(card) {
            Icon::computer(false)
        } else {
            Icon::Folder
        }
    }

    /// Whether the worktree `card`'s inspector shows for `scope` is the one
    /// the pane itself is in, so its branch names both. A chat may show the
    /// worktree its work is in instead.
    fn is_its_own_checkout(&self, card: CardId, scope: &pull_request_ui::WorkScope) -> bool {
        !matches!(scope, pull_request_ui::WorkScope::Removed(_))
            && self.pane_worktree_key(card, scope)
                == self
                    .quick_action_directory(card)
                    .and_then(|directory| self.worktree_at(directory))
                    .or_else(|| self.pane_outside_folder(card))
    }

    /// Which sections `card`'s inspector shows, in order.
    pub(super) fn context_section_order(&self, card: CardId) -> Vec<Section> {
        self.context_panes(card)
            .0
            .into_iter()
            .map(|pane| pane.section)
            .collect()
    }

    /// What `card`'s inspector holds: its sections at their content's height,
    /// which scroll as one past the height the pane has, and move
    /// where the reader drags them, beneath one header that stays at the
    /// top and ends with `toggle`. That is Environment's, naming where the
    /// pane works, or, where the workspace section comes first and shows the
    /// very checkout Environment would name, the workspace section's own,
    /// with Environment's details beneath it while they are asked for.
    pub(super) fn context_card_view<'a>(
        &'a self,
        card: CardId,
        toggle: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let (panes, heads) = self.context_panes(card);
        let headed = |section: Section| heads && section == Section::Workspace;
        let last = panes.len().saturating_sub(1);
        // Environment stays first, so the rest move only among two or more.
        let movable = panes
            .iter()
            .filter(|pane| pane.section != Section::Environment)
            .nth(1)
            .is_some();
        // A header short of room does without its grip: the section moves
        // again once the inspector is wider.
        let slots = header_slots(self.pane_inspector_width(card));
        let grips: Vec<Section> = panes
            .iter()
            .filter(|pane| {
                let controls = pane.controls.len() + if pane.revealed.is_some() { 2 } else { 0 };
                movable
                    && pane.section != Section::Environment
                    && !headed(pane.section)
                    && controls + 2 <= slots
            })
            .map(|pane| pane.section)
            .collect();
        // Watch every section drawn beneath Environment, so focus transfers
        // to its chevron when its grip disappears without attempting to focus
        // a vanished section's chevron. The card's own header is one button,
        // chevron and all.
        let grip_fallbacks = Section::ALL
            .into_iter()
            .filter(|&section| {
                section != Section::Environment && panes.iter().any(|pane| pane.section == section)
            })
            .map(|section| {
                (
                    grips
                        .contains(&section)
                        .then(|| section_grip_id(card, section)),
                    if headed(section) {
                        section_header_id(card, section)
                    } else {
                        section_chevron_id(card, section)
                    },
                )
            })
            .collect();
        let mut toggle = Some(toggle);
        let mut blocks: Vec<(Section, Element<'_, Message>)> = Vec::with_capacity(panes.len());
        let mut head = None;
        let mut details = None;
        for (index, mut pane) in panes.into_iter().enumerate() {
            let section = pane.section;
            let body = pane.body.take();
            if heads && section == Section::Environment {
                details = body;
                continue;
            }
            let open = body.is_some();
            let header: Element<'_, Message> = if headed(section) {
                head = Some(self.workspace_head(card, pane, open, toggle.take()));
                iced::widget::Space::new().into()
            } else if section == Section::Environment {
                self.environment_header(card, pane.title, pane.tip, open, toggle.take())
            } else {
                let Pane {
                    title,
                    tip,
                    spoken,
                    count,
                    scope,
                    description,
                    controls,
                    revealed,
                    ..
                } = pane;
                self.section_header_in(
                    card,
                    section,
                    title,
                    tip,
                    spoken,
                    count,
                    scope,
                    description,
                    controls,
                    revealed,
                    open,
                    grips.contains(&section),
                )
            };
            let mut block = widget::column::with_capacity(2)
                .push(header)
                .width(Length::Fill);
            block = block.push_maybe(body.map(Body::inset));
            // An expanded section is set apart from the header after it;
            // collapsed headers follow one another as rows of one list.
            let gap = if open && index != last {
                SECTION_GAP
            } else {
                0.0
            };
            blocks.push((
                section,
                widget::container(block)
                    .padding(Padding::ZERO.bottom(gap))
                    .width(Length::Fill)
                    .into(),
            ));
        }
        // The header holds the pane's controls and the toggle that closes
        // the inspector, so it stays in view above the sections that scroll,
        // and none moves above it.
        let header = match head {
            Some(head) => {
                let mut header = widget::column::with_capacity(2)
                    .push(head)
                    .width(Length::Fill);
                if let Some(details) = details {
                    header = header.push(
                        widget::container(details.inset())
                            .padding(Padding::ZERO.bottom(SECTION_GAP))
                            .width(Length::Fill),
                    );
                }
                Some(header.into())
            }
            None => (blocks.first().map(|(section, _)| *section) == Some(Section::Environment))
                .then(|| blocks.remove(0).1),
        };
        let modal_free = !self.modal_is_open();
        let sections = crate::section_reorder::scrolled(
            header.map(within_gutters),
            blocks,
            modal_free,
            move |section, before| {
                Message::ContextSection(Action::Move {
                    card,
                    section,
                    before,
                })
            },
            // Arrow keys move between the card's rows, across its sections,
            // revealing a row through the scrollable.
            |sections| {
                crate::interaction::retain_row_focus(
                    crate::interaction::overflow_fade_y(
                        widget::scrollable(
                            widget::container(within_gutters(sections))
                                .padding(Padding::ZERO.bottom(space::XS))
                                .width(Length::Fill),
                        )
                        .id(super::pane_inspector::card_sections_id(card))
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .width(Length::Fill)
                        .height(Length::Shrink),
                        design::base,
                    ),
                    modal_free,
                    Some(section_header_id(card, Section::Workspace)),
                )
            },
        );
        let sections = crate::interaction::focus_fallbacks(sections, grip_fallbacks);
        crate::interaction::keyboard_list(sections, true)
    }

    /// The grip that moves `section`, shown while the pointer is on its
    /// header or the grip has focus, the height of the header's row.
    fn section_grip<'a>(
        &self,
        card: CardId,
        section: Section,
        spoken: &str,
    ) -> Element<'a, Message> {
        let button = crate::ui_controls::icon_button(
            Icon::Grip,
            // Alt with an arrow key is the grip's own, not a shortcut the
            // reader can rebind, so it is described rather than shown.
            crate::interaction::RichTip::new(format!("Move {spoken}"))
                .note("Drag to reorder, or press Alt with an arrow key."),
        )
        .id(section_grip_id(card, section))
        .name(format!("Move {spoken} section, Alt with an arrow key"))
        .on_press_maybe(
            (!self.modal_is_open())
                .then_some(Message::ContextSection(Action::Grip { card, section })),
        )
        .dense();
        crate::section_reorder::grip(button, section)
    }

    /// The Environment section's header where it heads the card: the device
    /// the pane works on, or, on this computer, the folder it is in, whose
    /// disclosure lists the project, folder and branch beneath, then
    /// `toggle`, over the actions on the pane's folder. It has no grip: the
    /// section always heads the inspector.
    fn environment_header<'a>(
        &'a self,
        card: CardId,
        title: Cow<'a, str>,
        tip: Option<String>,
        open: bool,
        toggle: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let icon = self.environment_icon(card);
        let name = format!(
            "{title}, environment, {}",
            if open { "expanded" } else { "collapsed" }
        );
        let label = crate::ui_controls::leading(
            Some(crate::ui_controls::passive_icon(
                icon.handle(),
                design::ROW_ICON_SIZE,
            )),
            crate::ui_controls::FadeText::heading(title),
        );
        let disclosure = self.head_disclosure(
            section_header_id(card, Section::Environment),
            label.into(),
            name,
            tip,
            open,
            Action::Toggle(Section::Environment),
        );
        widget::column::with_children(vec![
            head_row(disclosure, toggle.into_iter().collect()),
            self.inspector_bar(card, None, super::inspector_toolbar::Extras::default()),
        ])
        .width(Length::Fill)
        .into()
    }

    /// The workspace section's header where it heads the card: the branch,
    /// which folds the section, and `toggle`, over the actions on the pane's
    /// folder, over the views of the checkout.
    fn workspace_head<'a>(
        &'a self,
        card: CardId,
        pane: Pane<'a>,
        open: bool,
        toggle: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let spoken = pane.spoken.unwrap_or_else(|| pane.title.to_string());
        let mut name = format!(
            "{spoken} section, {}",
            if open { "expanded" } else { "collapsed" }
        );
        let heading: Element<'a, Message> =
            crate::ui_controls::FadeText::heading(pane.title).into();
        name.extend(spoken_state(pane.description.as_deref(), &pane.count));
        let label = match pane.count {
            Some((count, tone)) => crate::ui_controls::trailing(
                heading,
                crate::ui_controls::count_badge(count, tone),
                space::XS,
            ),
            None => heading,
        };
        let fold = if self.workspace_folds_in_pane(card) {
            Action::ToggleInPane(card)
        } else {
            Action::Toggle(Section::Workspace)
        };
        let disclosure = self.head_disclosure(
            section_header_id(card, Section::Workspace),
            label,
            name,
            pane.tip,
            open,
            fold,
        );
        let details = self.context_sections.is_open(Section::Environment);
        let (bar, tabs) = pane
            .head
            .map_or_else(Default::default, |head| (head.bar, head.tabs));
        let mut controls = pane.controls;
        controls.extend(toggle);
        widget::column::with_capacity(3)
            .push(head_row(disclosure, controls))
            .push(self.inspector_bar(card, Some(details), bar))
            .push_maybe(tabs.map(|tabs| {
                widget::container(tabs)
                    .padding(Padding::ZERO.bottom(space::XS))
                    .width(Length::Fill)
            }))
            .width(Length::Fill)
            .into()
    }

    /// The button that leads the card's header: `label` and a chevron after
    /// it, which `press` folds or unfolds.
    fn head_disclosure<'a>(
        &self,
        id: widget::Id,
        label: Element<'a, Message>,
        name: String,
        tip: Option<String>,
        open: bool,
        press: Action,
    ) -> Element<'a, Message> {
        let chevron = if open {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };
        let label = crate::ui_controls::trailing(
            label,
            crate::ui_controls::passive_icon(chevron.handle(), design::COMPACT_ICON_SIZE),
            space::XS,
        );
        let disclosure = widget::button::custom(widget::container(label).center_y(Length::Fill))
            .name(name)
            .id(id)
            .class(crate::ui_controls::control_style(false, None))
            .padding([0.0, design::list::INSET])
            .height(design::PRIMARY_CONTROL_SIZE)
            .on_press_maybe((!self.modal_is_open()).then_some(Message::ContextSection(press)));
        match tip {
            Some(tip) => crate::interaction::tooltip(disclosure, tip),
            None => disclosure.into(),
        }
    }

    /// A section's header, as the inspector card draws it.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn section_header<'a>(
        &self,
        card: CardId,
        section: Section,
        title: Cow<'a, str>,
        tip: Option<String>,
        spoken: Option<String>,
        count: Option<Count>,
        scope: Option<(widget::icon::Handle, String)>,
        description: Option<String>,
        controls: Vec<Element<'a, Message>>,
        open: bool,
    ) -> Element<'a, Message> {
        self.section_header_in(
            card,
            section,
            title,
            tip,
            spoken,
            count,
            scope,
            description,
            controls,
            None,
            open,
            true,
        )
    }

    /// A section's header, with a grip when the section is `movable`.
    #[allow(clippy::too_many_arguments)]
    fn section_header_in<'a>(
        &self,
        card: CardId,
        section: Section,
        title: Cow<'a, str>,
        tip: Option<String>,
        spoken: Option<String>,
        count: Option<Count>,
        scope: Option<(widget::icon::Handle, String)>,
        description: Option<String>,
        controls: Vec<Element<'a, Message>>,
        revealed: Option<Element<'a, Message>>,
        open: bool,
        movable: bool,
    ) -> Element<'a, Message> {
        // Every section keeps its disclosure, expanded or not. A workspace
        // section in a pane that follows no conversation folds in that pane
        // only; see `workspace_folds_in_pane`.
        let spoken = spoken.unwrap_or_else(|| title.to_string());
        let mut name = format!(
            "{spoken} section, {}",
            if open { "expanded" } else { "collapsed" }
        );
        let mut label: Vec<Element<'a, Message>> = Vec::with_capacity(4);
        let heading = crate::ui_controls::FadeText::section_heading(title);
        let heading: Element<'a, Message> = match tip {
            Some(tip) => crate::interaction::tooltip(heading, tip),
            None => heading.into(),
        };
        name.extend(spoken_state(description.as_deref(), &count));
        label.push(match count {
            Some((count, tone)) => crate::ui_controls::trailing(
                heading,
                crate::ui_controls::count_badge(count, tone),
                space::XS,
            ),
            None => heading,
        });
        let has_scope = scope.is_some();
        if let Some((icon, scope)) = scope {
            name.push_str(", for ");
            name.push_str(&scope);
            label.push(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(icon, design::COMPACT_ICON_SIZE),
                    crate::ui_controls::FadeText::caption(scope)
                        .least(24.0)
                        .into(),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
            );
        }
        if !has_scope {
            label.push(iced::widget::Space::new().width(Length::Fill).into());
        }
        let toggle = if section == Section::Workspace && self.workspace_folds_in_pane(card) {
            Action::ToggleInPane(card)
        } else {
            Action::Toggle(section)
        };
        let toggle_action = (!self.modal_is_open()).then_some(Message::ContextSection(toggle));
        let toggle = widget::button::custom(
            widget::container(
                widget::row::with_children(label)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .center_y(Length::Fill),
        )
        .name(name)
        .id(section_header_id(card, section))
        .class(crate::ui_controls::control_style(false, None))
        .padding([0.0, design::list::INSET])
        .height(design::DENSE_ROW_HEIGHT)
        .width(Length::Fill)
        .on_press_maybe(toggle_action.clone());
        // The header's controls, then the grip that moves the section, shown
        // on hover or focus before them so its absence leaves no gap among
        // them, then the disclosure chevron, which stays in place whether the
        // section is expanded or not, at the far right in one column with
        // every other section's, as Projects' are.
        let region = crate::ui_controls::hover_reveal::Region::new();
        let mut row = Vec::with_capacity(controls.len() + 3);
        row.push(toggle.into());
        // The grip names the section, not the branch a workspace's title
        // adds, and leads the hover cluster. A section with no other beneath
        // Environment to move past has none.
        if movable {
            let named = match section {
                Section::Workspace => self.workspace_view_for(card).label(),
                _ => &spoken,
            };
            row.push(crate::ui_controls::hover_reveal::reveal(
                self.section_grip(card, section, named),
                &region,
            ));
        }
        if let Some(revealed) = revealed {
            row.push(crate::ui_controls::hover_reveal::reveal(revealed, &region));
        }
        row.extend(controls);
        let chevron = if open {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };
        let tip = format!("{} {spoken}", if open { "Collapse" } else { "Expand" });
        let disclosure = widget::button::custom(
            widget::container(crate::ui_controls::passive_icon(
                chevron.handle(),
                design::COMPACT_ICON_SIZE,
            ))
            .center(Length::Fill),
        )
        .name(tip.clone())
        .id(section_chevron_id(card, section))
        .class(crate::ui_controls::control_style(false, None))
        .padding(0)
        .width(Length::Fixed(design::DENSE_ROW_HEIGHT))
        .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
        .on_press_maybe(toggle_action);
        row.push(crate::interaction::tooltip(disclosure, tip));
        crate::ui_controls::hover_reveal::region(
            widget::container(
                widget::row::with_children(row)
                    .spacing(space::XXS)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
            )
            .padding([space::XXS, 0.0])
            .width(Length::Fill),
            &region,
        )
    }

    /// `card`'s Environment section: where its pane works, which opens onto
    /// the project, folder and branch there. That is named by its device, or
    /// by its branch and project on this computer, where every pane without
    /// a device of its own is.
    fn environment_pane(&self, card: CardId) -> Pane<'_> {
        let elsewhere = self.card_elsewhere_device(card);
        let (title, tip) = if self.names_device(card) {
            (
                super::device_refusals::environment_computer(elsewhere),
                Some("Where this pane works".to_owned()),
            )
        } else {
            let place = self.pane_place(card);
            let bot_folder = self.is_bot_own_folder(card, &place);
            let label = self
                .bot_environment_label(card, &place)
                .unwrap_or(place.label);
            let tip = if bot_folder {
                Some("This bot's own folder".to_owned())
            } else {
                (!place.path.is_empty()).then_some(place.path)
            };
            (label.into(), tip)
        };
        let open = self.context_sections.is_open(Section::Environment);
        Pane {
            section: Section::Environment,
            title,
            tip,
            spoken: None,
            count: None,
            scope: None,
            description: None,
            controls: Vec::new(),
            revealed: None,
            head: None,
            body: open.then(|| Body::Text(self.environment_section(card, elsewhere.is_some()))),
        }
    }

    /// The bot ID when `card` works in cagents's own managed folder for a bot
    /// (`…/bots/<uuid>`), whose raw path is an internal storage detail.
    fn bot_own_folder_id(
        &self,
        card: CardId,
        place: &inspector_place::Place,
    ) -> Option<uuid::Uuid> {
        if place.branch.is_some() {
            return None;
        }
        let folder_id = self
            .quick_action_directory(card)
            .and_then(crate::automations::folder_bot)?;
        let bot_id = self.card_bot_id(card).unwrap_or(folder_id);
        (bot_id == folder_id && place.label == bot_id.to_string()).then_some(bot_id)
    }

    /// Whether `card` works in cagents's own managed folder for a bot
    /// (`…/bots/<uuid>`), whose raw path is an internal storage detail.
    fn is_bot_own_folder(&self, card: CardId, place: &inspector_place::Place) -> bool {
        self.bot_own_folder_id(card, place).is_some()
    }

    /// For a project-agnostic bot whose workspace folder is named by its UUID,
    /// prefer the bot's display name over the raw UUID in the Environment header.
    fn bot_environment_label(
        &self,
        card: CardId,
        place: &inspector_place::Place,
    ) -> Option<String> {
        let bot_id = self.bot_own_folder_id(card, place)?;
        Some(
            self.bot_display_name(card, bot_id)
                .unwrap_or_else(|| "Bot folder".to_owned()),
        )
    }

    /// The Environment section's details: the project and where its
    /// checkout is, the folder's path, and the branch with its upstream.
    fn environment_section(&self, card: CardId, elsewhere: bool) -> Element<'_, Message> {
        let place = self.pane_place(card);
        let bot_folder = self.is_bot_own_folder(card, &place);
        // What ends a row is secondary to its name.
        let trailing_room = (self.pane_inspector_width(card) * 0.4).min(160.0);
        let remote = elsewhere || crate::device::is_remote();
        let mut rows: Vec<Element<'_, Message>> = Vec::with_capacity(3);
        // A tooltip says in full what a narrow inspector cuts short.
        let detail = |icon: Icon, text: String, trailing: Option<String>| -> Element<'_, Message> {
            let whole = trailing
                .as_ref()
                .map_or_else(|| text.clone(), |trailing| format!("{text} · {trailing}"));
            let row = crate::ui_controls::leading(
                Some(crate::ui_controls::passive_icon(
                    icon.handle(),
                    design::ROW_ICON_SIZE,
                )),
                widget::container(crate::ui_controls::fade_text(text)).width(Length::Fill),
            )
            .push_maybe(trailing.map(|trailing| {
                widget::container(
                    crate::ui_controls::FadeText::caption(trailing)
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .max_width(trailing_room)
            }))
            .height(design::DENSE_ROW_HEIGHT);
            crate::interaction::tooltip(row, whole)
        };
        match place.project.clone() {
            Some(project) => {
                let display_project = self.bot_environment_label(card, &place).unwrap_or(project);
                rows.push(detail(
                    Icon::Folder,
                    display_project,
                    Some(if remote { "Remote" } else { "Local" }.to_owned()),
                ));
                let caption = if bot_folder {
                    "This bot's own folder".to_owned()
                } else {
                    place.path.clone()
                };
                let path = crate::ui_controls::on_label_column(
                    crate::ui_controls::FadeText::caption(caption.clone())
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .width(Length::Fill);
                rows.push(crate::interaction::tooltip(path, caption));
            }
            None => rows.push(detail(Icon::Folder, place.label, None)),
        }
        if let Some(branch) = place.branch {
            let upstream = self
                .pane_worktree_key(card, &pull_request_ui::WorkScope::Focus)
                .as_ref()
                .and_then(|key| self.source_control_model(key))
                .and_then(|source| source.upstream.as_ref())
                .and_then(upstream_label);
            rows.push(detail(Icon::Branch, branch, upstream));
        }
        widget::column::with_children(rows)
            .spacing(space::XXS)
            .width(Length::Fill)
            .into()
    }

    /// `card`'s Work section, which [`Self::work_shown`] includes only once
    /// its conversation's list holds work.
    fn work_pane(&self, card: CardId, count: usize) -> Pane<'_> {
        let open = self.context_sections.is_open(Section::Work);
        Pane {
            section: Section::Work,
            title: "Work".into(),
            tip: None,
            spoken: None,
            count: Some((count.to_string(), CountTone::Neutral)),
            scope: None,
            description: None,
            controls: Vec::new(),
            revealed: Some(self.work_header_controls(card)),
            head: None,
            body: open.then(|| Body::Rows(self.work_list(card, false))),
        }
    }

    /// What the Work header shows on hover or focus: copying its pull
    /// requests, when it lists any, and searching it.
    fn work_header_controls(&self, card: CardId) -> Element<'_, Message> {
        if !self.copies_work(card) {
            return self.work_search_button(card);
        }
        widget::row::with_children(vec![
            self.work_copy_button(card),
            self.work_search_button(card),
        ])
        .spacing(space::XXS)
        .align_y(Alignment::Center)
        .into()
    }

    /// The control that copies `card`'s Work pull requests as the settings
    /// choose, or those its search finds; its menu copies them another way.
    /// It shows a check for a moment once it has copied.
    fn work_copy_button(&self, card: CardId) -> Element<'_, Message> {
        let copied = self.work_copied(card);
        let format = pull_request_ui::CopyAs::from(self.settings.pull_request_copy_format);
        // While a search narrows the list, the button copies what it found.
        let matching = self.work_query(card).is_some();
        let label = match (copied, matching, format) {
            (true, ..) => "Copied",
            (false, false, pull_request_ui::CopyAs::Link) => "Copy pull request links",
            (false, false, pull_request_ui::CopyAs::Markdown) => {
                "Copy pull requests as Markdown links"
            }
            (false, false, _) => "Copy pull request numbers",
            (false, true, pull_request_ui::CopyAs::Link) => "Copy matching pull request links",
            (false, true, pull_request_ui::CopyAs::Markdown) => {
                "Copy matching pull requests as Markdown links"
            }
            (false, true, _) => "Copy matching pull request numbers",
        };
        let button =
            crate::ui_controls::icon_button(if copied { Icon::Check } else { Icon::Copy }, label)
                .dense()
                .on_press_maybe((!self.modal_is_open()).then_some(
                    pull_request_ui::Action::CopyPullRequests {
                        card,
                        copying: pull_request_ui::Copying::Work,
                        format: None,
                    },
                ));
        crate::interaction::context_menu_lazy(button, move || {
            pull_request_ui::copy_menu(card, pull_request_ui::Copying::Work)
        })
        .map(Message::PullRequestUi)
    }

    /// The control that searches `card`'s Work list, folded rows included.
    fn work_search_button(&self, card: CardId) -> Element<'_, Message> {
        let open = self.work_search_open(card);
        crate::ui_controls::icon_button(Icon::Search, "Search work")
            .dense()
            .selected(open)
            .on_press_maybe((!self.modal_is_open()).then_some(Message::PullRequestUi(
                pull_request_ui::Action::SearchWork(card),
            )))
            .into()
    }

    /// The chat that `card` shows, whose subagents and schedule its
    /// inspector lists.
    pub(super) fn inspected_chat(&self, card: CardId) -> Option<&chat_ui::Runtime> {
        if self.is_retained_chat_copy(card) {
            return None;
        }
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => None,
        }
    }

    /// `card`'s Plan section, while its chat's agent keeps a plan.
    fn plan_pane(&self, card: CardId) -> Option<Pane<'_>> {
        let runtime = self.inspected_chat(card)?;
        let (done, of) = runtime.plan_listed()?;
        let open = self.context_sections.is_open(Section::Plan);
        Some(Pane {
            section: Section::Plan,
            title: "Plan".into(),
            tip: None,
            spoken: None,
            count: Some((format!("{done} of {of}"), CountTone::Neutral)),
            scope: None,
            description: Some(format!(
                "{done} of {of} {} done",
                if of == 1 { "step" } else { "steps" }
            )),
            controls: Vec::new(),
            revealed: None,
            head: None,
            body: open.then(|| Body::Rows(runtime.plan_view())),
        })
    }

    /// `card`'s Agents section, while its chat has subagents to list.
    fn agents_pane(&self, card: CardId) -> Option<Pane<'_>> {
        let runtime = self.inspected_chat(card)?;
        if !runtime.lists_agents() {
            return None;
        }
        let open = self.context_sections.is_open(Section::Agents);
        if open {
            runtime
                .model_catalogs
                .replace(self.account_ui.model_catalogs());
        }
        let count = runtime.agents_count();
        Some(Pane {
            section: Section::Agents,
            title: "Agents".into(),
            tip: None,
            spoken: None,
            count: count
                .as_ref()
                .map(|(count, _)| (count.to_string(), CountTone::Neutral)),
            scope: None,
            description: count.map(|(_, description)| description),
            controls: Vec::new(),
            revealed: None,
            head: None,
            body: open.then(|| {
                Body::Rows(runtime.agents_view(&|agent| self.closed_agent_reopens(agent)))
            }),
        })
    }

    /// `card`'s Running section, while its chat's agent has commands or other
    /// tasks it left running.
    fn running_pane(&self, card: CardId) -> Option<Pane<'_>> {
        let runtime = self.inspected_chat(card)?;
        if !runtime.lists_running() {
            return None;
        }
        let open = self.context_sections.is_open(Section::Running);
        let (count, description) = runtime.running_listed();
        Some(Pane {
            section: Section::Running,
            title: "Running".into(),
            tip: None,
            spoken: None,
            count: Some((count.to_string(), CountTone::Neutral)),
            scope: None,
            description: Some(description),
            controls: Vec::new(),
            revealed: None,
            head: None,
            body: open.then(|| Body::Rows(runtime.running_view())),
        })
    }

    /// `card`'s Scheduled section, while its chat's provider has work
    /// scheduled to run by itself.
    fn scheduled_pane(&self, card: CardId) -> Option<Pane<'_>> {
        let runtime = self.inspected_chat(card)?;
        let now = crate::chat::now_ms().unwrap_or_default();
        if !runtime.lists_schedule(now) {
            return None;
        }
        // When Section::Bot already shows this pane's owning bot and its
        // triggers, omit a redundant lone Scheduled entry for the same bot.
        if let Some(bot_id) = self.card_bot_id(card)
            && runtime.scheduled_count(now) == 0
            && runtime.related_automations().len() == 1
            && runtime.related_automations()[0].id == bot_id
        {
            return None;
        }
        let open = self.context_sections.is_open(Section::Scheduled);
        let (count, description) = runtime.scheduled_listed(now);
        Some(Pane {
            section: Section::Scheduled,
            title: "Scheduled".into(),
            tip: None,
            spoken: None,
            count: Some((count.to_string(), CountTone::Neutral)),
            scope: None,
            description: Some(description),
            controls: runtime.schedule_stop_all(now).into_iter().collect(),
            revealed: None,
            head: None,
            body: open.then(|| Body::Rows(runtime.scheduled_view(now))),
        })
    }

    /// `card`'s Mentioned section, which [`Self::mentions_shown`] includes
    /// only once its conversation names pull requests.
    fn mentioned_pane(&self, card: CardId, count: usize) -> Pane<'_> {
        let open = self.context_sections.is_open(Section::Mentioned);
        Pane {
            section: Section::Mentioned,
            title: "Mentioned".into(),
            tip: None,
            spoken: None,
            count: Some((count.to_string(), CountTone::Neutral)),
            scope: None,
            description: Some(format!(
                "{count} mentioned pull request{}",
                if count == 1 { "" } else { "s" }
            )),
            controls: Vec::new(),
            revealed: None,
            head: None,
            body: open.then(|| Body::Rows(self.work_list(card, true))),
        }
    }

    /// Resolves the worktree key that `card`'s inspector shows for `scope`.
    pub(super) fn pane_worktree_key(
        &self,
        card: CardId,
        scope: &pull_request_ui::WorkScope,
    ) -> Option<ActiveWorktreeKey> {
        match scope {
            pull_request_ui::WorkScope::Worktree { path, .. } => self.worktree_at(path),
            pull_request_ui::WorkScope::Focus => {
                let state = self.card_state(card);
                match state.map(|card| &card.kind) {
                    Some(CardKind::Browser(_)) => self.sidebar_state.active_worktree().cloned(),
                    _ => self
                        .inspected_directory(card)
                        .and_then(|path| self.worktree_at(path))
                        .or_else(|| self.pane_outside_folder(card))
                        .or_else(|| self.sidebar_state.active_worktree().cloned()),
                }
            }
            pull_request_ui::WorkScope::Removed(_) => None,
        }
    }

    /// The folder outside Projects that `card`, an editor, shows the files of.
    fn pane_outside_folder(&self, card: CardId) -> Option<ActiveWorktreeKey> {
        match &self.card_state(card)?.kind {
            CardKind::Repository(view) => self.outside_folder(view),
            _ => None,
        }
    }

    /// `card`'s workspace section, showing `scope`'s changes or files, and
    /// whether its header `heads` the card.
    fn workspace_pane(
        &self,
        card: CardId,
        scope: pull_request_ui::WorkScope,
        heads: bool,
    ) -> Pane<'_> {
        let open = self.workspace_open(card);
        let key = self.pane_worktree_key(card, &scope);
        let source = key
            .as_ref()
            .and_then(|key| self.source_control_model(key))
            .or_else(|| {
                (key.is_none() && self.pane_inspectors.source_control() == Some(card))
                    .then_some(self.sidebar_model.source_control.as_ref())
                    .flatten()
            });
        let folder_scope = key
            .as_ref()
            .map_or_else(|| self.active_folder_scope(), |key| self.folder_scope(key));
        let git = !folder_scope;
        // A chat's inspector shows the section only to search.
        let (view, views) = if self.inspects_checkout(card) {
            let view = self
                .pane_inspectors
                .workspace_view(card)
                .unwrap_or(self.context_sections.workspace_view)
                .within(git);
            (view, WorkspaceView::offered(git))
        } else {
            (WorkspaceView::Search, vec![WorkspaceView::Search])
        };
        // A worktree out of reach has no changes to count.
        let readable = !matches!(scope, pull_request_ui::WorkScope::Removed(_));
        let indicators = (git && readable).then(|| {
            if let Some(key) = key.as_ref() {
                self.worktree_indicators_for(key)
            } else if self.pane_inspectors.source_control() == Some(card) {
                self.context_rail_indicators()
            } else {
                self.pane_worktree_indicators(card, &scope)
            }
        });
        // Uncommitted changes are what source control lists; beside Files the
        // same figure would read as a number of files.
        let (count, description) = if git && readable && view == WorkspaceView::SourceControl {
            source_control_header_count(indicators, source)
        } else {
            (None, None)
        };
        // One view is not a choice, and draws nothing to choose with.
        let choice = views.len() > 1;
        let modal = self.modal_is_open();
        let show = |view: WorkspaceView| {
            (!modal).then_some(Message::ContextSection(Action::ShowIn { card, view }))
        };
        // Searching is something to do in the checkout, not a list of what is
        // in it, so it is an action, and pressed again goes back to the list.
        let searching = open && view == WorkspaceView::Search;
        let search = (choice && views.contains(&WorkspaceView::Search)).then(|| {
            crate::ui_controls::icon_button(Icon::Search, "Search in files")
                .id(card_control_id(card, "inspector.search"))
                .focus_stop()
                .selected(searching)
                .on_press_maybe(
                    (!modal).then_some(Message::ContextSection(Action::ToggleSearch(card))),
                )
        });
        // Every open inspector shows its own worktree's changes and files
        // directly, sharing source-control state across panes on the same
        // worktree without focus gating.
        let shows_panel = open && readable;
        let mut title: Cow<'_, str> = view.label().into();
        let mut tip = None;
        let mut spoken = None;
        let mut controls: Vec<Element<'_, Message>> = Vec::new();
        let mut body = None;
        let (mut count, mut description) = (count, description);
        if shows_panel && view == WorkspaceView::Search {
            body = Some(self.file_search_view(card));
        }
        let map_action = move |action| Message::InspectorSidebar(card, action);
        let mut bar = super::inspector_toolbar::Extras::default();
        let mut git_tabs = Vec::new();
        let panel = (shows_panel && view != WorkspaceView::Search)
            .then(|| self.workspace_panel_for(card, view, source));
        if let Some(panel) = panel {
            git_tabs = panel.tabs;
            if let Some((branch, about)) = panel.title {
                spoken = Some(format!("{title}, {branch}"));
                title = branch.into();
                tip = Some(about);
                // The Changes tab beneath counts them.
                (count, description) = (None, None);
            }
            if let Some(busy) = panel.busy {
                controls.push(crate::interaction::tooltip(
                    widget::container(crate::ui_controls::activity_spinner(
                        design::LEADING_ICON_SIZE as f32,
                        design::accent_color,
                    ))
                    .center(design::DENSE_ROW_HEIGHT),
                    busy,
                ));
            }
            // The remote refuses a push while it has commits to pull, so
            // there is one next step at a time.
            let remote = panel.download.or(panel.upload);
            if heads {
                bar.controls.extend(
                    panel
                        .controls
                        .into_iter()
                        .chain(remote)
                        .map(|control| control.map(map_action)),
                );
                bar.commands = panel.commands;
            } else {
                controls.extend(
                    remote
                        .into_iter()
                        .chain(panel.controls)
                        .map(|control| control.map(map_action)),
                );
                // These act on the checkout this section names, which may not
                // be the one the card's header does, so they have a menu of
                // their own. The card's copies the branch of the pane's own.
                let mut commands = panel.commands;
                commands.extend(
                    panel
                        .copy_branch
                        .filter(|_| !self.is_its_own_checkout(card, &scope)),
                );
                if !commands.is_empty() {
                    controls.push(self.checkout_menu(card, commands));
                }
            }
            // A failed push or a refused read is said even while the list
            // is folded away. Each part keeps its place in the column, so the
            // list's state survives a notice coming and going.
            let notices = panel.notices.map_or_else(
                || iced::widget::Space::new().into(),
                |notices| notices.map(map_action),
            );
            body = Some(
                widget::column::with_capacity(2)
                    .push(notices)
                    .push(panel.body.map(map_action))
                    .width(Length::Fill)
                    .into(),
            );
        }
        if shows_panel
            && choice
            && view == WorkspaceView::Search
            && let Some(source) = source
        {
            git_tabs = sidebar::inspector_git_tabs(source, sidebar::PanelScope::Pane(card), modal);
        }
        // A plain folder has its files alone, which need no tab.
        let tabs = (!git_tabs.is_empty()).then(|| {
            let files = crate::ui_controls::ViewTab {
                label: "Files".into(),
                description: "Files in this worktree".into(),
                count: None,
                selected: view == WorkspaceView::Files,
                id: Some(card_control_id(card, "inspector.files")),
                on_press: show(WorkspaceView::Files),
            };
            crate::ui_controls::pill_tabs(
                git_tabs
                    .into_iter()
                    .map(|tab| {
                        tab.map(|action| {
                            Message::InspectorToolbar(super::inspector_toolbar::Action::GitView {
                                card,
                                action,
                            })
                        })
                    })
                    .chain([files])
                    .collect(),
            )
        });
        let head = if heads {
            bar.controls.splice(0..0, search.map(Into::into));
            Some(Head { bar, tabs })
        } else {
            // Last, so it stays under the pointer as the menu goes with the
            // list it is about.
            controls.extend(search.map(|search| {
                super::inspector_toolbar::keeps_state(card, "inspector.search", search.dense())
            }));
            if let Some(tabs) = tabs {
                body = Some(
                    widget::column::with_children(vec![
                        widget::container(tabs).width(Length::Fill).into(),
                        body.unwrap_or_else(|| iced::widget::Space::new().into()),
                    ])
                    .width(Length::Fill)
                    .into(),
                );
            }
            None
        };
        // Folded or searching, the card's header still names the checkout.
        if heads && tip.is_none() {
            let place = self.pane_place(card);
            if let Some(checkout) = place.branch.or(place.project) {
                spoken = Some(format!("{title}, {checkout}"));
                title = checkout.into();
            }
            tip = (!place.path.is_empty()).then_some(place.path);
        }
        // The header names the work only where the branch beneath does not.
        // A remote device's panels show the device, not this work.
        let header = (!heads && tip.is_none() && !crate::device::is_remote())
            .then(|| {
                scope
                    .header()
                    .map(|(icon, label)| (icon, label.into_owned()))
            })
            .flatten();
        let body = match body {
            Some(body) => Some(Body::Rows(body)),
            None => open.then(|| {
                Body::Text(match scope {
                    pull_request_ui::WorkScope::Removed(missing) => {
                        self.removed_body(card, &missing)
                    }
                    pull_request_ui::WorkScope::Focus
                    | pull_request_ui::WorkScope::Worktree { .. } => {
                        iced::widget::Space::new().into()
                    }
                })
            }),
        };
        Pane {
            section: Section::Workspace,
            title,
            tip,
            spoken,
            count,
            scope: header,
            description,
            controls,
            revealed: None,
            head,
            body,
        }
    }

    /// Where a review of `source`'s changes starts: at what `card`'s
    /// conversation changed, when its edits are known in full.
    pub(super) fn changes_digest_for(
        &self,
        card: CardId,
        source: &sidebar::SourceControlModel,
    ) -> Option<sidebar::ChangesDigest> {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => None,
        };
        sidebar::changes_digest_for(source, |root| runtime?.edited_under(root))
    }

    fn worktree_indicators_for(&self, key: &ActiveWorktreeKey) -> sidebar::WorktreeIndicators<'_> {
        self.sidebar_model
            .project(key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.id == key.worktree_id)
            })
            .map(sidebar::worktree_indicators)
            .unwrap_or_default()
    }

    /// The indicators of the worktree `card`'s inspector speaks for when no
    /// active key was resolved directly: the work it shows, else its card's own.
    fn pane_worktree_indicators(
        &self,
        card: CardId,
        scope: &pull_request_ui::WorkScope,
    ) -> sidebar::WorktreeIndicators<'_> {
        let path = match scope {
            pull_request_ui::WorkScope::Worktree { path, .. } => Some(path.as_path()),
            _ => self
                .card_state(card)
                .and_then(super::worktree_ui::card_directory),
        };
        path.and_then(|path| self.worktree_at(path))
            .and_then(|key| {
                self.sidebar_model
                    .project(key.project_id)?
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.id == key.worktree_id)
            })
            .map(sidebar::worktree_indicators)
            .unwrap_or_default()
    }

    /// The channel's worktree is out of reach. Its panes run in the main
    /// checkout, whose changes are not this channel's, so nothing is offered
    /// to commit until the worktree is back.
    pub(super) fn removed_body(
        &self,
        card: CardId,
        missing: &super::channel_ui::missing_checkout::Missing,
    ) -> Element<'_, Message> {
        let (heading, caption) = missing.explanation();
        let mut body = vec![
            design::heading(heading)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
            design::caption(caption)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        ];
        if missing.recreatable() {
            // A device window waits on the device to make it, as the banner
            // does.
            let recreating = self.recreating_device_worktree(&missing.path);
            body.push(
                crate::ui_controls::button::secondary(if recreating {
                    "Recreating worktree…"
                } else {
                    "Recreate worktree"
                })
                .keep_room_for(["Recreating worktree…"])
                .id(card_control_id(card, "inspector.missing-checkout.recreate"))
                .name(if recreating {
                    format!("Recreating {}", missing.label())
                } else {
                    format!("Recreate {}", missing.label())
                })
                .on_press_maybe((!self.modal_is_open() && !recreating).then_some(
                    Message::MissingCheckout(
                        super::channel_ui::missing_checkout::Action::Recreate(missing.channel),
                    ),
                ))
                .into(),
            );
        }
        widget::column::with_children(body)
            .spacing(space::S)
            .width(Length::Fill)
            .into()
    }

    /// The source control or files of `source` for `card`'s inspector, scoped
    /// to `card` so multiple open inspectors on the same worktree never share
    /// a `widget::Id`.
    fn workspace_panel_for<'a>(
        &'a self,
        card: CardId,
        view: WorkspaceView,
        source: Option<&'a sidebar::SourceControlModel>,
    ) -> sidebar::InspectorPanel<'a> {
        let scope = sidebar::PanelScope::Pane(card);
        let modal = self.modal_is_open();
        match view {
            // The search is a view of its own, not one of the list's.
            WorkspaceView::Files | WorkspaceView::Search => sidebar::files_inspector_panel_for(
                &self.sidebar_model,
                &self.sidebar_state,
                source,
                scope,
                modal,
            ),
            WorkspaceView::SourceControl => sidebar::git_inspector_panel_for(
                &self.sidebar_model,
                &self.sidebar_state,
                source,
                scope,
                modal,
            ),
        }
    }

    /// An editor pane's Problems and its definition or references results,
    /// when it has them.
    fn language_server_panes(&self, card: CardId) -> Vec<Pane<'_>> {
        let Some(lsp) = matches!(self.cards.get(&card), Some(CardRuntime::Repository(_)))
            .then(|| self.lsp_context(card))
            .flatten()
        else {
            return Vec::new();
        };
        let dismiss = || -> Element<'_, Message> {
            crate::ui_controls::icon_button(Icon::Close, "Dismiss results")
                .compact()
                .on_press_maybe((!self.modal_is_open()).then_some(Message::ContextInspector(
                    InspectorAction::DismissLspResults(card),
                )))
                .into()
        };
        let mut panes = Vec::with_capacity(2);
        if inspector::has_problems(lsp) {
            let open = self.context_sections.is_open(Section::Problems);
            let count = lsp.attachment.results.diagnostics.len();
            let tone = match inspector::worst_severity(lsp) {
                Some(crate::lsp::LspSeverity::Error) => CountTone::Danger,
                _ => CountTone::Neutral,
            };
            panes.push(Pane {
                section: Section::Problems,
                title: "Problems".into(),
                tip: None,
                spoken: None,
                count: (count > 0).then(|| (count.to_string(), tone)),
                scope: None,
                description: None,
                // A request's failure notice lingers until it is dismissed.
                controls: lsp
                    .notice
                    .as_ref()
                    .is_some_and(inspector::LspNotice::is_failure)
                    .then(dismiss)
                    .into_iter()
                    .collect(),
                revealed: None,
                head: None,
                body: open.then(|| {
                    Body::Rows(inspector::problems_view(card, lsp).map(Message::ContextInspector))
                }),
            });
        }
        if let Some((kind, locations)) = &lsp.attachment.results.locations {
            let open = self.context_sections.is_open(Section::Locations);
            panes.push(Pane {
                section: Section::Locations,
                title: inspector::locations_title(*kind).into(),
                tip: None,
                spoken: None,
                // Folded, "0" is how the header says the request found none.
                count: Some((locations.len().to_string(), CountTone::Neutral)),
                scope: None,
                description: None,
                controls: vec![dismiss()],
                revealed: None,
                head: None,
                body: open.then(|| {
                    Body::Rows(
                        inspector::locations_view(card, *kind, locations)
                            .map(Message::ContextInspector),
                    )
                }),
            });
        }
        panes
    }
}

/// The collapsed Source Control section header's badge and accessible
/// description: how many files changed, in the danger tone while some
/// conflict, and in words those conflicts and a Git operation in progress.
fn source_control_header_count(
    indicators: Option<sidebar::WorktreeIndicators<'_>>,
    source: Option<&sidebar::SourceControlModel>,
) -> (Option<Count>, Option<String>) {
    let ready =
        source.filter(|source| matches!(source.data_state, sidebar::SidebarDataState::Ready));
    let conflicts = ready.map_or_else(
        || indicators.map_or(0, |indicators| indicators.conflicted),
        |source| source.conflict_count() as u64,
    );
    let operation = ready.and_then(|source| source.operation.as_ref().map(|op| op.kind));
    let dirty = indicators.and_then(|indicators| indicators.dirty);
    let dirty_count = indicators.and_then(|indicators| indicators.dirty_count);

    if conflicts > 0 {
        let total = dirty_count.map_or(conflicts, |count| count.max(conflicts));
        let mut parts = Vec::with_capacity(3);
        if let Some(kind) = operation {
            parts.push(kind.in_progress().to_owned());
        }
        if let Some(label) = sidebar::conflicts_label(conflicts) {
            parts.push(label);
        }
        if let Some(dirty) = dirty
            && dirty_count.is_some_and(|count| count > conflicts)
        {
            parts.push(dirty.to_owned());
        }
        return (
            Some((total.to_string(), CountTone::Danger)),
            Some(parts.join(", ")),
        );
    }

    if let Some(kind) = operation {
        let mut description = kind.in_progress().to_owned();
        if let Some(dirty) = dirty {
            description.push_str(", ");
            description.push_str(dirty);
        }
        return (
            dirty_count
                .filter(|count| *count > 0)
                .map(|count| (count.to_string(), CountTone::Neutral)),
            Some(description),
        );
    }

    match (dirty, dirty_count) {
        (Some(dirty), Some(count)) => (
            Some((count.to_string(), CountTone::Neutral)),
            Some(dirty.to_owned()),
        ),
        _ => (None, None),
    }
}

/// How a branch's upstream reads beside it: `origin/main` for the
/// remote-tracking ref `refs/remotes/origin/main` or for `refs/heads/main`
/// on remote `origin`.
fn upstream_label(target: &crate::repository::PushTarget) -> Option<String> {
    let crate::repository::PushTarget::Upstream { remote, remote_ref } = target else {
        return None;
    };
    let name = remote_ref.as_str();
    Some(match name.strip_prefix("refs/heads/") {
        Some(branch) => format!("{remote}/{branch}"),
        None => name
            .strip_prefix("refs/remotes/")
            .unwrap_or(name)
            .to_owned(),
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Commit changes waits for the worktree's changes to be read, and then
    /// puts the keyboard in the box above them, if there are any.
    #[test]
    fn a_commit_box_takes_the_keyboard_once_its_changes_are_read() {
        use crate::sidebar::{PanelScope, SourceControlModel, test_support};
        let (mut app, card) = super::super::pane_inspector::tests::worktree_app();
        let key = test_support::fix_key();
        app.open_pane_inspector_now(card);
        app.sidebar_model.source_control = Some(SourceControlModel::loading(key.clone()));
        drop(app.focus_commit_box(card));
        assert!(app.input_focus.commit_box.is_some(), "it waits");
        assert!(app.commit_box_due().is_none());
        assert!(app.input_focus.commit_box.is_some(), "and goes on waiting");

        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            key.clone(),
            &test_support::snapshot(),
        ));
        assert!(app.commit_box_due().is_some());
        assert!(app.input_focus.commit_box.is_none(), "asked for once");
        let field = sidebar::commit_message_focus_id_for(PanelScope::Pane(card), &key);
        let focus = app.focus_commit_box(card);
        assert_eq!(
            super::super::tests::task_focuses(focus, &field),
            (true, false)
        );

        // Read too late, or for a pane no longer in front, it asks nothing.
        app.input_focus.commit_box = Instant::now()
            .checked_sub(COMMIT_BOX_WAIT * 2)
            .map(|since| (card, since));
        assert!(app.commit_box_due().is_none());
        assert!(app.input_focus.commit_box.is_none());

        // Nor from someone who has gone on typing where they were.
        app.input_focus.commit_box = Some((card, Instant::now()));
        app.input_focus
            .input_trace
            .record(&iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                iced::mouse::Button::Left,
            )));
        assert!(app.commit_box_due().is_none());
        assert!(app.input_focus.commit_box.is_none());
    }

    #[test]
    fn the_section_order_is_saved_by_name_and_survives_sections_added_or_dropped_since() {
        let mut order = Order::default();
        order.place(Section::Agents, Some(Section::Workspace), &Section::ALL);
        let saved = serde_json::to_value(order).unwrap();
        assert_eq!(saved[1], "Plan");
        assert_eq!(saved[2], "Bot");
        assert_eq!(saved[3], "Agents");
        assert_eq!(serde_json::from_value::<Order>(saved).unwrap(), order);
        // A name this build doesn't know is skipped, and a section the save
        // lacks goes back after the section it follows by default.
        let order: Order = serde_json::from_value(serde_json::json!([
            "Workspace",
            "Retired",
            "Work",
            "Agents",
            "Mentioned",
            "Workspace",
            "Locations",
            "Problems",
        ]))
        .unwrap();
        assert_eq!(
            order.0,
            [
                Section::Environment,
                Section::Plan,
                Section::Bot,
                Section::Workspace,
                Section::Work,
                Section::Agents,
                Section::Running,
                Section::Scheduled,
                Section::Mentioned,
                Section::Locations,
                Section::Problems,
            ]
        );
        // Environment comes first whatever a window saved, as one saved
        // while it could move may have put it elsewhere.
        let order: Order =
            serde_json::from_value(serde_json::json!(["Work", "Environment", "Agents"])).unwrap();
        assert_eq!(
            order.0[..5],
            [
                Section::Environment,
                Section::Work,
                Section::Plan,
                Section::Bot,
                Section::Workspace
            ],
            "and Plan, Bot and Workspace, which it lacks, follow where Environment was"
        );
        // A window saved before the order existed keeps the default.
        let sections: Sections =
            serde_json::from_value(serde_json::json!({"work": false})).unwrap();
        assert_eq!(sections.order, Order::default());
        assert!(!sections.is_open(Section::Work));
    }

    #[test]
    fn a_window_that_saved_the_former_order_unmoved_gets_todays() {
        // As a build that led with Work saved its order.
        let former =
            |order: Order| serde_json::to_value(order.0.map(|section| section.saved_name()));
        let read = |saved| serde_json::from_value::<Order>(saved).unwrap();
        let restored = read(former(Order(Section::FORMER_DEFAULT)).unwrap());
        assert_eq!(restored, Order::default());
        assert_eq!(
            restored.0[..5],
            [
                Section::Environment,
                Section::Plan,
                Section::Bot,
                Section::Workspace,
                Section::Work
            ],
            "the changes come before a list of any length"
        );
        // One the reader arranged stays as it was left.
        let mut moved = Order(Section::FORMER_DEFAULT);
        moved.place(Section::Agents, Some(Section::Work), &Section::ALL);
        assert_eq!(read(former(moved).unwrap()), moved);
        // So does that same order, arranged since it stopped being the default.
        let arranged = Order(Section::FORMER_DEFAULT);
        assert_eq!(read(serde_json::to_value(arranged).unwrap()), arranged);
    }

    #[test]
    fn a_section_dropped_after_the_last_one_shown_lands_there_not_after_hidden_ones() {
        let shown = [Section::Environment, Section::Workspace, Section::Agents];
        let mut order = Order::default();
        order.place(Section::Workspace, None, &shown);
        // The sections this pane doesn't show stay after it, so it shows last
        // here and where it was dropped elsewhere.
        assert_eq!(
            order.0,
            [
                Section::Environment,
                Section::Plan,
                Section::Bot,
                Section::Work,
                Section::Agents,
                Section::Workspace,
                Section::Running,
                Section::Scheduled,
                Section::Mentioned,
                Section::Problems,
                Section::Locations,
            ]
        );
        let mut again = order;
        again.place(Section::Workspace, None, &shown);
        assert_eq!(again, order, "dropping it where it is moves nothing");
        order.place(Section::Workspace, Some(Section::Work), &shown);
        assert_eq!(order, Order::default());
    }

    #[test]
    fn environment_always_heads_the_inspector() {
        let shown = [Section::Environment, Section::Workspace, Section::Work];
        let mut order = Order::default();
        order.place(Section::Environment, None, &shown);
        assert_eq!(order, Order::default(), "Environment doesn't move");
        order.place(Section::Work, Some(Section::Environment), &shown);
        assert_eq!(
            order.0[..5],
            [
                Section::Environment,
                Section::Work,
                Section::Plan,
                Section::Bot,
                Section::Workspace
            ],
            "a section put before Environment goes just after it"
        );
    }

    #[test]
    fn a_pane_on_another_computer_is_headed_by_that_computer() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        assert_eq!(app.environment_icon(card), Icon::Folder);

        let studio = crate::app::device_keys::studio();
        crate::app::device_keys::place_card_on(&mut app, card, studio);
        assert_eq!(app.environment_icon(card), Icon::Server);
        assert_eq!(app.environment_pane(card).title, "studio");
    }

    #[test]
    fn moving_a_section_reorders_the_inspector_and_is_kept_with_the_window() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        // A terminal's inspector shows Environment and its workspace.
        let shown = app.context_section_order(card);
        assert_eq!(shown, [Section::Environment, Section::Workspace]);
        // Its grips move only what is beneath Environment: the workspace
        // section, alone there, has nowhere to step.
        assert_eq!(
            crate::section_reorder::step(&shown[1..], Section::Workspace, true),
            None
        );
        // A move made in another pane, which shows Work, is the window's.
        drop(app.handle_context_section(Action::Move {
            card,
            section: Section::Work,
            before: Some(Section::Workspace),
        }));
        assert_eq!(
            app.context_sections.order.0[..5],
            [
                Section::Environment,
                Section::Plan,
                Section::Bot,
                Section::Work,
                Section::Workspace
            ]
        );
        assert_eq!(app.context_section_order(card), shown);
        // The order is kept with the window, and a restart restores it.
        let saved = serde_json::to_value(app.capture_window_view()).unwrap();
        let restored: Sections = serde_json::from_value(saved["context_sections"].clone()).unwrap();
        assert_eq!(restored.order, app.context_sections.order);
    }

    #[test]
    fn the_work_leads_and_mentions_wait_to_be_asked_for() {
        let sections = Sections::default();
        for section in [
            Section::Plan,
            Section::Work,
            Section::Agents,
            Section::Running,
            Section::Scheduled,
            Section::Workspace,
            Section::Problems,
            Section::Locations,
        ] {
            assert!(sections.is_open(section), "{section:?} starts collapsed");
        }
        assert!(
            !sections.is_open(Section::Mentioned),
            "mentions wait to be asked for"
        );
        assert_eq!(sections.workspace_view, WorkspaceView::SourceControl);
    }

    /// The chat's Git view held a tall list when it was saved closed; it
    /// opens on a summary now, so the old choice does not hide it. The Files
    /// tree is as tall as it was, so it stays closed.
    #[test]
    fn a_workspace_section_saved_closed_before_the_summary_reopens_only_on_git() {
        let saved: Sections = serde_json::from_str(
            r#"{"work":true,"workspace":false,"problems":false,"workspace_view":"SourceControl"}"#,
        )
        .expect("saved sections read");
        assert_eq!(saved.workspace_view, WorkspaceView::SourceControl);
        assert!(saved.is_open(Section::Workspace));
        assert!(!saved.is_open(Section::Problems), "other choices are kept");
        let files = Sections {
            workspace_view: WorkspaceView::Files,
            ..saved
        };
        assert!(
            !files.is_open(Section::Workspace),
            "the Files tree stays closed"
        );
        assert!(
            !saved.workspace_open_in(WorkspaceView::Files),
            "a folder, which shows only its files, stays closed too"
        );
        let restored: Sections =
            serde_json::from_str(&serde_json::to_string(&files).expect("sections write"))
                .expect("sections read");
        assert!(
            !restored.is_open(Section::Workspace),
            "the old choice outlasts the next save"
        );
        let mut closed = Sections::default();
        closed.set_open(Section::Workspace, false);
        let round: Sections =
            serde_json::from_str(&serde_json::to_string(&closed).expect("sections write"))
                .expect("sections read");
        assert!(
            !round.is_open(Section::Workspace),
            "closing the summary is kept"
        );
    }

    #[test]
    fn each_section_toggles_alone() {
        for section in [
            Section::Plan,
            Section::Work,
            Section::Agents,
            Section::Running,
            Section::Scheduled,
            Section::Mentioned,
            Section::Workspace,
            Section::Problems,
            Section::Locations,
        ] {
            let before = Sections::default();
            let mut sections = before;
            sections.set_open(section, !before.is_open(section));
            assert_ne!(sections.is_open(section), before.is_open(section));
            sections.set_open(section, before.is_open(section));
            for other in [
                Section::Plan,
                Section::Work,
                Section::Agents,
                Section::Running,
                Section::Scheduled,
                Section::Mentioned,
                Section::Workspace,
                Section::Problems,
                Section::Locations,
            ] {
                assert_eq!(
                    sections.is_open(other),
                    before.is_open(other),
                    "toggling {section:?} touched {other:?}"
                );
            }
        }
    }

    #[test]
    fn sections_survive_a_restart_and_older_saves_keep_what_they_had() {
        let mut sections = Sections::default();
        sections.set_open(Section::Workspace, true);
        sections.set_open(Section::Work, false);
        sections.workspace_view = WorkspaceView::Files;
        let saved = serde_json::to_string(&sections).unwrap();
        assert_eq!(serde_json::from_str::<Sections>(&saved).unwrap(), sections);

        // A window saved before a section existed keeps the rest of its state.
        let partial: Sections = serde_json::from_str(r#"{"workspace":true}"#).unwrap();
        assert!(partial.is_open(Section::Workspace));
        assert!(partial.is_open(Section::Work));
        // A window saved when the section was Pull requests keeps its fold.
        let renamed: Sections = serde_json::from_str(r#"{"pull_requests":false}"#).unwrap();
        assert!(!renamed.is_open(Section::Work));
        // A window saved before the Agents and Scheduled sections opens
        // them, and their folds are kept from then on.
        assert!(renamed.is_open(Section::Agents));
        assert!(renamed.is_open(Section::Scheduled));
        let mut folded = Sections::default();
        folded.set_open(Section::Agents, false);
        let saved = serde_json::to_string(&folded).unwrap();
        let restored: Sections = serde_json::from_str(&saved).unwrap();
        assert!(!restored.is_open(Section::Agents));
        assert!(restored.is_open(Section::Scheduled));
    }

    #[test]
    fn a_workspace_section_alone_beneath_environment_folds_in_its_pane_only() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.context_sections.set_open(Section::Workspace, false);
        // A closed inspector draws nothing.
        assert_eq!(app.workspace_view_shown(), None);
        app.open_pane_inspector_now(card);
        assert_eq!(
            app.context_section_order(card),
            [Section::Environment, Section::Workspace]
        );
        // The window's fold, which a chat sets, doesn't hide a terminal's
        // changes.
        assert_eq!(
            app.workspace_view_shown(),
            Some(WorkspaceView::SourceControl)
        );
        // Its chevron folds it here, as every section's does, and leaves
        // the window's fold as it was.
        let _ = app.update(Message::ContextSection(Action::ToggleInPane(card)));
        assert!(!app.workspace_open(card));
        assert_eq!(app.workspace_view_shown(), None);
        assert!(!app.context_sections.is_open(Section::Workspace));
        let _ = app.update(Message::ContextSection(Action::ToggleInPane(card)));
        assert!(app.workspace_open(card));
        // Folded, choosing a view shows it again.
        let _ = app.update(Message::ContextSection(Action::ToggleInPane(card)));
        let _ = app.update(Message::ContextSection(Action::ShowIn {
            card,
            view: WorkspaceView::Files,
        }));
        assert_eq!(app.workspace_view_shown(), Some(WorkspaceView::Files));
        assert!(!app.context_sections.is_open(Section::Workspace));
        // Folded, a command that shows its result there unfolds it.
        let _ = app.update(Message::ContextSection(Action::ToggleInPane(card)));
        assert!(!app.workspace_open(card));
        drop(app.reveal_context_section(card, Section::Workspace));
        assert!(app.workspace_open(card));
        // Alone beneath Environment, it has nowhere to move, so no grip.
        let names = card_names(&app, card);
        assert!(
            names
                .iter()
                .any(|name| name.starts_with("Files") && name.contains(" section, ")),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|name| name.starts_with("Move ")),
            "{names:?}"
        );
    }

    /// The accessible names `card`'s inspector card draws.
    pub(in crate::app) fn card_names(app: &Cagents, card: CardId) -> Vec<String> {
        names_in(app.context_card_view(card, app.pane_inspector_toggle(card, true)))
    }

    /// The accessible names `view` draws, in order.
    pub(in crate::app) fn names_in(mut view: Element<'_, Message>) -> Vec<String> {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };
        let renderer = headless_renderer();
        let mut tree = Tree::new(&view);
        let root = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(
                Size::ZERO,
                Size::new(design::INSPECTOR_DEFAULT_WIDTH, 600.0),
            ),
        );
        let accessible =
            view.as_widget()
                .a11y_nodes(Layout::new(&root), &tree, mouse::Cursor::Unavailable);
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter_map(|node| node.node().label().map(ToOwned::to_owned))
            .collect()
    }

    /// With only this computer in play its name says nothing, so one header
    /// names the branch, over the actions and their menu.
    #[test]
    fn one_header_names_the_branch_on_this_computer() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!("the test app's pane is a terminal")
        };
        session.launch.working_directory = "/repo/main".into();
        assert!(app.context_panes(card).1);
        let names = card_names(&app, card);
        let has = |names: &[String], part: &str| names.iter().any(|name| name.contains(part));
        assert!(has(&names, "main section, expanded"), "{names:?}");
        assert!(has(&names, "More actions"), "{names:?}");
        for gone in ["This computer", ", environment, ", "Copy branch"] {
            assert!(!has(&names, gone), "{gone}: {names:?}");
        }
        // Folded, it still says which branch it is.
        app.open_pane_inspector_now(card);
        app.pane_inspectors.set_workspace_folded(card, true);
        let names = card_names(&app, card);
        assert!(has(&names, "main section, collapsed"), "{names:?}");

        // The worktree shown isn't the pane's folder: the header names the
        // folder, and the section its own branch.
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!("the test app's pane is a terminal")
        };
        session.launch.working_directory = "/elsewhere/scratch".into();
        assert!(!app.context_panes(card).1);
        let names = card_names(&app, card);
        assert!(has(&names, "scratch, environment, "), "{names:?}");
        assert!(has(&names, " section, "), "{names:?}");
    }

    #[test]
    fn revealing_a_result_opens_its_section_and_the_inspector() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.context_sections.set_open(Section::Problems, false);
        drop(app.reveal_context_section(card, Section::Problems));
        assert!(app.pane_inspectors.is_open(card));
        assert!(app.context_sections.is_open(Section::Problems));
    }

    /// How many scrollables the inspector toggle of `card`'s inspector
    /// card is inside, as drawn.
    fn toggle_scroll_depth(app: &mut Cagents, card: CardId) -> Option<usize> {
        use cosmic::iced::{
            Rectangle, Size, Vector,
            advanced::{
                Layout, layout,
                widget::{Id, Operation, Tree, operation},
            },
        };
        struct Depth {
            target: Id,
            depth: usize,
            entering: bool,
            found: Option<usize>,
        }
        impl Operation for Depth {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                let entered = std::mem::take(&mut self.entering);
                self.depth += usize::from(entered);
                operate(self);
                self.depth -= usize::from(entered);
            }
            fn scrollable(
                &mut self,
                _: Option<&Id>,
                _: Rectangle,
                _: Rectangle,
                _: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.entering = true;
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _: Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                if id == Some(&self.target) {
                    self.found = Some(self.depth);
                }
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut view = app.context_card_view(card, app.pane_inspector_toggle(card, true));
        let mut tree = Tree::new(&view);
        let root = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(
                Size::ZERO,
                Size::new(design::INSPECTOR_DEFAULT_WIDTH, 600.0),
            ),
        );
        let mut depth = Depth {
            target: card_control_id(card, "inspector.toggle"),
            depth: 0,
            entering: false,
            found: None,
        };
        view.as_widget_mut()
            .operate(&mut tree, Layout::new(&root), &renderer, &mut depth);
        depth.found
    }

    #[test]
    fn the_inspector_toggle_stays_above_the_sections_that_scroll() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.open_pane_inspector_now(card);
        assert_eq!(
            toggle_scroll_depth(&mut app, card),
            Some(0),
            "the card's header is pinned above the sections that scroll"
        );
        let shown = app.context_section_order(card);
        app.context_sections
            .order
            .place(Section::Workspace, Some(Section::Environment), &shown);
        assert_eq!(
            toggle_scroll_depth(&mut app, card),
            Some(0),
            "no section moves above it"
        );
    }

    #[test]
    fn section_header_chevrons_sit_on_the_right_and_share_one_column() {
        use cosmic::iced::{
            Point, Rectangle, Size, Vector,
            advanced::{layout, widget::Tree},
        };

        fn leaf_bounds(node: &layout::Node, origin: Point, out: &mut Vec<Rectangle>) {
            let bounds = node.bounds() + Vector::new(origin.x, origin.y);
            if node.children().is_empty() {
                out.push(bounds);
            }
            for child in node.children() {
                leaf_bounds(child, bounds.position(), out);
            }
        }

        let app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let width = 320.0;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let measure = |mut element: Element<'_, Message>| {
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 80.0)),
            );
            let mut leaves = Vec::new();
            leaf_bounds(&node, Point::ORIGIN, &mut leaves);
            let chevron = leaves
                .iter()
                .rfind(|bounds| {
                    (bounds.width - f32::from(design::COMPACT_ICON_SIZE)).abs() < 0.5
                        && (bounds.height - f32::from(design::COMPACT_ICON_SIZE)).abs() < 0.5
                        && bounds.x > width / 2.0
                })
                .copied()
                .unwrap_or_else(|| panic!("right-aligned chevron not found in {leaves:?}"));
            let title_x = leaves
                .iter()
                .map(|bounds| bounds.x)
                .fold(f32::INFINITY, f32::min);
            (title_x, chevron)
        };

        let (work_x, work_chevron) = measure(app.section_header(
            card,
            Section::Work,
            "Work".into(),
            None,
            None,
            Some(("2".into(), CountTone::Neutral)),
            None,
            None,
            Vec::new(),
            true,
        ));
        let (agents_x, agents_chevron) = measure(app.section_header(
            card,
            Section::Agents,
            "Agents".into(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            true,
        ));
        // Exercise a collapsible section with trailing controls (as Source
        // control has beside Work/Agents on a chat pane).
        let (controls_x, controls_chevron) = measure(app.section_header(
            card,
            Section::Scheduled,
            "Source control".into(),
            None,
            None,
            Some(("7".into(), CountTone::Neutral)),
            None,
            None,
            vec![crate::ui_controls::segmented_controls(vec![
                crate::ui_controls::icon_button(Icon::Changes, "Show source control")
                    .compact()
                    .into(),
                crate::ui_controls::icon_button(Icon::Folder, "Show files")
                    .compact()
                    .into(),
            ])],
            true,
        ));

        // From the gutter the card keeps.
        let expected_title_x = design::list::INSET;
        assert!((work_x - expected_title_x).abs() < 0.5, "{work_x}");
        assert!((agents_x - expected_title_x).abs() < 0.5, "{agents_x}");
        assert!((controls_x - expected_title_x).abs() < 0.5, "{controls_x}");
        assert!(
            (work_chevron.center_x() - agents_chevron.center_x()).abs() < 0.5,
            "Work {work_chevron:?} and Agents {agents_chevron:?} chevrons share one right column"
        );
        assert!(
            (work_chevron.center_x() - controls_chevron.center_x()).abs() < 0.5,
            "Work {work_chevron:?} and trailing-controls section {controls_chevron:?} chevrons share one right column"
        );
    }

    /// How far from the highlights' edge each part of a section is drawn.
    fn leaves(mut view: Element<'_, Message>, width: f32) -> Vec<iced::Rectangle> {
        use iced::advanced::{layout, widget::Tree};
        fn collect(node: &layout::Node, origin: iced::Point, out: &mut Vec<iced::Rectangle>) {
            let bounds = node.bounds() + iced::Vector::new(origin.x, origin.y);
            if node.children().is_empty() && bounds.width > 0.0 && bounds.height > 0.0 {
                out.push(bounds);
            }
            for child in node.children() {
                collect(child, bounds.position(), out);
            }
        }
        let mut tree = Tree::new(&view);
        let node = view.as_widget_mut().layout(
            &mut tree,
            &crate::app::tests::headless_renderer(),
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 4_000.0)),
        );
        let mut out = Vec::new();
        collect(&node, iced::Point::ORIGIN, &mut out);
        out
    }

    /// Checks that whatever begins a line of `card`'s sections stands on the
    /// icon line, in the middle of the icon column or on the label line, and
    /// that nothing runs past the line the headers' chevrons end on. Returns
    /// the sections it checked.
    fn sections_on_the_lines(app: &Cagents, card: CardId, width: f32) -> Vec<Section> {
        use design::list;
        let mut checked = Vec::new();
        for pane in app.context_panes(card).0 {
            let section = pane.section;
            let checkout = section == Section::Workspace;
            // With none to show, a button stands where its lists would.
            if checkout && app.sidebar_model.source_control.is_none() {
                continue;
            }
            let body = pane
                .body
                .unwrap_or_else(|| panic!("{section:?} is open"))
                .inset();
            let mut leaves = leaves(body, width);
            let near = |a: f32, b: f32| (a - b).abs() <= 0.5;
            if checkout {
                // The tabs, fields and Commit above its lists have edges of
                // their own, and take the highlights' width.
                let lists = leaves
                    .iter()
                    .filter(|leaf| near(leaf.x, list::INSET))
                    .map(|leaf| leaf.y)
                    .fold(f32::INFINITY, f32::min);
                leaves.retain(|leaf| leaf.y + leaf.height > lists);
            }
            assert!(!leaves.is_empty(), "{section:?} shows something");
            for leaf in &leaves {
                // A folder that its tree can pin is drawn by the tree, which
                // lays out only the row's place.
                if checkout
                    && near(leaf.x, 0.0)
                    && near(leaf.width, width)
                    && near(leaf.height, design::DENSE_ROW_HEIGHT)
                {
                    continue;
                }
                // A row's own ground, which its parts lie on.
                if near(leaf.x, 0.0)
                    && leaves
                        .iter()
                        .any(|part| part != leaf && leaf.contains(part.center()))
                {
                    continue;
                }
                let (left, right) = (leaf.x, leaf.x + leaf.width);
                // A file or folder stands one step further in for each folder
                // it is in.
                let in_icon_column = |part: &iced::Rectangle| {
                    let inward = part.center_x() - (list::INSET + list::ICON / 2.0);
                    let step = f32::from(list::TREE_INDENT);
                    let steps = (inward / step).round().max(0.0);
                    part.width <= list::ICON
                        && near(part.width, part.height)
                        && near(inward, if checkout { steps * step } else { 0.0 })
                };
                let before: Vec<_> = leaves
                    .iter()
                    .filter(|part| {
                        part.x + part.width <= left
                            && part.y < leaf.y + leaf.height
                            && leaf.y < part.y + part.height
                    })
                    .collect();
                let on_a_line = match before[..] {
                    [] => {
                        near(left, list::INSET)
                            || in_icon_column(leaf)
                            || near(left, list::label_offset())
                    }
                    // Text beside an icon has a line of its own.
                    [icon] if in_icon_column(icon) => {
                        near(left, icon.center_x() + list::ICON / 2.0 + list::GAP)
                    }
                    _ => true,
                };
                assert!(
                    on_a_line,
                    "{section:?} at {width} begins off its lines: {leaf:?} in {leaves:?}"
                );
                let trailing = width
                    - list::INSET.min(list::glyph_inset(
                        design::DENSE_ROW_HEIGHT,
                        design::LEADING_ICON_SIZE,
                    ));
                assert!(
                    right <= trailing + 0.5,
                    "{section:?} at {width} ends past its line: {leaf:?} in {leaves:?}"
                );
            }
            checked.push(section);
        }
        checked
    }

    /// Every section's icons and headings share one left line, and the text
    /// beside icons another, whichever module draws the section.
    #[test]
    fn every_section_keeps_the_same_lines() {
        let mut unchecked = Section::ALL.to_vec();
        let (chat, chat_card) = crate::app::chat_ui::view::tests::busy_inspector();
        let (bot, bot_card) = crate::app::bot_inspector::tests::paused_bot();
        let (editor, editor_card) = crate::app::tests::editor_with_language_results();
        let mut apps = vec![(chat, chat_card), (bot, bot_card), (editor, editor_card)];
        let inspect_model = |model, view, tab, mode| {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            app.sidebar_model = model;
            app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
            let key = sidebar::test_support::main_key();
            for choice in [
                SidebarAction::SetChangesTab {
                    key: key.clone(),
                    tab,
                },
                SidebarAction::SetChangeListMode {
                    key: key.clone(),
                    mode,
                },
                SidebarAction::ToggleDirectory {
                    key,
                    path: sidebar::test_support::repo_path("src"),
                },
            ] {
                app.sidebar_state.apply(&choice);
            }
            app.context_sections.workspace_view = view;
            let card = app.workspace.focused().unwrap();
            app.open_pane_inspector_now(card);
            (app, card)
        };
        let inspect = |view, tab, mode| {
            inspect_model(
                sidebar::test_support::compared_panel_model(),
                view,
                tab,
                mode,
            )
        };
        apps.push(inspect_model(
            sidebar::test_support::open_commit_panel_model(),
            WorkspaceView::SourceControl,
            sidebar::ChangesTab::History,
            sidebar::FileListMode::Flat,
        ));
        for mode in [sidebar::FileListMode::Flat, sidebar::FileListMode::Tree] {
            for tab in sidebar::ChangesTab::ALL {
                apps.push(inspect(WorkspaceView::SourceControl, tab, mode));
            }
        }
        let files = || {
            inspect(
                WorkspaceView::Files,
                sidebar::ChangesTab::Changes,
                sidebar::FileListMode::Flat,
            )
        };
        apps.push(files());
        let (mut search, search_card) = files();
        crate::app::file_search::tests::show_found_files(&mut search, search_card);
        apps.push((search, search_card));
        for (mut app, card) in apps {
            for section in Section::ALL {
                app.context_sections.set_open(section, true);
            }
            for width in [
                design::INSPECTOR_NARROW_WIDTH,
                design::INSPECTOR_DEFAULT_WIDTH,
            ] {
                let checked = sections_on_the_lines(&app, card, width - 2.0 * design::list::GUTTER);
                unchecked.retain(|section| !checked.contains(section));
            }
        }
        assert_eq!(unchecked, [], "add a fixture that shows these sections");
    }

    /// The header's icon and the glyphs of its buttons stand on the sections'
    /// icon line, and the menu's glyph ends on the line the chevrons end on.
    #[test]
    fn the_header_stands_on_the_sections_lines() {
        use design::list;
        let plain = crate::app::tests::context_inspector_test_app(true);
        let plain_card = plain.workspace.focused().unwrap();
        let (chat, chat_card) = crate::app::chat_ui::view::tests::busy_inspector();
        let width = design::INSPECTOR_DEFAULT_WIDTH;
        for (app, card) in [(plain, plain_card), (chat, chat_card)] {
            let leaves = leaves(
                app.context_card_view(card, app.pane_inspector_toggle(card, true)),
                width,
            );
            let glyphs: Vec<_> = leaves
                .iter()
                .filter(|leaf| leaf.width == list::ICON && leaf.height == list::ICON)
                .collect();
            let begins: Vec<_> = glyphs
                .iter()
                .filter(|glyph| {
                    !leaves.iter().any(|leaf| {
                        leaf.x < glyph.x
                            && leaf.y < glyph.center_y()
                            && glyph.center_y() < leaf.y + leaf.height
                    })
                })
                .collect();
            assert!(!begins.is_empty(), "{leaves:?}");
            for glyph in begins {
                assert!(
                    (glyph.x - list::icon_x()).abs() <= 0.5,
                    "{glyph:?} in {glyphs:?}"
                );
            }
            let last = glyphs
                .iter()
                .map(|glyph| glyph.x + glyph.width)
                .fold(0.0, f32::max);
            assert!(
                (width - last - list::icon_x()).abs() <= 0.5,
                "{last}: {glyphs:?}"
            );
        }
    }

    #[test]
    fn inspector_ground_is_the_pane_it_is_part_of() {
        let theme = cosmic::Theme::dark();
        let expected: iced::Color = theme.cosmic().bg_color().into();
        assert_eq!(super::pane_inspector::inspector_ground(&theme), expected);
    }

    #[test]
    fn both_open_inspectors_show_changes_without_focus_gating() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use iced::{
            Size,
            advanced::{Layout, layout, widget::Tree},
            mouse,
        };
        let renderer = headless_renderer();
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let first = app.workspace.focused().unwrap();
        drop(app.clone_focused_pane());
        let second = app.workspace.focused().unwrap();
        assert_ne!(first, second);
        app.open_pane_inspector_now(first);
        app.open_pane_inspector_now(second);
        assert!(app.pane_shows_source_control(first));
        assert!(app.pane_shows_source_control(second));
        assert!(
            app.inspector_sources.entries.is_empty(),
            "two inspectors on the same worktree share the primary model without extra polling"
        );
        for card in [first, second] {
            let mut view = app.context_card_view(card, app.pane_inspector_toggle(card, true));
            let mut tree = Tree::new(&view);
            let root = view.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    Size::ZERO,
                    Size::new(design::INSPECTOR_DEFAULT_WIDTH, 600.0),
                ),
            );
            let accessible =
                view.as_widget()
                    .a11y_nodes(Layout::new(&root), &tree, mouse::Cursor::Unavailable);
            let names: Vec<String> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .filter_map(|node| node.node().label().map(ToOwned::to_owned))
                .collect();
            assert!(
                !names
                    .iter()
                    .any(|name| name.contains("Show here") || name.contains("one inspector")),
                "inspector for {card:?} must not show single-inspector gating: {names:?}"
            );
            assert!(
                names.iter().any(|name| name.contains("main")),
                "inspector for {card:?} must display its branch and changes directly: {names:?}"
            );
        }
    }

    #[test]
    fn focused_grip_hands_focus_to_chevron_when_last_neighbour_disappears() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use iced::{
            Size,
            advanced::{
                Layout, layout,
                widget::{Operation as _, Tree, operation},
            },
        };

        let renderer = headless_renderer();
        let limits = layout::Limits::new(
            Size::ZERO,
            Size::new(design::INSPECTOR_DEFAULT_WIDTH, 600.0),
        );
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let card = app.workspace.focused().unwrap();
        drop(app.workspace.resize_viewport(1600.0));
        let project = app.sidebar_model.projects[0].id;
        let repository = app.sidebar_model.projects[0].repository.clone();
        let worktree = app.sidebar_model.projects[0].worktrees[0].path.clone();
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(crate::repository_widget::RepositoryRuntime::new(
                crate::model::RepositoryView {
                    project,
                    repository,
                    worktree,
                    selected_file: None,
                    reveal: None,
                },
            ))),
        );
        let context = inspector::LspInspectorContext {
            notice: Some(inspector::LspNotice::Failure("server exited".into())),
            ..Default::default()
        };
        app.lsp_ui.contexts.insert(
            card,
            super::lsp_ui::LspInspectorState {
                context,
                ..Default::default()
            },
        );
        let focused = |el: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node| {
            let mut op = operation::focusable::find_focused();
            el.as_widget_mut().operate(
                tree,
                Layout::new(node),
                &renderer,
                &mut operation::black_box(&mut op),
            );
            match op.finish() {
                operation::Outcome::Some(id) => Some(id),
                _ => None,
            }
        };

        let mut with_grip = app.context_card_view(card, app.pane_inspector_toggle(card, true));
        let mut tree = Tree::new(&with_grip);
        let node = with_grip
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut focus =
            operation::focusable::focus::<()>(section_grip_id(card, Section::Workspace));
        with_grip
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
        assert_eq!(
            focused(&mut with_grip, &mut tree, &node),
            Some(section_grip_id(card, Section::Workspace)),
            "Workspace grip must be present and focused when Locations is a neighbour"
        );
        drop(with_grip);

        // Removing Locations makes Workspace the sole section beneath
        // Environment -> grip disappears and focus moves to Workspace's chevron.
        app.lsp_ui.contexts.remove(&card);
        let mut without_grip = app.context_card_view(card, app.pane_inspector_toggle(card, true));
        tree.diff_isolated(without_grip.as_widget_mut());
        let node = without_grip
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(
            focused(&mut without_grip, &mut tree, &node),
            Some(section_chevron_id(card, Section::Workspace)),
            "disappearing focused grip must hand keyboard focus to its section's chevron"
        );
    }

    #[test]
    fn collapsed_source_control_header_surfaces_conflicts_and_in_progress_operations() {
        use crate::repository::{
            ChangeArea, ChangeKind, ChangedPath, ConflictKind, DirtyState, InProgressOperation,
            OperationKind,
        };
        use crate::sidebar::{SourceControlModel, test_support};

        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model = test_support::panel_model();
        app.sidebar_state = test_support::panel_state(&app.sidebar_model);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!("the test app's pane is a terminal")
        };
        session.launch.working_directory = "/repo/main".into();
        app.open_pane_inspector_now(card);
        app.pane_inspectors.set_workspace_folded(card, true);

        // 1. Active merge with 2 conflicts and 5 other changes (7 total): keeps
        // the numeric change count in the badge with Danger tone, announces
        // operation + conflicts + total in the accessible label, and does not
        // append attention text to the hover tooltip.
        let mut merge_conflicts = test_support::snapshot();
        merge_conflicts.status.dirty = DirtyState {
            staged: 2,
            unstaged: 3,
            untracked: 0,
            conflicted: 2,
            submodule: 0,
        };
        merge_conflicts.status.entries = vec![
            ChangedPath {
                conflict: Some(ConflictKind::BothModified),
                ..test_support::changed(
                    test_support::repo_path("app.py"),
                    ChangeArea::Conflict,
                    ChangeKind::Unmerged,
                    None,
                )
            },
            ChangedPath {
                conflict: Some(ConflictKind::BothModified),
                ..test_support::changed(
                    test_support::repo_path("lib.py"),
                    ChangeArea::Conflict,
                    ChangeKind::Unmerged,
                    None,
                )
            },
        ];
        merge_conflicts.operation = Some(InProgressOperation {
            kind: OperationKind::Merge,
            pending_commit: true,
            sequence: false,
            subject: None,
            progress: None,
            message: Some("Merge branch 'main'".into()),
            extra_changed_files: 0,
        });
        app.sidebar_model.projects[0].worktrees[0].apply_status(&merge_conflicts.status);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            test_support::main_key(),
            &merge_conflicts,
        ));
        let pane = app.workspace_pane(card, pull_request_ui::WorkScope::Focus, true);
        assert_eq!(pane.count, Some(("7".into(), CountTone::Danger)));
        assert_eq!(
            pane.description.as_deref(),
            Some("Merge in progress, 2 conflicts, 7 changes")
        );
        assert!(
            pane.tip
                .as_deref()
                .is_none_or(|tip| !tip.contains("Merge in progress") && !tip.contains("conflict")),
            "header hover tooltip must not repeat conflict/operation text: {:?}",
            pane.tip
        );
        drop(pane);
        let names = card_names(&app, card);
        assert!(
            names
                .iter()
                .any(|name| name.contains("collapsed, Merge in progress, 2 conflicts, 7 changes")),
            "collapsed section toggle must announce active merge conflict: {names:?}"
        );

        // 2. Active merge where every dirty file is conflicted (1 total):
        // keeps numeric "1" in Danger tone and omits redundant ", 1 change".
        let mut single_conflict = test_support::snapshot();
        single_conflict.status.dirty = DirtyState {
            staged: 0,
            unstaged: 0,
            untracked: 0,
            conflicted: 1,
            submodule: 0,
        };
        single_conflict.status.entries = vec![ChangedPath {
            conflict: Some(ConflictKind::BothModified),
            ..test_support::changed(
                test_support::repo_path("app.py"),
                ChangeArea::Conflict,
                ChangeKind::Unmerged,
                None,
            )
        }];
        single_conflict.operation = Some(InProgressOperation {
            kind: OperationKind::Merge,
            pending_commit: true,
            sequence: false,
            subject: None,
            progress: None,
            message: Some("Merge branch 'main'".into()),
            extra_changed_files: 0,
        });
        app.sidebar_model.projects[0].worktrees[0].apply_status(&single_conflict.status);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            test_support::main_key(),
            &single_conflict,
        ));
        let pane = app.workspace_pane(card, pull_request_ui::WorkScope::Focus, true);
        assert_eq!(pane.count, Some(("1".into(), CountTone::Danger)));
        assert_eq!(
            pane.description.as_deref(),
            Some("Merge in progress, 1 conflict")
        );
        drop(pane);

        // 3. In-progress rebase with 0 remaining conflicts and 0 dirty files
        // (ready to continue): nothing to count, so no badge, and accessible
        // announcement of the rebase, without repeating it in the tooltip.
        let mut rebase_ready = test_support::snapshot();
        rebase_ready.status.dirty = DirtyState::default();
        rebase_ready.status.entries.clear();
        rebase_ready.operation = Some(InProgressOperation {
            kind: OperationKind::Rebase,
            pending_commit: false,
            sequence: true,
            subject: Some("main".into()),
            progress: Some((1, 2)),
            message: None,
            extra_changed_files: 0,
        });
        app.sidebar_model.projects[0].worktrees[0].apply_status(&rebase_ready.status);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            test_support::main_key(),
            &rebase_ready,
        ));
        let pane = app.workspace_pane(card, pull_request_ui::WorkScope::Focus, true);
        assert_eq!(pane.count, None);
        assert_eq!(pane.description.as_deref(), Some("Rebase in progress"));
        assert!(
            pane.tip
                .as_deref()
                .is_none_or(|tip| !tip.contains("Rebase in progress")),
            "header hover tooltip must not repeat operation text: {:?}",
            pane.tip
        );
        drop(pane);
        let names = card_names(&app, card);
        assert!(
            names
                .iter()
                .any(|name| name.contains("collapsed, Rebase in progress")),
            "collapsed section toggle must announce in-progress rebase: {names:?}"
        );

        // 4. In-progress rebase with 0 conflicts and 2 dirty files: counts
        // them as it would without the rebase.
        let mut rebase_dirty = test_support::snapshot();
        rebase_dirty.status.dirty = DirtyState {
            staged: 1,
            unstaged: 1,
            untracked: 0,
            conflicted: 0,
            submodule: 0,
        };
        rebase_dirty.status.entries = vec![
            test_support::changed(
                test_support::repo_path("a.py"),
                ChangeArea::Staged,
                ChangeKind::Modified,
                Some((1, 0)),
            ),
            test_support::changed(
                test_support::repo_path("b.py"),
                ChangeArea::Unstaged,
                ChangeKind::Modified,
                Some((2, 0)),
            ),
        ];
        rebase_dirty.operation = Some(InProgressOperation {
            kind: OperationKind::Rebase,
            pending_commit: false,
            sequence: true,
            subject: Some("main".into()),
            progress: Some((1, 2)),
            message: None,
            extra_changed_files: 0,
        });
        app.sidebar_model.projects[0].worktrees[0].apply_status(&rebase_dirty.status);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            test_support::main_key(),
            &rebase_dirty,
        ));
        let pane = app.workspace_pane(card, pull_request_ui::WorkScope::Focus, true);
        assert_eq!(pane.count, Some(("2".into(), CountTone::Neutral)));
        assert_eq!(
            pane.description.as_deref(),
            Some("Rebase in progress, 2 changes")
        );
        drop(pane);

        // 5. Ordinary single-file edit with no conflicts and no operation keeps
        // the exact neutral count badge and change label.
        let mut ordinary = test_support::snapshot();
        ordinary.status.dirty = DirtyState {
            staged: 0,
            unstaged: 1,
            untracked: 0,
            conflicted: 0,
            submodule: 0,
        };
        ordinary.status.entries = vec![test_support::changed(
            test_support::repo_path("app.py"),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            Some((2, 0)),
        )];
        ordinary.operation = None;
        app.sidebar_model.projects[0].worktrees[0].apply_status(&ordinary.status);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            test_support::main_key(),
            &ordinary,
        ));
        let pane = app.workspace_pane(card, pull_request_ui::WorkScope::Focus, true);
        assert_eq!(pane.count, Some(("1".into(), CountTone::Neutral)));
        assert_eq!(pane.description.as_deref(), Some("1 change"));
        drop(pane);

        // 6. Conflict pluralization in the header description shares the
        // grouped-thousands formatter used by the summary caption.
        let (count, description) = source_control_header_count(
            Some(sidebar::WorktreeIndicators {
                dirty: Some("1000 changes"),
                dirty_count: Some(1_000),
                conflicted: 1_000,
                pull_request: None,
                pending_checks: false,
            }),
            None,
        );
        assert_eq!(count, Some(("1000".into(), CountTone::Danger)));
        assert_eq!(description.as_deref(), Some("1,000 conflicts"));
    }

    /// Forward `Tab` and reverse `Shift+Tab` walk every focusable control in
    /// the inspector card (both when Workspace heads the card and when it sits
    /// inside a hover-revealed section header) and continue into the status
    /// bar beneath with zero empty focus steps.
    #[test]
    fn inspector_tab_traversal_reaches_every_control_without_dropping_focus() {
        use crate::sidebar::{SourceControlModel, test_support};
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use iced::{
            Size,
            advanced::{
                Layout, layout,
                widget::{
                    Operation, Tree,
                    operation::{self, Outcome, focusable},
                },
            },
            mouse,
        };
        use iced_accessibility::{A11yId, IdEq};
        use std::sync::{Arc, Mutex};

        let renderer = headless_renderer();
        let limits = layout::Limits::new(
            Size::ZERO,
            Size::new(design::INSPECTOR_DEFAULT_WIDTH, 800.0),
        );
        let run = |view: &mut Element<'_, Message>,
                   tree: &mut Tree,
                   mut operation: Box<dyn Operation>| {
            let node = view.as_widget_mut().layout(tree, &renderer, &limits);
            loop {
                view.as_widget_mut().operate(
                    tree,
                    Layout::new(&node),
                    &renderer,
                    operation.as_mut(),
                );
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        };
        let focused = |view: &mut Element<'_, Message>, tree: &mut Tree| {
            let found: Arc<Mutex<Option<widget::Id>>> = Arc::default();
            let sink = Arc::clone(&found);
            run(
                view,
                tree,
                Box::new(operation::map(focusable::find_focused(), move |id| {
                    *sink.lock().unwrap() = Some(id);
                })),
            );
            found.lock().unwrap().clone()
        };
        let walk_case = |app: &Cagents, card: CardId, label: &str| {
            let mut view: Element<'_, Message> = widget::column::with_children(vec![
                app.context_card_view(card, app.pane_inspector_toggle(card, true)),
                app.status_bar().expect("status bar enabled"),
            ])
            .width(Length::Fill)
            .into();
            let mut tree = Tree::new(&view);
            let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
            let mut count = focusable::count();
            view.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::black_box(&mut count),
            );
            let total = match count.finish() {
                Outcome::Some(count) => count.total,
                _ => panic!("{label}: focus count unavailable"),
            };
            assert!(total >= 6, "{label}: expected inspector + status bar stops");

            let accessible =
                view.as_widget()
                    .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            let name_of = |id: &widget::Id| -> Option<String> {
                let target = A11yId::from(id.clone());
                accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .find(|node| IdEq::eq(node.id(), &target))
                    .and_then(|node| node.node().label().map(ToOwned::to_owned))
            };

            let mut forward_ids = Vec::with_capacity(total);
            for step in 0..total {
                run(&mut view, &mut tree, Box::new(focusable::focus_next()));
                let id = focused(&mut view, &mut tree)
                    .unwrap_or_else(|| panic!("{label}: forward Tab step {step} dropped focus"));
                forward_ids.push(id);
            }
            // One more Tab wraps cleanly back to the first control.
            run(&mut view, &mut tree, Box::new(focusable::focus_next()));
            assert_eq!(
                focused(&mut view, &mut tree),
                Some(forward_ids[0].clone()),
                "{label}: forward Tab did not wrap cleanly after visiting all {total} stops"
            );

            // Reverse Shift+Tab walks every control in exact reverse order.
            let mut reverse_ids = Vec::with_capacity(total);
            for step in 0..total {
                run(&mut view, &mut tree, Box::new(focusable::focus_previous()));
                let id = focused(&mut view, &mut tree).unwrap_or_else(|| {
                    panic!("{label}: reverse Shift+Tab step {step} dropped focus")
                });
                reverse_ids.push(id);
            }
            let expected_reverse: Vec<_> = forward_ids.iter().rev().cloned().collect();
            assert_eq!(
                reverse_ids, expected_reverse,
                "{label}: Shift+Tab order diverged from reverse Tab order"
            );

            let labels: Vec<String> = forward_ids.iter().filter_map(name_of).collect();
            let pos = |needle: &str| {
                labels
                    .iter()
                    .position(|name| name.contains(needle))
                    .unwrap_or_else(|| panic!("{label}: missing {needle:?} in {labels:?}"))
            };
            let search = pos("Search in files");
            // The tab shown, Changes, does nothing, so the keyboard passes it.
            let branch = pos("Everything this branch changed");
            let history = pos("Commit history");
            let files = pos("Files in this worktree");
            let subject = pos("Commit subject");
            let phone = pos("Phone");
            assert!(
                search < branch
                    && branch < history
                    && history < files
                    && files < subject
                    && subject < phone,
                "{label}: unexpected focus order: {labels:?}"
            );
        };

        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.sidebar_model = test_support::panel_model();
        app.sidebar_state = test_support::panel_state(&app.sidebar_model);
        app.sidebar_model.source_control = Some(SourceControlModel::ready(
            test_support::main_key(),
            &test_support::snapshot(),
        ));
        app.settings.show_status_bar = true;
        let card = app.workspace.focused().unwrap();
        {
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                unreachable!("the test app's pane is a terminal")
            };
            session.launch.working_directory = "/repo/main".into();
        }
        app.open_pane_inspector_now(card);
        assert!(app.context_panes(card).1);
        walk_case(&app, card, "workspace_head");

        // Also exercise the hover-revealed `section_header_in` path where
        // Environment heads the inspector card and Workspace sits below it.
        {
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                unreachable!("the test app's pane is a terminal")
            };
            session.launch.working_directory = "/elsewhere/scratch".into();
        }
        assert!(!app.context_panes(card).1);
        walk_case(&app, card, "section_header_in");
    }

    #[test]
    fn mentioned_section_header_omits_redundant_show_hide_caption() {
        let app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        for open in [false, true] {
            let header = app.section_header(
                card,
                Section::Mentioned,
                "Mentioned".into(),
                None,
                None,
                Some(("2".into(), CountTone::Neutral)),
                None,
                None,
                Vec::new(),
                open,
            );
            let names = names_in(header);
            assert!(
                !names.iter().any(|name| name == "Show" || name == "Hide"),
                "Mentioned header must not repeat Show/Hide beside its chevron: {names:?}"
            );
        }
    }

    #[test]
    fn environment_details_hide_internal_bot_uuid_folder_path() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let bot_id = uuid::Uuid::new_v4();
        let bot_dir = PathBuf::from(format!("/home/tester/.local/share/cagents/bots/{bot_id}"));
        if let Some(CardKind::Terminal(session)) = app.card_state_mut(card).map(|c| &mut c.kind) {
            session.launch.working_directory = bot_dir;
        }

        // Before the bot name is loaded, the header falls back to "Bot folder"
        // instead of leaking the raw UUID.
        let before = app.environment_pane(card);
        assert_eq!(before.title, "Bot folder");
        assert_eq!(before.tip.as_deref(), Some("This bot's own folder"));
        drop(before);

        // Once the bot definition is cached, the header and Environment details
        // show the bot's name and hide the raw internal path.
        let mut bot = crate::automation_ui::test_support::automation();
        bot.id = bot_id;
        bot.definition.name = "Inbox Triage".into();
        app.bot_inspector.cache.insert(bot_id, bot);
        app.context_sections.set_open(Section::Environment, true);

        let pane = app.environment_pane(card);
        assert_eq!(pane.title, "Inbox Triage");
        assert_eq!(pane.tip.as_deref(), Some("This bot's own folder"));
        let details = names_in(app.environment_section(card, false));
        assert!(
            details.iter().any(|name| name == "This bot's own folder"),
            "{details:?}"
        );
        assert!(
            !details
                .iter()
                .any(|name| name.contains(&bot_id.to_string())),
            "Environment details must not leak raw bot UUID path: {details:?}"
        );
    }
}
